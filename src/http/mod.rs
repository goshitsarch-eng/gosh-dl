//! HTTP Download Engine
//!
//! This module handles HTTP/HTTPS downloads with support for:
//! - Single and multi-connection (segmented) downloads
//! - Resume capability via Range headers
//! - Progress tracking
//! - Custom headers, user-agent, referer
//! - Connection pooling with rate limiting
//! - Retry logic with exponential backoff
//! - Checksum verification (MD5/SHA256)

pub(crate) mod checksum;
pub(crate) mod connection;
#[cfg(feature = "recursive-http")]
pub(crate) mod crawl;
pub(crate) mod mirror;
pub(crate) mod resume;
pub(crate) mod segment;

pub use checksum::{compute_checksum, verify_checksum, ChecksumAlgorithm, ExpectedChecksum};
pub use connection::{ConnectionPool, RetryPolicy, SpeedCalculator};
pub use mirror::MirrorManager;
pub use resume::{check_resume, ResumeInfo, ResumeValidators};
pub use segment::{calculate_segment_count, probe_server, SegmentedDownload, ServerCapabilities};

use crate::config::EngineConfig;
use crate::error::{EngineError, NetworkErrorKind, ProtocolErrorKind, Result, StorageErrorKind};
use crate::storage::Segment;
use crate::types::{DownloadProgress, FileConflictPolicy};

use futures::StreamExt;
use parking_lot::RwLock;
use reqwest::{Client, Response};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::fs::{File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

pub(crate) const ACCEPT_ENCODING_IDENTITY: &str = "identity";

/// Shared cell for resume validators: the caller seeds it with the validators
/// saved from a previous session, and the download path replaces them with the
/// server's current values once probed, so they can be persisted for the next
/// session.
pub(crate) type SharedValidators = Arc<RwLock<ResumeValidators>>;

/// Asked once the output path of a download is known (which can take a
/// server response, when the name comes from `Content-Disposition`); returns
/// the partial file to use for it. The engine uses this to learn the name
/// early and to keep two downloads with the same name out of each other's
/// partial file.
pub(crate) type PartPathClaim =
    Arc<dyn Fn(PathBuf) -> futures::future::BoxFuture<'static, Result<PathBuf>> + Send + Sync>;

fn log_progress_invariant(context: &str, progress: &DownloadProgress) {
    if let Some(total_size) = progress.total_size {
        if progress.completed_size > total_size {
            debug_assert!(
                progress.completed_size <= total_size,
                "{} progress exceeded total size: {} > {}",
                context,
                progress.completed_size,
                total_size
            );
            tracing::warn!(
                "{} progress exceeded total size: {} > {}",
                context,
                progress.completed_size,
                total_size
            );
        }
    }
}

pub(crate) fn partial_path_for(save_path: &Path) -> PathBuf {
    save_path.with_extension(
        save_path
            .extension()
            .map(|e| format!("{}.part", e.to_string_lossy()))
            .unwrap_or_else(|| "part".to_string()),
    )
}

/// Most numbered names tried by [`FileConflictPolicy::Rename`].
const MAX_RENAME_CANDIDATES: u32 = 10_000;

/// `report.pdf` -> `report (2).pdf`; `README` -> `README (2)`.
pub(crate) fn numbered_sibling(target: &Path, n: u32) -> PathBuf {
    let stem = target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match target.extension() {
        Some(ext) => format!("{} ({}).{}", stem, n, ext.to_string_lossy()),
        None => format!("{} ({})", stem, n),
    };
    target.with_file_name(name)
}

/// Move a finished `.part` file onto its final name, honouring the conflict
/// policy, and return the path actually used.
///
/// For `Rename` and `Fail` the name is claimed with `create_new` first, so
/// "is it free?" and "take it" are one atomic step: a file appearing between
/// a check and the rename can't be clobbered, and two downloads finishing at
/// once can't both pick the same numbered name.
pub(crate) async fn finalize_partial(
    part: &Path,
    target: &Path,
    policy: FileConflictPolicy,
) -> Result<PathBuf> {
    let io_error = |path: &Path, what: &str, e: std::io::Error| {
        EngineError::storage(StorageErrorKind::Io, path, format!("{}: {}", what, e))
    };

    if policy == FileConflictPolicy::Overwrite {
        tokio::fs::rename(part, target)
            .await
            .map_err(|e| io_error(target, "Failed to rename file", e))?;
        return Ok(target.to_path_buf());
    }

    for n in 0..=MAX_RENAME_CANDIDATES {
        let candidate = if n == 0 {
            target.to_path_buf()
        } else {
            numbered_sibling(target, n)
        };
        let claimed = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await;
        match claimed {
            Ok(placeholder) => {
                drop(placeholder);
                // Replaces the empty placeholder we just created.
                if let Err(e) = tokio::fs::rename(part, &candidate).await {
                    tokio::fs::remove_file(&candidate).await.ok();
                    return Err(io_error(&candidate, "Failed to rename file", e));
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if policy == FileConflictPolicy::Fail {
                    return Err(EngineError::storage(
                        StorageErrorKind::AlreadyExists,
                        target,
                        "A file with this name already exists; \
                         the finished download was left in its .part file",
                    ));
                }
            }
            Err(e) => return Err(io_error(&candidate, "Failed to create file", e)),
        }
    }

    Err(EngineError::storage(
        StorageErrorKind::AlreadyExists,
        target,
        "No free file name found for the finished download",
    ))
}

/// Reject filenames that would escape the save directory.
///
/// Filenames can come from untrusted sources (Content-Disposition headers,
/// percent-decoded URL segments), so every download path must run this before
/// joining the name onto `save_dir`. Relative subpaths (`sub/file.bin`) are
/// allowed; `..`, absolute paths, and Windows prefixes are not.
pub(crate) fn validate_filename_components(final_filename: &str) -> Result<()> {
    crate::fsutil::validate_output_name(final_filename)
}

/// Run `fut` unless `token` is cancelled first.
///
/// Every wait on the HTTP transfer path (probes, request sends, body
/// chunks, rate-limiter debt, retry back-off) goes through this so that
/// `pause()` and `cancel()` can rely on the worker exiting promptly instead
/// of racing a new worker or a file deletion.
pub(crate) async fn cancellable<F: std::future::Future>(
    token: &CancellationToken,
    fut: F,
) -> Result<F::Output> {
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(EngineError::Shutdown),
        value = fut => Ok(value),
    }
}

/// HTTP Downloader
pub struct HttpDownloader {
    pool: Arc<ConnectionPool>,
    config: HttpDownloaderConfig,
    retry_policy: RetryPolicy,
    /// [`FileConflictPolicy`] as its `u8` discriminant; shared with running
    /// segmented downloads so a change applies to whatever finishes next.
    conflict_policy: Arc<AtomicU8>,
}

/// Configuration for HTTP downloader
#[derive(Debug, Clone)]
pub struct HttpDownloaderConfig {
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub max_redirects: usize,
    pub default_user_agent: String,
}

impl HttpDownloader {
    /// Create a new HTTP downloader
    pub fn new(config: &EngineConfig) -> Result<Self> {
        // Create connection pool with rate limiting if configured
        let pool = ConnectionPool::with_limits(
            &config.http,
            config.global_download_limit,
            config.global_upload_limit,
        )?;

        // Create retry policy from config
        let retry_policy = RetryPolicy::new(
            config.http.max_retries as u32,
            config.http.retry_delay_ms,
            config.http.max_retry_delay_ms,
        );

        Ok(Self {
            pool: Arc::new(pool),
            config: HttpDownloaderConfig {
                connect_timeout: Duration::from_secs(config.http.connect_timeout),
                read_timeout: Duration::from_secs(config.http.read_timeout),
                max_redirects: config.http.max_redirects,
                default_user_agent: config.user_agent.clone(),
            },
            retry_policy,
            conflict_policy: Arc::new(AtomicU8::new(FileConflictPolicy::default() as u8)),
        })
    }

    /// Choose what happens when a finished download's name is already taken.
    /// Applies to every download that completes from now on.
    pub fn set_file_conflict_policy(&self, policy: FileConflictPolicy) {
        self.conflict_policy.store(policy as u8, Ordering::Relaxed);
    }

    /// The current [`FileConflictPolicy`].
    pub fn file_conflict_policy(&self) -> FileConflictPolicy {
        FileConflictPolicy::from_u8(self.conflict_policy.load(Ordering::Relaxed))
    }

    /// Get the underlying client
    fn client(&self) -> &Client {
        self.pool.client()
    }

    /// A `GET` for `url` carrying the caller's headers, for the ranged-GET
    /// capability probe (which adds `Accept-Encoding` and `Range` itself).
    fn probe_get_request(
        &self,
        url: &str,
        user_agent: &str,
        referer: Option<&str>,
        headers: &[(String, String)],
        cookies: Option<&[String]>,
    ) -> reqwest::RequestBuilder {
        let mut request = self.client().get(url).header("User-Agent", user_agent);
        if let Some(referer) = referer {
            request = request.header("Referer", referer);
        }
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(cookies) = cookies.filter(|c| !c.is_empty()) {
            request = request.header("Cookie", cookies.join("; "));
        }
        request
    }

    /// Find out what the server supports. The outer error is cancellation;
    /// the inner one says why the server could not be probed.
    ///
    /// Transient failures are retried: the answer decides between many
    /// connections and one, and whether a partial file can be continued, so
    /// a single `503` must not settle it for the whole download.
    #[allow(clippy::too_many_arguments)]
    async fn probe(
        &self,
        url: &str,
        user_agent: &str,
        referer: Option<&str>,
        headers: &[(String, String)],
        cookies: Option<&[String]>,
        #[cfg(feature = "recursive-http")] redirect_scope: Option<
            &crate::http::crawl::RedirectScope,
        >,
        cancel_token: &CancellationToken,
    ) -> Result<Result<(ServerCapabilities, reqwest::Url)>> {
        let mut attempt = 0;
        loop {
            // HEAD first, then a one-byte ranged GET for servers that refuse
            // HEAD (pre-signed GET-only URLs, 405s).
            let get = self.probe_get_request(url, user_agent, referer, headers, cookies);
            let mut head = self.client().head(url).header("User-Agent", user_agent);
            if let Some(referer) = referer {
                head = head.header("Referer", referer);
            }
            for (name, value) in headers {
                head = head.header(name.as_str(), value.as_str());
            }
            if let Some(cookies) = cookies.filter(|c| !c.is_empty()) {
                head = head.header("Cookie", cookies.join("; "));
            }

            let probed = segment::probe_with_get_fallback(head, get);
            #[cfg(feature = "recursive-http")]
            let probed = crate::http::crawl::scoped(redirect_scope, probed);
            let failure = match cancellable(cancel_token, probed).await? {
                Ok(found) => return Ok(Ok(found)),
                Err(failure) => failure,
            };
            if !probe_may_succeed_later(&failure.error)
                || !self.retry_policy.should_retry(attempt, &failure.error)
            {
                return Ok(Err(failure.error));
            }
            tracing::debug!("Probing {} failed ({}); retrying", url, failure.error);
            let delay = self
                .retry_policy
                .delay_honouring(attempt, failure.retry_after);
            cancellable(cancel_token, tokio::time::sleep(delay)).await?;
            attempt += 1;
        }
    }

    /// Get the retry policy
    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry_policy
    }

    /// Update the live HTTP bandwidth limits used by future requests.
    pub fn set_bandwidth_limits(&self, download_limit: Option<u64>, upload_limit: Option<u64>) {
        self.pool.set_download_limit(download_limit);
        self.pool.set_upload_limit(upload_limit);
    }

    /// The shared global (download, upload) limiters. The engine hands these
    /// to the torrent paths so a single global limit covers all traffic.
    pub fn limiters(
        &self,
    ) -> (
        Arc<crate::limiter::RateLimiter>,
        Arc<crate::limiter::RateLimiter>,
    ) {
        self.pool.limiters()
    }

    /// Download a file from a URL
    ///
    /// Returns the final path of the downloaded file
    #[allow(clippy::too_many_arguments)]
    pub async fn download<F>(
        &self,
        url: &str,
        save_dir: &Path,
        filename: Option<&str>,
        user_agent: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
        cookies: Option<&[String]>,
        checksum: Option<&ExpectedChecksum>,
        cancel_token: CancellationToken,
        progress_callback: F,
    ) -> Result<PathBuf>
    where
        F: Fn(DownloadProgress) + Send + Sync + 'static,
    {
        self.download_with_scope(
            url,
            save_dir,
            filename,
            user_agent,
            referer,
            headers,
            cookies,
            checksum,
            #[cfg(feature = "recursive-http")]
            None,
            None,
            None,
            None,
            None,
            cancel_token,
            progress_callback,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_with_scope<F>(
        &self,
        url: &str,
        save_dir: &Path,
        filename: Option<&str>,
        user_agent: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
        cookies: Option<&[String]>,
        checksum: Option<&ExpectedChecksum>,
        #[cfg(feature = "recursive-http")] redirect_scope: Option<
            crate::http::crawl::RedirectScope,
        >,
        validators: Option<SharedValidators>,
        download_limiter: Option<Arc<crate::limiter::RateLimiter>>,
        // Capabilities the caller has just probed, to avoid asking the
        // server the same question twice. `None` = probe here.
        probed: Option<ServerCapabilities>,
        // Partial file to use; `None` = `<final name>.part`.
        part_path: Option<PathBuf>,
        cancel_token: CancellationToken,
        progress_callback: F,
    ) -> Result<PathBuf>
    where
        F: Fn(DownloadProgress) + Send + Sync + 'static,
    {
        let progress_callback = Arc::new(progress_callback);
        // Validators saved from a previous session, for cross-restart resume
        // validation against the server's current ones.
        let saved_validators = validators.as_ref().map(|cell| cell.read().clone());
        // Build the request
        let mut request = self.client().get(url);

        // Set user agent
        let ua = user_agent.unwrap_or(&self.config.default_user_agent);
        request = request.header("User-Agent", ua);

        // Set referer if provided
        if let Some(ref_url) = referer {
            request = request.header("Referer", ref_url);
        }

        // Add custom headers
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request = request.header("Accept-Encoding", ACCEPT_ENCODING_IDENTITY);

        // Add cookies if provided
        if let Some(cookie_list) = cookies {
            if !cookie_list.is_empty() {
                let cookie_value = cookie_list.join("; ");
                request = request.header("Cookie", cookie_value);
            }
        }

        // Probe for metadata
        let probe = match probed {
            Some(capabilities) => Ok((capabilities, None)),
            None => self
                .probe(
                    url,
                    ua,
                    referer,
                    headers,
                    cookies,
                    #[cfg(feature = "recursive-http")]
                    redirect_scope.as_ref(),
                    &cancel_token,
                )
                .await?
                .map(|(capabilities, final_url)| (capabilities, Some(final_url))),
        };

        let (content_length, supports_range, suggested_filename, etag, last_modified) = match probe
        {
            Ok((capabilities, _final_url)) => {
                #[cfg(feature = "recursive-http")]
                if let (Some(scope), Some(final_url)) =
                    (redirect_scope.as_ref(), _final_url.as_ref())
                {
                    crate::http::crawl::validate_redirect_scope(final_url, scope)?;
                }
                (
                    capabilities.content_length,
                    capabilities.supports_range,
                    capabilities.suggested_filename,
                    capabilities.etag,
                    capabilities.last_modified,
                )
            }
            Err(err) => {
                // Neither probe worked; the download's own GET decides.
                tracing::debug!("Probing {} failed ({}); downloading unprobed", url, err);
                (None, false, None, None, None)
            }
        };

        // Publish the server's current validators so the caller can persist
        // them for the next session. (On HEAD failure both stay None; the
        // saved copy taken above is what we validate against.)
        let current_validators = ResumeValidators {
            etag: etag.clone(),
            last_modified: last_modified.clone(),
        };
        if let Some(cell) = validators.as_ref() {
            *cell.write() = current_validators.clone();
        }

        // Check for cancellation
        if cancel_token.is_cancelled() {
            return Err(EngineError::Shutdown);
        }

        // Determine filename
        let final_filename = filename
            .map(|s| s.to_string())
            .or(suggested_filename)
            .or_else(|| extract_filename_from_url(url))
            .unwrap_or_else(|| "download".to_string());

        // Ensure save directory exists
        if !save_dir.exists() {
            tokio::fs::create_dir_all(save_dir).await.map_err(|e| {
                EngineError::storage(
                    StorageErrorKind::Io,
                    save_dir,
                    format!("Failed to create directory: {}", e),
                )
            })?;
        }

        // Validate filename for path traversal attacks (security)
        validate_filename_components(&final_filename)?;

        let save_path = save_dir.join(&final_filename);
        if let Some(parent) = save_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        // Use .part extension during download
        let part_path = part_path.unwrap_or_else(|| partial_path_for(&save_path));

        // Check if we can resume
        let existing_size = if supports_range && part_path.exists() {
            tokio::fs::metadata(&part_path)
                .await
                .map(|m| m.len())
                .unwrap_or(0)
        } else {
            0
        };

        let mut allow_resume = existing_size > 0;

        // Cross-restart validation: a partial file left by a previous session
        // must not be resumed if the remote file changed in the meantime —
        // If-Range against a *fresh* probe can't catch that, because the fresh
        // validator always matches the current remote file.
        if allow_resume {
            if let Some(saved) = saved_validators.as_ref() {
                if !resume::validators_match(saved, &current_validators) {
                    tracing::warn!(
                        "Remote file {} changed since the partial file was written \
                         (saved validators {:?}, current {:?}); restarting from byte 0",
                        url,
                        saved,
                        current_validators
                    );
                    allow_resume = false;
                }
            }
        }

        let mut stream_attempt = 0u32;

        loop {
            // Re-measure the partial file on every attempt: a mid-stream
            // failure leaves more bytes on disk than the pre-loop measurement
            // saw, and requesting a Range from a stale offset while appending
            // would silently corrupt the file.
            let on_disk_size = if supports_range && part_path.exists() {
                tokio::fs::metadata(&part_path)
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0)
            } else {
                0
            };
            let resume_from = if allow_resume { on_disk_size } else { 0 };
            let if_range = if resume_from > 0 {
                etag.as_deref().or(last_modified.as_deref())
            } else {
                None
            };

            let mut attempt_request = request.try_clone().ok_or_else(|| {
                EngineError::Internal(
                    "Failed to clone HTTP request builder for restartless retry".to_string(),
                )
            })?;

            if resume_from > 0 {
                attempt_request =
                    attempt_request.header("Range", format!("bytes={}-", resume_from));
                if let Some(if_range_val) = if_range {
                    attempt_request = attempt_request.header("If-Range", if_range_val);
                }
            }

            // Send the request. A failed send or a transient status (408,
            // 429, 5xx) is retried with the same back-off as a mid-stream
            // failure; the segmented path already did this, so only small or
            // non-range downloads used to fail on the first hiccup.
            let sent = connection::send(attempt_request);
            #[cfg(feature = "recursive-http")]
            let sent = crate::http::crawl::scoped(redirect_scope.as_ref(), sent);
            let response = match cancellable(&cancel_token, sent).await? {
                Ok(response) => response,
                Err(e) => {
                    let err = EngineError::from(e);
                    if self.retry_policy.should_retry(stream_attempt, &err) {
                        stream_attempt += 1;
                        let delay = self.retry_policy.delay_for_attempt(stream_attempt - 1);
                        tracing::warn!(
                            "Request for {} failed (attempt {}/{}), retrying: {}",
                            url,
                            stream_attempt,
                            self.retry_policy.max_attempts,
                            err
                        );
                        cancellable(&cancel_token, tokio::time::sleep(delay)).await?;
                        continue;
                    }
                    return Err(err);
                }
            };
            #[cfg(feature = "recursive-http")]
            if let Some(scope) = redirect_scope.as_ref() {
                crate::http::crawl::validate_redirect_scope(response.url(), scope)?;
            }

            // Check response status
            let status = response.status();
            if resume_from > 0 && status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                // The partial file is already as long as (or longer than) the
                // remote one: it was complete but never renamed, or the
                // remote file shrank. Either way there is nothing to append;
                // restart from byte 0 instead of failing on every resume.
                tracing::warn!(
                    "HTTP resume for {} from byte {} was rejected with 416. Restarting from byte 0.",
                    url,
                    resume_from
                );
                allow_resume = false;
                continue;
            }
            if !status.is_success() && status != reqwest::StatusCode::PARTIAL_CONTENT {
                let err = EngineError::network(
                    NetworkErrorKind::HttpStatus(status.as_u16()),
                    format!("HTTP error: {}", status),
                );
                if self.retry_policy.should_retry(stream_attempt, &err) {
                    stream_attempt += 1;
                    let delay = self.retry_policy.delay_honouring(
                        stream_attempt - 1,
                        connection::retry_after(response.headers()),
                    );
                    tracing::warn!(
                        "{} returned {} (attempt {}/{}), retrying",
                        url,
                        status,
                        stream_attempt,
                        self.retry_policy.max_attempts
                    );
                    cancellable(&cancel_token, tokio::time::sleep(delay)).await?;
                    continue;
                }
                return Err(err);
            }

            if resume_from > 0 {
                let range_validation = resume::validate_ranged_response(
                    resume_from,
                    None,
                    status,
                    response
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok()),
                    resume::RangedResponseContext {
                        sent_if_range: if_range.is_some(),
                        expected_etag: etag.as_deref(),
                        expected_last_modified: last_modified.as_deref(),
                        response_etag: response.headers().get("etag").and_then(|v| v.to_str().ok()),
                        response_last_modified: response
                            .headers()
                            .get("last-modified")
                            .and_then(|v| v.to_str().ok()),
                    },
                );

                if let Err(err) = range_validation {
                    if resume::should_restart_without_ranges(&err) {
                        tracing::warn!(
                            "HTTP resume for {} cannot continue safely ({}). Restarting from byte 0 with a single stream.",
                            url,
                            err
                        );
                        allow_resume = false;
                        continue;
                    }
                    return Err(err);
                }
            }

            // Get actual content length from response if not from HEAD
            let response_content_length = response
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .map(|len| len + resume_from);

            if let (Some(head_len), Some(get_len)) = (content_length, response_content_length) {
                if head_len != get_len {
                    tracing::warn!(
                        "HEAD content-length mismatch for {}: HEAD={}, GET={}",
                        url,
                        head_len,
                        get_len
                    );
                }
            }

            // Prefer the GET response length over HEAD when available.
            let total_size = response_content_length.or(content_length);

            // Open file for writing
            let file = if resume_from > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
                // Append mode for resume
                OpenOptions::new()
                    .write(true)
                    .append(true)
                    .open(&part_path)
                    .await
                    .map_err(|e| {
                        EngineError::storage(
                            StorageErrorKind::Io,
                            &part_path,
                            format!("Failed to open file for append: {}", e),
                        )
                    })?
            } else {
                // Create a fresh partial file, truncating any stale resume data.
                File::create(&part_path).await.map_err(|e| {
                    EngineError::storage(
                        StorageErrorKind::Io,
                        &part_path,
                        format!("Failed to create file: {}", e),
                    )
                })?
            };

            // Download with progress tracking
            let downloaded = Arc::new(AtomicU64::new(resume_from));

            // Stream the response body
            let result = self
                .stream_to_file(
                    response,
                    file,
                    downloaded.clone(),
                    total_size,
                    download_limiter.clone(),
                    cancel_token.clone(),
                    {
                        let progress_callback = Arc::clone(&progress_callback);
                        move |completed, speed| {
                            let progress = DownloadProgress {
                                total_size,
                                completed_size: completed,
                                download_speed: speed,
                                upload_speed: 0,
                                connections: 1,
                                seeders: 0,
                                peers: 0,
                                eta_seconds: total_size.and_then(|total| {
                                    total.saturating_sub(completed).checked_div(speed)
                                }),
                            };
                            log_progress_invariant("http download", &progress);
                            progress_callback(progress);
                        }
                    },
                )
                .await;

            match result {
                Ok(_) => {
                    // Verify checksum before renaming (if checksum was provided)
                    verify_partial(&part_path, checksum, &cancel_token).await?;

                    // Rename .part file to final name
                    let final_path =
                        finalize_partial(&part_path, &save_path, self.file_conflict_policy())
                            .await?;

                    return Ok(final_path);
                }
                Err(e) => {
                    // Keep .part file for potential resume
                    if e.is_retryable() && self.retry_policy.should_retry(stream_attempt, &e) {
                        stream_attempt += 1;
                        let delay = self.retry_policy.delay_for_attempt(stream_attempt - 1);
                        if supports_range {
                            tracing::warn!(
                                "Stream error for {} (attempt {}/{}), will resume from partial: {}",
                                url,
                                stream_attempt,
                                self.retry_policy.max_attempts,
                                e
                            );
                            // Re-enter the loop: it will detect the .part file
                            // and send a Range request to resume from where we left off
                            allow_resume = true;
                        } else {
                            tracing::warn!(
                                "Stream error for {} (attempt {}/{}), restarting (no range support): {}",
                                url,
                                stream_attempt,
                                self.retry_policy.max_attempts,
                                e
                            );
                            // Server doesn't support ranges — must restart from byte 0
                            allow_resume = false;
                        }
                        cancellable(&cancel_token, tokio::time::sleep(delay)).await?;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    /// Stream response body to file with progress tracking
    #[allow(clippy::too_many_arguments)]
    async fn stream_to_file<F>(
        &self,
        response: Response,
        mut file: File,
        downloaded: Arc<AtomicU64>,
        total_size: Option<u64>,
        extra_limiter: Option<Arc<crate::limiter::RateLimiter>>,
        cancel_token: CancellationToken,
        progress_callback: F,
    ) -> Result<()>
    where
        F: Fn(u64, u64) + Send,
    {
        let mut stream = response.bytes_stream();
        let mut last_update = Instant::now();
        let mut bytes_since_update: u64 = 0;
        let update_interval = Duration::from_millis(250); // Update progress 4 times per second

        while let Some(chunk_result) = tokio::select! {
            chunk = stream.next() => chunk,
            _ = cancel_token.cancelled() => {
                file.flush().await.ok();
                return Err(EngineError::Shutdown);
            }
        } {
            let chunk: bytes::Bytes = match chunk_result {
                Ok(chunk) => chunk,
                Err(e) => {
                    // The retry measures the partial file and appends to it.
                    // tokio may still be writing the previous chunk in the
                    // background; wait for it so the measurement is right.
                    file.flush().await.ok();
                    return Err(e.into());
                }
            };

            let chunk_len = chunk.len() as u64;

            // Apply rate limiting if configured (global, then per-download).
            // A limiter wait can be long; it must not outlive a cancel.
            let limited = async {
                self.pool.acquire_download(chunk_len).await;
                if let Some(limiter) = extra_limiter.as_ref() {
                    limiter.acquire(chunk_len).await;
                }
            };
            if cancellable(&cancel_token, limited).await.is_err() {
                file.flush().await.ok();
                return Err(EngineError::Shutdown);
            }

            // Write chunk to file
            file.write_all(&chunk).await.map_err(|e| {
                EngineError::storage(
                    StorageErrorKind::from_io(&e),
                    PathBuf::new(),
                    format!("Failed to write: {}", e),
                )
            })?;

            // Record downloaded bytes for stats
            self.pool.record_download(chunk_len);

            // Update counters
            let new_total = downloaded.fetch_add(chunk_len, Ordering::Relaxed) + chunk_len;
            if let Some(expected) = total_size {
                if new_total > expected {
                    return Err(EngineError::protocol(
                        ProtocolErrorKind::InvalidResponse,
                        format!(
                            "Response exceeded expected size: received {} bytes, expected {} bytes",
                            new_total, expected
                        ),
                    ));
                }
            }
            bytes_since_update += chunk_len;

            // Emit progress at intervals
            let now = Instant::now();
            if now.duration_since(last_update) >= update_interval {
                let elapsed_secs = now.duration_since(last_update).as_secs_f64();
                let speed = if elapsed_secs > 0.0 {
                    (bytes_since_update as f64 / elapsed_secs) as u64
                } else {
                    0
                };

                progress_callback(new_total, speed);

                last_update = now;
                bytes_since_update = 0;
            }
        }

        // Flush and sync
        file.flush().await.map_err(|e| {
            EngineError::storage(
                StorageErrorKind::from_io(&e),
                PathBuf::new(),
                format!("Failed to flush: {}", e),
            )
        })?;

        file.sync_all().await.map_err(|e| {
            EngineError::storage(
                StorageErrorKind::Io,
                PathBuf::new(),
                format!("Failed to sync: {}", e),
            )
        })?;

        // Final progress update
        let final_size = downloaded.load(Ordering::Relaxed);
        progress_callback(final_size, 0);

        // Validate received size matches expected (if known)
        if let Some(expected) = total_size {
            if final_size != expected {
                return Err(EngineError::protocol(
                    ProtocolErrorKind::InvalidResponse,
                    format!(
                        "Download size mismatch: received {} bytes, expected {} bytes",
                        final_size, expected
                    ),
                ));
            }
        }

        Ok(())
    }

    /// Download a file using multiple connections (segmented download)
    ///
    /// This method probes the server first and uses segmented downloads
    /// if the server supports Range requests and the file is large enough.
    #[allow(clippy::too_many_arguments)]
    /// Download with segmented multi-connection support.
    ///
    /// Returns the final path and optionally an Arc reference to the SegmentedDownload
    /// (only when using segmented download mode).
    pub async fn download_segmented<F>(
        &self,
        url: &str,
        save_dir: &Path,
        filename: Option<&str>,
        user_agent: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
        cookies: Option<&[String]>,
        checksum: Option<&ExpectedChecksum>,
        max_connections: usize,
        min_segment_size: u64,
        cancel_token: CancellationToken,
        saved_segments: Option<Vec<Segment>>,
        progress_callback: F,
        segmented_ref: Option<Arc<RwLock<Option<Arc<SegmentedDownload>>>>>,
    ) -> Result<(PathBuf, Option<Arc<SegmentedDownload>>)>
    where
        F: Fn(DownloadProgress) + Send + Sync + 'static,
    {
        self.download_segmented_with_scope(
            url,
            save_dir,
            filename,
            user_agent,
            referer,
            headers,
            cookies,
            checksum,
            #[cfg(feature = "recursive-http")]
            None,
            max_connections,
            min_segment_size,
            cancel_token,
            saved_segments,
            None,
            None,
            None,
            None,
            progress_callback,
            segmented_ref,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_segmented_with_scope<F>(
        &self,
        url: &str,
        save_dir: &Path,
        filename: Option<&str>,
        user_agent: Option<&str>,
        referer: Option<&str>,
        headers: &[(String, String)],
        cookies: Option<&[String]>,
        checksum: Option<&ExpectedChecksum>,
        #[cfg(feature = "recursive-http")] redirect_scope: Option<
            crate::http::crawl::RedirectScope,
        >,
        max_connections: usize,
        min_segment_size: u64,
        cancel_token: CancellationToken,
        saved_segments: Option<Vec<Segment>>,
        validators: Option<SharedValidators>,
        download_limiter: Option<Arc<crate::limiter::RateLimiter>>,
        mirror_manager: Option<Arc<MirrorManager>>,
        part_path_claim: Option<PartPathClaim>,
        progress_callback: F,
        segmented_ref: Option<Arc<RwLock<Option<Arc<SegmentedDownload>>>>>,
    ) -> Result<(PathBuf, Option<Arc<SegmentedDownload>>)>
    where
        F: Fn(DownloadProgress) + Send + Sync + 'static,
    {
        let progress_callback = Arc::new(progress_callback);
        let ua = user_agent.unwrap_or(&self.config.default_user_agent);
        let mut saved_segments = saved_segments;

        // Validators saved from a previous session, for cross-restart resume
        // validation against the server's current ones.
        let saved_validators = validators.as_ref().map(|cell| cell.read().clone());

        // Whether an earlier attempt found out how to continue its partial
        // file, should there be one.
        let was_resumable = saved_segments.is_some()
            || saved_validators
                .as_ref()
                .is_some_and(|v| v.etag.is_some() || v.last_modified.is_some());

        // Probe server capabilities
        let mut probe_failure = None;
        let capabilities = match self
            .probe(
                url,
                ua,
                referer,
                headers,
                cookies,
                #[cfg(feature = "recursive-http")]
                redirect_scope.as_ref(),
                &cancel_token,
            )
            .await?
        {
            Ok((capabilities, _)) => capabilities,
            Err(err) => {
                tracing::debug!("Probing {} failed ({}); downloading unprobed", url, err);
                probe_failure = Some(err);
                ServerCapabilities {
                    content_length: None,
                    supports_range: false,
                    etag: None,
                    last_modified: None,
                    suggested_filename: None,
                }
            }
        };

        // NOTE: the shared cell must keep the *saved* validators until the
        // segmented-vs-single decision below — the single-connection fallback
        // re-reads the cell as its saved values, and publishing the fresh
        // probe here would make its comparison vacuously succeed.
        let current_validators = ResumeValidators {
            etag: capabilities.etag.clone(),
            last_modified: capabilities.last_modified.clone(),
        };

        // Cross-restart validation: saved segments describe bytes written by a
        // previous session; if the remote file changed since then, resuming
        // them would merge two versions of the file. If-Range with a freshly
        // probed validator cannot detect this.
        if saved_segments.is_some() {
            if let Some(saved) = saved_validators.as_ref() {
                if !resume::validators_match(saved, &current_validators) {
                    tracing::warn!(
                        "Remote file {} changed since segments were saved \
                         (saved validators {:?}, current {:?}); discarding saved segments",
                        url,
                        saved,
                        current_validators
                    );
                    saved_segments = None;
                }
            }
        }

        // Determine filename
        let final_filename = filename
            .map(|s| s.to_string())
            .or(capabilities.suggested_filename.clone())
            .or_else(|| extract_filename_from_url(url))
            .unwrap_or_else(|| "download".to_string());

        // Validate filename for path traversal attacks (security)
        validate_filename_components(&final_filename)?;

        // Ensure save directory exists
        if !save_dir.exists() {
            tokio::fs::create_dir_all(save_dir).await.map_err(|e| {
                EngineError::storage(
                    StorageErrorKind::Io,
                    save_dir,
                    format!("Failed to create directory: {}", e),
                )
            })?;
        }

        let save_path = save_dir.join(&final_filename);
        let part_path = match part_path_claim {
            Some(claim) => claim(save_path.clone()).await?,
            None => partial_path_for(&save_path),
        };
        // Length of the partial file; `None` if there is none.
        let part_len = tokio::fs::metadata(&part_path).await.ok().map(|m| m.len());

        // An unprobed download starts from byte 0. If the server is merely
        // having a bad moment, that would throw good data away; fail, and
        // let a later resume continue from it.
        if let Some(err) = probe_failure {
            if was_resumable && part_len.is_some_and(|n| n > 0) && probe_may_succeed_later(&err) {
                return Err(err);
            }
        }

        // Decide whether to use segmented download
        let use_segmented = capabilities.supports_range
            && capabilities
                .content_length
                .map(|l| l > min_segment_size)
                .unwrap_or(false);

        if use_segmented {
            // Publish the server's current validators so the caller can
            // persist them for the next session. (The single-connection
            // fallback below publishes its own from its own HEAD probe.)
            if let Some(cell) = validators.as_ref() {
                *cell.write() = current_validators.clone();
            }

            let total_size = capabilities.content_length.unwrap();

            // Create segmented download
            let mut download = SegmentedDownload::new(
                url.to_string(),
                total_size,
                save_path.clone(),
                true,
                capabilities.etag,
                capabilities.last_modified,
            );

            download.set_file_conflict_policy(Arc::clone(&self.conflict_policy));
            download.set_part_path(part_path.clone());

            // Stripe segments across mirrors when more than one URL exists.
            if let Some(mirrors) = mirror_manager {
                if mirrors.available_count() > 1 {
                    download.set_mirror_manager(mirrors);
                }
            }

            // Restore or initialize segments. Saved segments are only valid
            // for the partial file they describe: restoring progress against
            // any other would leave zero-filled holes for every range the
            // segments claim to have downloaded. The file may be gone, or a
            // single-connection attempt may have started it over since.
            // Segmented downloads always give it its full size up front, so
            // a shorter one is not theirs.
            match saved_segments {
                Some(segments)
                    if part_len.is_some() && !segment::segments_cover(&segments, total_size) =>
                {
                    // Without validators (no ETag / Last-Modified) a changed
                    // remote size is only visible here. Segments laid out
                    // for another size can never add up to this one, so
                    // resuming them would fail the same way on every retry.
                    tracing::warn!(
                        "Saved segments for {} do not match the current size ({} bytes); restarting",
                        url,
                        total_size
                    );
                    download.init_segments(max_connections, min_segment_size);
                }
                Some(segments) if part_len == Some(total_size) => {
                    tracing::debug!("Restoring {} saved segments", segments.len());
                    download.restore_segments(segments);
                }
                Some(_) => {
                    tracing::warn!(
                        "Partial file for {} is missing or not the one the saved segments \
                         describe; discarding them and restarting",
                        url
                    );
                    download.init_segments(max_connections, min_segment_size);
                }
                None => {
                    download.init_segments(max_connections, min_segment_size);
                }
            }

            // Wrap in Arc for sharing
            let download = Arc::new(download);
            let download_ref = Arc::clone(&download);

            // Populate shared reference for external access during download (for persistence)
            if let Some(ref slot) = segmented_ref {
                *slot.write() = Some(Arc::clone(&download));
            }

            // Build headers vec
            let mut all_headers = headers.to_vec();
            if let Some(r) = referer {
                all_headers.push(("Referer".to_string(), r.to_string()));
            }
            // Add cookies to headers
            if let Some(cookie_list) = cookies {
                if !cookie_list.is_empty() {
                    all_headers.push(("Cookie".to_string(), cookie_list.join("; ")));
                }
            }

            // Start download. Segment tasks draw from the global limiter and
            // (if configured) the per-download one.
            let mut limiters = vec![self.pool.limiters().0];
            if let Some(l) = download_limiter.clone() {
                limiters.push(l);
            }
            let segmented_result = download
                .start_with_scope(
                    self.client(),
                    ua,
                    &all_headers,
                    max_connections,
                    &self.retry_policy,
                    #[cfg(feature = "recursive-http")]
                    redirect_scope.clone(),
                    limiters,
                    cancel_token.clone(),
                    {
                        let progress_callback = Arc::clone(&progress_callback);
                        move |progress| progress_callback(progress)
                    },
                )
                .await;

            if let Err(err) = segmented_result {
                if resume::should_restart_without_ranges(&err) && !cancel_token.is_cancelled() {
                    tracing::warn!(
                        "Segmented download for {} cannot continue safely ({}). Restarting from byte 0 with a single stream.",
                        url,
                        err
                    );
                    if let Some(ref slot) = segmented_ref {
                        *slot.write() = None;
                    }
                    resume::cleanup_partial(&part_path).await?;
                    let path = self
                        .download_with_scope(
                            url,
                            save_dir,
                            Some(&final_filename),
                            user_agent,
                            referer,
                            headers,
                            cookies,
                            checksum,
                            #[cfg(feature = "recursive-http")]
                            redirect_scope,
                            validators,
                            download_limiter.clone(),
                            // Ranges just misbehaved: probe afresh.
                            None,
                            Some(part_path),
                            cancel_token,
                            {
                                let progress_callback = Arc::clone(&progress_callback);
                                move |progress| progress_callback(progress)
                            },
                        )
                        .await?;
                    return Ok((path, None));
                }
                return Err(err);
            }

            // Verify before renaming: a corrupt file must not appear under
            // the final name, let alone replace a good one already there.
            if let Err(err) = verify_partial(&part_path, checksum, &cancel_token).await {
                if !cancel_token.is_cancelled() {
                    // Every segment is complete, so a retry would only hash
                    // the same bad bytes again. Forget them; it starts over.
                    if let Some(ref slot) = segmented_ref {
                        *slot.write() = None;
                    }
                    resume::cleanup_partial(&part_path).await?;
                }
                return Err(err);
            }
            download_ref.finalize().await?;

            // The name actually used (differs from `save_path` when the
            // conflict policy renamed the file).
            let final_path = download_ref.final_path();
            Ok((final_path, Some(download_ref)))
        } else {
            // Fall back to single-connection download
            let path = self
                .download_with_scope(
                    url,
                    save_dir,
                    Some(&final_filename),
                    user_agent,
                    referer,
                    headers,
                    cookies,
                    checksum,
                    #[cfg(feature = "recursive-http")]
                    redirect_scope,
                    validators,
                    download_limiter,
                    // Already probed above (a failed probe included: asking
                    // again would only repeat the same refused requests).
                    Some(capabilities),
                    Some(part_path),
                    cancel_token,
                    {
                        let progress_callback = Arc::clone(&progress_callback);
                        move |progress| progress_callback(progress)
                    },
                )
                .await?;
            Ok((path, None))
        }
    }
}

/// Whether a failed probe says something about the moment rather than about
/// the server. Excludes timeouts and `500`s, which some servers produce for
/// every `HEAD` or ranged request while plain downloads work.
fn probe_may_succeed_later(err: &EngineError) -> bool {
    matches!(
        err,
        EngineError::Network {
            kind: NetworkErrorKind::HttpStatus(408 | 429 | 502 | 503 | 504)
                | NetworkErrorKind::ConnectionReset
                | NetworkErrorKind::Unreachable,
            ..
        }
    )
}

/// Check a finished partial file against `checksum`, if there is one, and
/// make sure the download is still wanted before the caller renames it.
///
/// Hashing a large file takes a while; a pause or cancel arriving meanwhile
/// must win, or the download would end up "paused" with its partial file
/// gone and be fetched all over again on resume.
async fn verify_partial(
    part_path: &Path,
    checksum: Option<&ExpectedChecksum>,
    cancel_token: &CancellationToken,
) -> Result<()> {
    if let Some(expected) = checksum {
        let actual = cancellable(
            cancel_token,
            compute_checksum(part_path, expected.algorithm),
        )
        .await??;
        if !actual.eq_ignore_ascii_case(&expected.value) {
            return Err(checksum::checksum_mismatch_error(&expected.value, &actual));
        }
        tracing::debug!("Checksum verified: {} matches expected", expected.algorithm);
    }
    if cancel_token.is_cancelled() {
        return Err(EngineError::Shutdown);
    }
    Ok(())
}

/// Header bytes as text: UTF-8 if valid, otherwise Latin-1 (which is what
/// HTTP historically meant by non-ASCII bytes).
pub(crate) fn decode_header_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// Parse the filename from a Content-Disposition header (RFC 6266).
///
/// `filename*` wins over `filename`, whatever their order. Only the last
/// path component is returned: the header names a file, not a location, and
/// some servers send the full path the file had on their side.
pub fn parse_content_disposition(header: &str) -> Option<String> {
    let mut plain = None;
    let mut extended = None;

    for (name, value) in disposition_params(header) {
        if name.eq_ignore_ascii_case("filename*") {
            extended = extended.or_else(|| decode_ext_value(&value));
        } else if name.eq_ignore_ascii_case("filename") {
            plain = plain.or(Some(value));
        }
    }

    [extended, plain]
        .into_iter()
        .flatten()
        .find_map(|name| file_component(&name))
}

/// Split `attachment; name=value; name="quoted; value"` into its parameters.
fn disposition_params(header: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    let mut chars = header.chars().peekable();

    while chars.peek().is_some() {
        let mut name = String::new();
        while let Some(&c) = chars.peek() {
            if c == ';' || c == '=' {
                break;
            }
            name.push(c);
            chars.next();
        }
        if chars.next() != Some('=') {
            continue; // the disposition type, or a parameter without a value
        }

        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut value = String::new();
        if chars.next_if_eq(&'"').is_some() {
            while let Some(c) = chars.next() {
                match c {
                    '"' => break,
                    // Only `\"` and `\\` are escapes: servers that send a
                    // bare Windows path do not escape its separators.
                    '\\' => match chars.next_if(|c| matches!(c, '"' | '\\')) {
                        Some(escaped) => value.push(escaped),
                        None => value.push('\\'),
                    },
                    c => value.push(c),
                }
            }
            while chars.next_if(|c| *c != ';').is_some() {}
        } else {
            while let Some(c) = chars.next_if(|c| *c != ';') {
                value.push(c);
            }
        }
        chars.next(); // the ';'
        params.push((name.trim().to_string(), value.trim().to_string()));
    }

    params
}

/// Decode an RFC 8187 `charset'language'percent-encoded` value.
fn decode_ext_value(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let (charset, _language, encoded) = (parts.next()?, parts.next()?, parts.next()?);
    let bytes = urlencoding::decode_binary(encoded.as_bytes());
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(bytes.into_owned()).ok()
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        Some(bytes.iter().map(|&b| b as char).collect())
    } else {
        None
    }
}

/// The last path component of a server-supplied name, if it is usable.
fn file_component(name: &str) -> Option<String> {
    let component: String = name
        .rsplit(['/', '\\'])
        .next()?
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let component = component.trim();
    if component.is_empty() || component == "." || component == ".." {
        return None;
    }
    Some(component.to_string())
}

/// Extract filename from URL path
fn extract_filename_from_url(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()?
        .path_segments()?
        .next_back()
        .filter(|s| !s.is_empty())
        .map(|s| {
            // URL decode the filename
            urlencoding::decode(s)
                .map(|d| d.to_string())
                .unwrap_or_else(|_| s.to_string())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_filename_components() {
        assert!(validate_filename_components("file.zip").is_ok());
        assert!(validate_filename_components("sub/dir/file.zip").is_ok());
        assert!(validate_filename_components("./file.zip").is_ok());

        // Traversal and absolute paths must be rejected — these arrive from
        // Content-Disposition headers and percent-decoded URL segments.
        assert!(validate_filename_components("../evil").is_err());
        assert!(validate_filename_components("a/../../evil").is_err());
        assert!(validate_filename_components("/etc/passwd").is_err());

        // Percent-decoded traversal from a URL segment (`..%2F..%2Fevil`).
        let decoded = urlencoding::decode("..%2F..%2Fevil").unwrap();
        assert!(validate_filename_components(&decoded).is_err());
    }

    #[test]
    fn test_parse_content_disposition() {
        assert_eq!(
            parse_content_disposition("attachment; filename=\"test.zip\""),
            Some("test.zip".to_string())
        );

        assert_eq!(
            parse_content_disposition("attachment; filename=test.zip"),
            Some("test.zip".to_string())
        );
    }

    #[test]
    fn content_disposition_edge_cases() {
        let parse = |header: &str| parse_content_disposition(header);
        let some = |name: &str| Some(name.to_string());

        // The extended form wins over the ASCII fallback, in either order.
        assert_eq!(
            parse("attachment; filename=\"na_ve.txt\"; filename*=UTF-8''na%C3%AFve.txt"),
            some("naïve.txt")
        );
        assert_eq!(
            parse("attachment; filename*=utf-8'en'na%C3%AFve.txt; filename=\"na_ve.txt\""),
            some("naïve.txt")
        );
        assert_eq!(
            parse("attachment; filename*=ISO-8859-1''na%EFve.txt"),
            some("naïve.txt")
        );
        // An undecodable extended form falls back to the plain one.
        assert_eq!(
            parse("attachment; filename=ok.txt; filename*=UTF-8''%FF%FE"),
            some("ok.txt")
        );
        // Names are case-insensitive; quoted values may hold ';' and '\"'.
        assert_eq!(
            parse("Attachment; FileName=\"a;b \\\"c\\\".txt\"; size=3"),
            some("a;b \"c\".txt")
        );
        // A parameter that merely ends in "filename" is not the filename.
        assert_eq!(parse("attachment; x-filename=no.txt"), None);
        // Only the file component is used.
        assert_eq!(
            parse("attachment; filename=\"../../etc/passwd\""),
            some("passwd")
        );
        assert_eq!(
            parse("attachment; filename=\"C:\\dir\\report.pdf\""),
            some("report.pdf")
        );
        assert_eq!(parse("attachment; filename=\"..\""), None);
        assert_eq!(parse("attachment; filename=\"\""), None);
        assert_eq!(parse("inline"), None);
        assert_eq!(parse("filename=\"unterminated"), some("unterminated"));
    }

    #[test]
    fn header_text_accepts_utf8_and_latin1() {
        assert_eq!(decode_header_text("naïve".as_bytes()), "naïve");
        assert_eq!(decode_header_text(b"na\xefve"), "naïve");
    }

    #[test]
    fn test_extract_filename_from_url() {
        assert_eq!(
            extract_filename_from_url("https://example.com/path/to/file.zip"),
            Some("file.zip".to_string())
        );

        assert_eq!(
            extract_filename_from_url("https://example.com/path/to/file%20name.zip"),
            Some("file name.zip".to_string())
        );
    }
}
