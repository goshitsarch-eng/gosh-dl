//! Recursive HTTP/HTTPS discovery scaffolding.
//!
//! The initial implementation keeps discovery separate from the existing
//! segmented file download path so recursive mirroring can be added without
//! changing the semantics of `add_http()`.

use super::connection::with_retry;
use super::{HttpDownloader, ACCEPT_ENCODING_IDENTITY};
use crate::error::{EngineError, NetworkErrorKind, ProtocolErrorKind, Result};
use crate::types::{DownloadOptions, RecursiveEntry, RecursiveManifest, RecursiveOptions};
use futures::stream::{FuturesOrdered, StreamExt};
use reqwest::header::{ACCEPT_ENCODING, IF_RANGE, RANGE, USER_AGENT};
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR};
use std::time::Duration;
use url::Url;

const MAX_DISCOVERY_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_DISCOVERED_PAGES: usize = 1024;
const MAX_DISCOVERED_FILES: usize = 10_000;
/// Longest URL a page's links are resolved against (common servers accept no
/// longer request line). Every link repeats it, so thousands of short links
/// on a page with a huge URL would multiply into gigabytes of manifest.
const MAX_BASE_URL_LEN: usize = 8 * 1024;
/// Upper bound on fetching one directory page (including retries), so a
/// slow-drip server cannot keep `add_http_recursive` waiting forever.
const PAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug)]
struct DiscoveryResponse {
    final_url: Url,
    html: Option<String>,
    size_hint: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct RedirectScope {
    root_url: Url,
    scope_prefix: String,
    same_host_only: bool,
    /// The root as the caller named it. Its origin is the one the caller's
    /// headers are for, even if it redirects elsewhere.
    named_root: Url,
    share_headers_across_hosts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PersistedRedirectScope {
    root_url: String,
    scope_prefix: String,
    same_host_only: bool,
    /// Absent in records written before 0.8.0, like the next one
    #[serde(default)]
    named_root: Option<String>,
    #[serde(default)]
    share_headers_across_hosts: bool,
}

fn normalize_url(candidate: &str, base: &Url) -> Result<Url> {
    let joined = base.join(candidate).map_err(|e| {
        EngineError::invalid_input(
            "root_url",
            format!("Failed to resolve URL '{candidate}': {e}"),
        )
    })?;

    match joined.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(EngineError::invalid_input(
                "root_url",
                format!("Unsupported scheme: {}", scheme),
            ));
        }
    }

    let mut normalized = joined;
    normalized.set_fragment(None);

    let trailing_slash = normalized.path().ends_with('/');
    let normalized_path = normalize_path(normalized.path(), trailing_slash)?;
    normalized.set_path(&normalized_path);

    Ok(normalized)
}

fn normalize_path(path: &str, trailing_slash: bool) -> Result<String> {
    let mut components = Vec::new();

    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if components.pop().is_none() {
                    return Err(EngineError::invalid_input(
                        "root_url",
                        "path escapes above the configured root",
                    ));
                }
            }
            segment => components.push(segment),
        }
    }

    let mut normalized = if components.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", components.join("/"))
    };

    if trailing_slash && normalized != "/" {
        normalized.push('/');
    }

    Ok(normalized)
}

fn normalized_scope_prefix(root: &Url, recursive: &RecursiveOptions) -> Result<String> {
    let prefix = if let Some(prefix) = recursive.allowed_prefix.as_deref() {
        if prefix.starts_with('/') {
            prefix.to_string()
        } else {
            format!("/{}", prefix)
        }
    } else if root.path().ends_with('/') {
        root.path().to_string()
    } else {
        match root.path().rsplit_once('/') {
            Some((parent, _)) if !parent.is_empty() => format!("{}/", parent),
            _ => "/".to_string(),
        }
    };

    normalize_path(&prefix, true)
}

tokio::task_local! {
    /// Scope of the request the current task is sending; see [`scoped`].
    static ACTIVE_SCOPE: ActiveScope;
}

#[derive(Clone)]
struct ActiveScope {
    scope: RedirectScope,
    /// The request being sent carries nothing the caller supplied
    stripped: bool,
}

/// Run `request` (the sending of one HTTP request) such that no redirect
/// leading out of `scope` is followed, and none out of the origin that the
/// caller's headers are for. [`send`] continues the latter without them.
///
/// Looking at the final URL afterwards is too late: by then the request, with
/// every custom header the caller supplied, has been delivered to the other
/// host. The client strips only headers it knows to be sensitive
/// (`Authorization`, `Cookie`), not something like `X-Api-Key`.
///
/// The redirect policy belongs to the client, which all downloads share. It
/// runs while the request is being polled, so it finds the scope here.
pub(crate) async fn scoped<F: std::future::Future>(
    scope: Option<&RedirectScope>,
    request: F,
) -> F::Output {
    match scope {
        Some(scope) => {
            let active = ActiveScope {
                scope: scope.clone(),
                stripped: false,
            };
            ACTIVE_SCOPE.scope(active, request).await
        }
        None => request.await,
    }
}

/// Redirect policy hook: an error if the current request must not go to `url`.
pub(crate) fn check_active_scope(
    url: &Url,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    ACTIVE_SCOPE
        .try_with(|active| {
            if !active.scope.contains(url) {
                Err(RedirectEscaped(url.to_string()).into())
            } else if !active.stripped && !active.scope.shares_headers_with(url) {
                Err(LeavesHeaderOrigin(url.clone()).into())
            } else {
                Ok(())
            }
        })
        .unwrap_or(Ok(()))
}

/// Send `request`. Inside [`scoped`], hosts the caller's headers are not for
/// get the request without them, whether it goes there directly or through a
/// redirect.
pub(crate) async fn send(request: reqwest::RequestBuilder) -> reqwest::Result<reqwest::Response> {
    let Ok(ActiveScope { scope, .. }) = ACTIVE_SCOPE.try_with(Clone::clone) else {
        return request.send().await;
    };
    let (client, request) = request.build_split();
    let mut request = request?;

    if scope.shares_headers_with(request.url()) {
        let again = request.try_clone();
        let err = match client.execute(request).await {
            Ok(response) => return Ok(response),
            Err(err) => err,
        };
        let target = std::error::Error::source(&err)
            .and_then(|source| source.downcast_ref::<LeavesHeaderOrigin>())
            .map(|LeavesHeaderOrigin(url)| url.clone());
        match (target, again) {
            (Some(target), Some(again)) => {
                request = again;
                *request.url_mut() = target;
            }
            _ => return Err(err),
        }
    }

    // Keep only what this crate sets itself. The caller's headers can have
    // any name, and URL credentials have become an `Authorization` header.
    let headers = request.headers_mut();
    let all = std::mem::take(headers);
    for name in [USER_AGENT, ACCEPT_ENCODING, RANGE, IF_RANGE] {
        if let Some(value) = all.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    let active = ActiveScope {
        scope,
        stripped: true,
    };
    ACTIVE_SCOPE.scope(active, client.execute(request)).await
}

/// A redirect was not followed because the request still carried headers that
/// are not for the target.
#[derive(Debug, thiserror::Error)]
#[error("redirect leads to a host the request's headers are not for: {0}")]
struct LeavesHeaderOrigin(Url);

/// A redirect was not followed because it left the recursive scope.
#[derive(Debug, thiserror::Error)]
#[error("redirect escaped recursive scope: {0}")]
pub(crate) struct RedirectEscaped(String);

impl RedirectScope {
    pub(crate) fn new(root_url: &str, recursive: &RecursiveOptions) -> Result<Self> {
        let parsed_url = normalize_url(
            root_url,
            &Url::parse(root_url).map_err(|e| {
                EngineError::invalid_input("root_url", format!("Invalid URL: {}", e))
            })?,
        )?;

        Self::for_root(&parsed_url, recursive)
    }

    fn for_root(root_url: &Url, recursive: &RecursiveOptions) -> Result<Self> {
        Ok(Self {
            scope_prefix: normalized_scope_prefix(root_url, recursive)?,
            root_url: root_url.clone(),
            same_host_only: recursive.same_host_only,
            named_root: root_url.clone(),
            share_headers_across_hosts: recursive.share_headers_across_hosts,
        })
    }

    /// For a root that was named as `named_root` and redirected to this one.
    pub(crate) fn named(mut self, named_root: Url) -> Self {
        self.named_root = named_root;
        self
    }

    /// Whether `url` may receive the headers the caller supplied.
    fn shares_headers_with(&self, url: &Url) -> bool {
        self.share_headers_across_hosts || same_origin(url, &self.named_root)
    }

    fn contains(&self, url: &Url) -> bool {
        if self.same_host_only && !same_origin(url, &self.root_url) {
            return false;
        }

        path_within_prefix(url.path(), &self.scope_prefix)
    }

    pub(crate) fn to_persisted(&self) -> PersistedRedirectScope {
        PersistedRedirectScope {
            root_url: self.root_url.as_str().to_string(),
            scope_prefix: self.scope_prefix.clone(),
            same_host_only: self.same_host_only,
            named_root: Some(self.named_root.as_str().to_string()),
            share_headers_across_hosts: self.share_headers_across_hosts,
        }
    }

    pub(crate) fn from_persisted(persisted: PersistedRedirectScope) -> Result<Self> {
        let parse = |url: &str| {
            Url::parse(url).map_err(|e| {
                EngineError::invalid_input(
                    "runtime_metadata",
                    format!("Invalid persisted recursive root URL: {}", e),
                )
            })
        };

        let root_url = normalize_url(&persisted.root_url, &parse(&persisted.root_url)?)?;
        let scope_prefix = normalize_path(&persisted.scope_prefix, true)?;
        let named_root = match &persisted.named_root {
            Some(url) => parse(url)?,
            None => root_url.clone(),
        };

        Ok(Self {
            root_url,
            scope_prefix,
            same_host_only: persisted.same_host_only,
            named_root,
            share_headers_across_hosts: persisted.share_headers_across_hosts,
        })
    }
}

pub(crate) fn validate_redirect_scope(url: &Url, scope: &RedirectScope) -> Result<()> {
    if scope.contains(url) {
        Ok(())
    } else {
        Err(EngineError::invalid_input(
            "url",
            RedirectEscaped(url.to_string()).to_string(),
        ))
    }
}

fn is_url_in_scope(url: &Url, root: &Url, recursive: &RecursiveOptions, depth: usize) -> bool {
    if depth > recursive.max_depth {
        return false;
    }

    if recursive.same_host_only && !same_origin(url, root) {
        return false;
    }

    let prefix = match normalized_scope_prefix(root, recursive) {
        Ok(prefix) => prefix,
        Err(_) => return false,
    };

    path_within_prefix(url.path(), &prefix)
}

/// `same_host_only` compares the full origin (scheme, host, port): headers
/// and cookies supplied for the root must not be replayed to a different
/// port or downgraded to plaintext on the same host name.
fn same_origin(url: &Url, root: &Url) -> bool {
    url.origin() == root.origin()
}

fn path_segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|segment| !segment.is_empty())
}

/// Path segments with percent-encoding removed, for comparison only: `~a`,
/// `%7Ea`, and `%7ea` are one name, and `allowed_prefix` may be written
/// unencoded. Splitting first keeps an encoded `%2F` inside its segment.
fn decoded_segments(path: &str) -> impl Iterator<Item = Cow<'_, [u8]>> {
    path_segments(path).map(|segment| urlencoding::decode_binary(segment.as_bytes()))
}

fn path_within_prefix(path: &str, prefix: &str) -> bool {
    let mut path = decoded_segments(path);
    decoded_segments(prefix).all(|expected| path.next() == Some(expected))
}

/// Whether two URLs differ only in how their paths are percent-encoded.
fn same_resource(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            same_origin(&a, &b)
                && a.query() == b.query()
                && decoded_segments(a.path()).eq(decoded_segments(b.path()))
        }
        _ => false,
    }
}

/// `url` with the root's `user:pass@` added when it is on the root's origin.
///
/// reqwest moves URL credentials into a header and reports response URLs
/// without them, so links resolved against a response would lose them.
fn with_root_credentials(url: &Url, root: &Url) -> Url {
    let mut url = url.clone();
    if same_origin(&url, root) && url.username().is_empty() && url.password().is_none() {
        // These only fail for URLs without a host, which http(s) rules out.
        let _ = url.set_username(root.username());
        let _ = url.set_password(root.password());
    }
    url
}

/// Remote path of a file below the scope prefix, percent-decoded.
fn build_relative_path(url: &Url, root: &Url, recursive: &RecursiveOptions) -> Result<PathBuf> {
    if url.path().ends_with('/') {
        return Err(EngineError::invalid_input(
            "root_url",
            format!("URL does not resolve to a file path: {}", url),
        ));
    }

    let relative = path_below_prefix(url, root, recursive)?;
    if !relative.as_os_str().is_empty() {
        return Ok(relative);
    }
    // The prefix itself names the file (`allowed_prefix: "/pub/file.bin"`).
    decode_relative_path(path_segments(url.path()).last(), url)
}

/// Remote path of `url` below the scope prefix; empty for the prefix itself.
fn path_below_prefix(url: &Url, root: &Url, recursive: &RecursiveOptions) -> Result<PathBuf> {
    let prefix = normalized_scope_prefix(root, recursive)?;
    decode_relative_path(
        path_segments(url.path()).skip(path_segments(&prefix).count()),
        url,
    )
}

fn decode_relative_path<'a>(
    segments: impl IntoIterator<Item = &'a str>,
    url: &Url,
) -> Result<PathBuf> {
    // Percent-decode each segment so `my%20dir/file%20name.bin` lands on
    // disk as `my dir/file name.bin` (matching `add_http`). A decoded segment
    // must not smuggle a separator or NUL; `..` is caught below.
    let mut relative = PathBuf::new();
    for segment in segments {
        let decoded = urlencoding::decode(segment)
            .map(|decoded| decoded.into_owned())
            .unwrap_or_else(|_| segment.to_string());
        if decoded.contains('/') || decoded.contains('\\') || decoded.contains('\0') {
            return Err(EngineError::invalid_input(
                "root_url",
                format!("Discovered invalid path for URL: {}", url),
            ));
        }
        relative.push(decoded);
    }
    for component in relative.components() {
        match component {
            Component::Normal(_) => {}
            _ => {
                return Err(EngineError::invalid_input(
                    "root_url",
                    format!("Discovered invalid path for URL: {}", url),
                ));
            }
        }
    }

    Ok(relative)
}

fn pattern_matches(pattern: &str, candidate: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let candidate: Vec<char> = candidate.chars().collect();
    let mut pattern_idx = 0usize;
    let mut candidate_idx = 0usize;
    let mut star_idx = None;
    let mut backtrack_idx = 0usize;

    while candidate_idx < candidate.len() {
        if pattern_idx < pattern.len()
            && (pattern[pattern_idx] == '?' || pattern[pattern_idx] == candidate[candidate_idx])
        {
            pattern_idx += 1;
            candidate_idx += 1;
        } else if pattern_idx < pattern.len() && pattern[pattern_idx] == '*' {
            star_idx = Some(pattern_idx);
            pattern_idx += 1;
            backtrack_idx = candidate_idx;
        } else if let Some(star_pos) = star_idx {
            pattern_idx = star_pos + 1;
            backtrack_idx += 1;
            candidate_idx = backtrack_idx;
        } else {
            return false;
        }
    }

    while pattern_idx < pattern.len() && pattern[pattern_idx] == '*' {
        pattern_idx += 1;
    }

    pattern_idx == pattern.len()
}

fn path_is_selected(relative_path: &Path, recursive: &RecursiveOptions) -> bool {
    let candidate = relative_path.to_string_lossy().replace('\\', "/");

    if recursive
        .exclude_patterns
        .iter()
        .any(|pattern| pattern_matches(pattern, &candidate))
    {
        return false;
    }

    if recursive.include_patterns.is_empty() {
        return true;
    }

    recursive
        .include_patterns
        .iter()
        .any(|pattern| pattern_matches(pattern, &candidate))
}

/// Whether an exclude pattern covers everything below `dir`, so the directory
/// need not be requested: a pattern ending in `*` that matches `dir/` also
/// matches `dir/` followed by anything.
fn subtree_is_excluded(dir: &Path, recursive: &RecursiveOptions) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let candidate = format!("{}/", dir.to_string_lossy().replace('\\', "/"));
    recursive
        .exclude_patterns
        .iter()
        .any(|pattern| pattern.ends_with('*') && pattern_matches(pattern, &candidate))
}

fn insert_entry(
    discovered: &mut BTreeMap<String, RecursiveEntry>,
    mut entry: RecursiveEntry,
    recursive: &RecursiveOptions,
) -> Result<()> {
    if !recursive.preserve_paths {
        // Flatten into the download root. Done here, after the caller has
        // matched include/exclude patterns against the full remote path;
        // colliding names are handled like any other collision below.
        if let Some(file_name) = entry.relative_path.file_name() {
            entry.relative_path = PathBuf::from(file_name);
        }
    }

    let key = entry.relative_path.to_string_lossy().to_string();
    match discovered.get(&key).map(|existing| existing.url.clone()) {
        Some(existing_url)
            if existing_url == entry.url || same_resource(&existing_url, &entry.url) =>
        {
            Ok(())
        }
        Some(existing_url) if recursive.overwrite_existing => {
            tracing::debug!(
                "Overwriting recursive entry mapping {} -> {} (was {})",
                key,
                entry.url,
                existing_url
            );
            discovered.insert(key, entry);
            Ok(())
        }
        Some(existing_url) => Err(EngineError::AlreadyExists(format!(
            "{} maps to both {} and {}",
            key, existing_url, entry.url
        ))),
        None => {
            discovered.insert(key, entry);
            Ok(())
        }
    }
}

/// A local path cannot be a file and the directory of another file at once
/// (`/a` next to `/a/b`), so treat that like any other path collision.
fn resolve_file_directory_conflicts(
    discovered: &mut BTreeMap<String, RecursiveEntry>,
    recursive: &RecursiveOptions,
) -> Result<()> {
    let mut blocked = Vec::new();
    for (key, entry) in discovered.iter() {
        let dir = format!("{}{}", key, MAIN_SEPARATOR);
        let Some((_, nested)) = discovered
            .range(dir.clone()..)
            .next()
            .filter(|(nested_key, _)| nested_key.starts_with(&dir))
        else {
            continue;
        };
        if !recursive.overwrite_existing {
            return Err(EngineError::AlreadyExists(format!(
                "{} is both the file {} and a directory containing {}",
                key, entry.url, nested.url
            )));
        }
        blocked.push(key.clone());
    }

    for key in blocked {
        tracing::warn!(
            "Dropping recursive entry {}: other files need a directory of that name",
            key
        );
        discovered.remove(&key);
    }
    Ok(())
}

/// Decode a page as UTF-8, reading each byte that is not valid UTF-8 as
/// Windows-1252 (what browsers use for `ISO-8859-1` and undeclared pages).
/// Replacement characters would turn such links into URLs that do not exist.
fn decode_html(body: &[u8]) -> String {
    #[rustfmt::skip]
    const HIGH_CONTROLS: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
        '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
    ];

    let mut text = String::with_capacity(body.len());
    for chunk in body.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(chunk.invalid().iter().map(|&byte| match byte {
            0x80..=0x9f => HIGH_CONTROLS[usize::from(byte - 0x80)],
            _ => char::from(byte),
        }));
    }
    text
}

fn is_html_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// Offset just past the comment whose `--` starts `rest` (the text after `<!`).
fn comment_end(rest: &str) -> usize {
    let mut from = 0;
    while let Some(found) = rest[from..].find("--") {
        let dashes = from + found;
        let tail = &rest[dashes + 2..];
        if tail.starts_with('>') {
            return dashes + 3;
        }
        // The opening dashes can take part in `-->` but not in `--!>`.
        if dashes >= 2 && tail.starts_with("!>") {
            return dashes + 4;
        }
        from = dashes + 1;
    }
    rest.len()
}

/// Offset of the end tag closing the raw-text element `name`, whose content
/// starts at `from`.
fn raw_text_end(html: &str, mut from: usize, name: &str) -> usize {
    while let Some(found) = html[from..].find("</") {
        let end_tag = from + found;
        from = end_tag + 2;
        let tail = &html.as_bytes()[from..];
        if tail.len() > name.len()
            && tail[..name.len()].eq_ignore_ascii_case(name.as_bytes())
            && (is_html_space(tail[name.len()]) || matches!(tail[name.len()], b'/' | b'>'))
        {
            return end_tag;
        }
    }
    html.len()
}

/// Scan the tag whose name starts at `start`. Returns the name, the source
/// text of its first `href` value (quotes included), and the offset past the
/// closing `>`, or `None` if the page ends inside the tag.
fn scan_tag(html: &str, start: usize) -> Option<(&str, Option<&str>, usize)> {
    fn until(bytes: &[u8], from: usize, stop: impl Fn(u8) -> bool) -> Option<usize> {
        let found = bytes[from..].iter().position(|&byte| stop(byte))?;
        Some(from + found)
    }

    let bytes = html.as_bytes();
    let mut pos = until(bytes, start, |b| {
        is_html_space(b) || matches!(b, b'/' | b'>')
    })?;
    let name = &html[start..pos];
    let mut href = None;

    loop {
        pos = until(bytes, pos, |b| !is_html_space(b) && b != b'/')?;
        if bytes[pos] == b'>' {
            return Some((name, href, pos + 1));
        }

        // A leading `=` belongs to the attribute name, hence `pos + 1`.
        let attribute = pos;
        pos = until(bytes, pos + 1, |b| {
            is_html_space(b) || matches!(b, b'/' | b'>' | b'=')
        })?;
        let is_href = html[attribute..pos].eq_ignore_ascii_case("href");

        pos = until(bytes, pos, |b| !is_html_space(b))?;
        let mut value = pos..pos;
        if bytes[pos] == b'=' {
            let from = until(bytes, pos + 1, |b| !is_html_space(b))?;
            pos = match bytes[from] {
                quote @ (b'"' | b'\'') => until(bytes, from + 1, |b| b == quote)? + 1,
                _ => until(bytes, from, |b| is_html_space(b) || b == b'>')?,
            };
            value = from..pos;
        }
        if is_href && href.is_none() {
            href = Some(&html[value]);
        }
    }
}

/// Reduce a page to its `<a href>` and `<base href>` tags, in order.
///
/// Building the full HTML tree takes time quadratic in the nesting depth and
/// in the number of attributes on a tag, so one hostile page under the size
/// cap could pin a runtime thread for minutes. This pass is linear; the HTML
/// parser then only has to decode the attribute values it leaves.
///
/// `<noscript>` is treated as ordinary markup because discovery never runs
/// scripts.
fn link_tags(html: &str) -> String {
    let mut tags = String::new();
    let mut pos = 0;
    while let Some(found) = html[pos..].find('<') {
        pos += found + 1;
        let rest = &html[pos..];
        let is_end_tag = rest.starts_with('/');
        let name_start = pos + usize::from(is_end_tag);

        if rest.starts_with("!--") {
            pos += 1 + comment_end(&rest[1..]);
        } else if html[name_start..].starts_with(|c: char| c.is_ascii_alphabetic()) {
            let Some((name, href, end)) = scan_tag(html, name_start) else {
                break;
            };
            pos = end;
            if is_end_tag {
                continue;
            }
            match (name.to_ascii_lowercase().as_str(), href) {
                ("a", Some(href)) => tags.push_str(&format!("<a href={href} ></a>")),
                ("base", Some(href)) => tags.push_str(&format!("<base href={href} >")),
                (
                    "script" | "style" | "title" | "textarea" | "xmp" | "iframe" | "noembed"
                    | "noframes",
                    _,
                ) => pos = raw_text_end(html, pos, name),
                ("plaintext", _) => break,
                _ => {}
            }
        } else if rest.starts_with(['!', '?', '/']) {
            // Doctype, processing instruction, or malformed end tag.
            pos = html[pos..]
                .find('>')
                .map_or(html.len(), |end| pos + end + 1);
        }
    }
    tags
}

/// The page's first `<base href>`, if any, and every `<a href>` in order.
fn extract_links(html: &str) -> (Option<String>, Vec<String>) {
    let document = Html::parse_document(&link_tags(html));
    let selector = Selector::parse("a[href], base[href]").expect("static selector should parse");

    let mut base = None;
    let mut links = Vec::new();
    for node in document.select(&selector) {
        let Some(href) = node.value().attr("href") else {
            continue;
        };
        if node.value().name() == "a" {
            links.push(href.to_owned());
        } else if base.is_none() {
            base = Some(href.to_owned());
        }
    }
    (base, links)
}

/// Whether a `Content-Encoding` names a real compression. Servers also put
/// harmless nonsense there (`none`, `utf-8`) on pages that are plain text.
fn is_compressed(content_encoding: &str) -> bool {
    content_encoding.split(',').any(|coding| {
        matches!(
            coding.trim().to_ascii_lowercase().as_str(),
            "gzip" | "x-gzip" | "deflate" | "br" | "zstd" | "compress" | "x-compress"
        )
    })
}

async fn fetch_discovery_response(
    http: &HttpDownloader,
    url: &Url,
    options: &DownloadOptions,
    scope: &RedirectScope,
) -> Result<DiscoveryResponse> {
    let user_agent = options
        .user_agent
        .as_deref()
        .unwrap_or(&http.config.default_user_agent);
    let referer = options.referer.as_deref();
    let headers = options.headers.clone();
    let cookies = options.cookies.clone();

    with_retry(&http.pool, http.retry_policy(), || {
        let client = http.client().clone();
        let url = url.clone();
        let headers = headers.clone();
        let cookies = cookies.clone();
        async move {
            let mut request = client.get(url).header("User-Agent", user_agent);
            request = request.header("Accept-Encoding", ACCEPT_ENCODING_IDENTITY);

            if let Some(referer) = referer {
                request = request.header("Referer", referer);
            }

            for (name, value) in &headers {
                request = request.header(name.as_str(), value.as_str());
            }

            if let Some(cookie_list) = cookies.as_ref() {
                if !cookie_list.is_empty() {
                    request = request.header("Cookie", cookie_list.join("; "));
                }
            }

            let mut response = scoped(Some(scope), send(request))
                .await?
                .error_for_status()?;
            let final_url = response.url().clone();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.to_ascii_lowercase());
            let size_hint = response.content_length();

            let is_html = final_url.path().ends_with('/')
                || content_type
                    .as_deref()
                    .map(|value| {
                        value.starts_with("text/html") || value.starts_with("application/xhtml+xml")
                    })
                    .unwrap_or(false);

            if !is_html {
                return Ok(DiscoveryResponse {
                    final_url,
                    html: None,
                    size_hint,
                });
            }

            if final_url.as_str().len() > MAX_BASE_URL_LEN {
                return Err(EngineError::ResourceLimit {
                    resource: "recursive_page_url_bytes",
                    limit: MAX_BASE_URL_LEN,
                });
            }

            // Compressed bytes would parse as a page without links and end
            // up as a successful but empty discovery.
            if let Some(encoding) = response
                .headers()
                .get(reqwest::header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok())
                .filter(|value| is_compressed(value))
            {
                return Err(EngineError::protocol(
                    ProtocolErrorKind::InvalidResponse,
                    format!("unsupported Content-Encoding on a discovery page: {encoding}"),
                ));
            }

            if let Some(length) = size_hint {
                if length > MAX_DISCOVERY_HTML_BYTES as u64 {
                    return Err(EngineError::ResourceLimit {
                        resource: "recursive_html_bytes",
                        limit: MAX_DISCOVERY_HTML_BYTES,
                    });
                }
            }

            // Stream the body so a chunked (or lying) response cannot buffer
            // more than the discovery HTML cap in memory.
            let mut body: Vec<u8> = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                if body.len() + chunk.len() > MAX_DISCOVERY_HTML_BYTES {
                    return Err(EngineError::ResourceLimit {
                        resource: "recursive_html_bytes",
                        limit: MAX_DISCOVERY_HTML_BYTES,
                    });
                }
                body.extend_from_slice(&chunk);
            }

            Ok(DiscoveryResponse {
                final_url,
                html: Some(decode_html(&body)),
                size_hint,
            })
        }
    })
    .await
}

/// Discover file candidates reachable from a recursive HTTP/HTTPS root.
pub(crate) async fn discover(
    http: &HttpDownloader,
    root_url: &str,
    options: &DownloadOptions,
    recursive: &RecursiveOptions,
) -> Result<RecursiveManifest> {
    let mut root = normalize_url(
        root_url,
        &Url::parse(root_url)
            .map_err(|e| EngineError::invalid_input("root_url", format!("Invalid URL: {}", e)))?,
    )?;

    if recursive.max_discovery_concurrency == 0 {
        return Err(EngineError::invalid_input(
            "recursive.max_discovery_concurrency",
            "must be greater than 0",
        ));
    }

    let _scope_prefix = normalized_scope_prefix(&root, recursive)?;
    if !is_url_in_scope(&root, &root, recursive, 0) {
        return Err(EngineError::invalid_input(
            "root_url",
            "root URL is outside the configured recursive scope",
        ));
    }

    let named_root = root.clone();
    let mut queue = VecDeque::from([(root.clone(), 0usize)]);
    // Every page ever enqueued (fetched or not): dedup happens at enqueue
    // time so the frontier itself is bounded by MAX_DISCOVERED_PAGES.
    let mut seen_pages: HashSet<String> = HashSet::from([root.as_str().to_string()]);
    let mut discovered: BTreeMap<String, RecursiveEntry> = BTreeMap::new();
    // URLs, without the trailing slash, of directories whose listing was read.
    let mut listed_directories: HashSet<String> = HashSet::new();
    let mut pages_truncated = false;
    // Fetches run with bounded concurrency, but responses are processed (and
    // new pages enqueued) in queue order. That keeps the crawl breadth-first,
    // so each page is reached at its smallest depth and neither the manifest
    // nor what a limit cuts off depends on which response arrives first. On
    // error the unfinished fetches are dropped.
    let mut in_flight = FuturesOrdered::new();

    'crawl: loop {
        // Fill available fetch slots from the BFS queue.
        while in_flight.len() < recursive.max_discovery_concurrency {
            let Some((current_url, depth)) = queue.pop_front() else {
                break;
            };

            let request_url = with_root_credentials(&current_url, &root);
            let scope = RedirectScope::for_root(&root, recursive)?.named(named_root.clone());
            in_flight.push_back(async move {
                let response = match tokio::time::timeout(
                    PAGE_FETCH_TIMEOUT,
                    fetch_discovery_response(http, &request_url, options, &scope),
                )
                .await
                {
                    Ok(response) => response,
                    Err(_) => Err(EngineError::network(
                        NetworkErrorKind::Timeout,
                        format!(
                            "discovery page {} did not complete within {:?}",
                            current_url, PAGE_FETCH_TIMEOUT
                        ),
                    )),
                };
                (current_url, depth, response)
            });
        }

        let Some((current_url, depth, response)) = in_flight.next().await else {
            break; // queue drained and no fetches in flight
        };
        let response = match response {
            Ok(response) => response,
            // A dead root is a real error, and so is a redirect out of the
            // scope; a page that merely fails only loses its own subtree, so
            // log it and keep crawling.
            Err(err) if depth == 0 || matches!(err, EngineError::InvalidInput { .. }) => {
                return Err(err)
            }
            Err(err) => {
                tracing::warn!("Skipping recursive discovery page {}: {}", current_url, err);
                continue;
            }
        };

        if !is_url_in_scope(&response.final_url, &root, recursive, depth) {
            return Err(EngineError::invalid_input(
                "root_url",
                format!("redirect escaped recursive scope: {}", response.final_url),
            ));
        }

        // `/pub` redirecting to `/pub/` means the root is that directory. Its
        // scope prefix must then be `/pub/`; the prefix guessed from `/pub`
        // is the parent, and "Parent Directory" links would crawl all of it.
        if depth == 0
            && recursive.allowed_prefix.is_none()
            && !root.path().ends_with('/')
            && response.final_url.path().ends_with('/')
            && decoded_segments(root.path()).eq(decoded_segments(response.final_url.path()))
        {
            root = with_root_credentials(&response.final_url, &root);
            seen_pages.insert(response.final_url.as_str().to_string());
        }

        if let Some(html) = response.html {
            if depth >= recursive.max_depth {
                continue;
            }

            if response.final_url.path().ends_with('/') {
                let mut directory = with_root_credentials(&response.final_url, &root);
                directory.set_query(None);
                listed_directories.insert(directory.as_str().trim_end_matches('/').to_string());
            }

            let (base_href, links) = extract_links(&html);
            let base_url = base_href
                .and_then(|href| normalize_url(&href, &response.final_url).ok())
                .filter(|base| base.as_str().len() <= MAX_BASE_URL_LEN)
                .unwrap_or_else(|| response.final_url.clone());

            for link in links {
                let normalized = match normalize_url(&link, &base_url) {
                    Ok(url) => url,
                    Err(err) => {
                        tracing::debug!("Skipping malformed discovery link '{}': {}", link, err);
                        continue;
                    }
                };

                if !is_url_in_scope(&normalized, &root, recursive, depth + 1) {
                    continue;
                }

                let is_directory = normalized.path().ends_with('/');
                let mapped = if is_directory {
                    path_below_prefix(&normalized, &root, recursive)
                } else {
                    build_relative_path(&normalized, &root, recursive)
                };
                let relative_path = match mapped {
                    Ok(relative_path) => relative_path,
                    // One odd name (`a%2Fb`) must not cost the whole mirror.
                    Err(err) => {
                        tracing::warn!("Skipping discovery link '{}': {}", link, err);
                        continue;
                    }
                };

                if is_directory {
                    // A directory page at `max_depth` would be fetched but
                    // never parsed (its links would exceed the depth), so
                    // don't spend a request or a page-budget slot on it.
                    if depth + 1 >= recursive.max_depth || pages_truncated {
                        continue;
                    }
                    if subtree_is_excluded(&relative_path, recursive) {
                        continue;
                    }
                    // Autoindex sort links (`?C=N;O=D`, ...) address the same
                    // directory page, so strip the query before dedup/enqueue.
                    // File URLs keep their query: it may be load-bearing.
                    let mut normalized = normalized;
                    normalized.set_query(None);
                    if seen_pages.contains(normalized.as_str()) {
                        continue;
                    }
                    if seen_pages.len() >= MAX_DISCOVERED_PAGES {
                        tracing::warn!(
                            "Recursive discovery reached the page limit ({}); results are truncated",
                            MAX_DISCOVERED_PAGES
                        );
                        pages_truncated = true;
                        continue;
                    }
                    seen_pages.insert(normalized.as_str().to_string());
                    queue.push_back((normalized, depth + 1));
                    continue;
                }

                if !path_is_selected(&relative_path, recursive) {
                    continue;
                }

                if discovered.len() >= MAX_DISCOVERED_FILES {
                    tracing::warn!(
                        "Recursive discovery reached the file limit ({}); results are truncated",
                        MAX_DISCOVERED_FILES
                    );
                    break 'crawl;
                }

                insert_entry(
                    &mut discovered,
                    RecursiveEntry {
                        url: with_root_credentials(&normalized, &root).to_string(),
                        relative_path,
                        size_hint: None,
                    },
                    recursive,
                )?;
            }
        } else {
            let relative_path = match build_relative_path(&response.final_url, &root, recursive) {
                Ok(relative_path) => relative_path,
                Err(err) if depth == 0 => return Err(err),
                Err(err) => {
                    tracing::warn!("Skipping recursive discovery page {}: {}", current_url, err);
                    continue;
                }
            };
            if !path_is_selected(&relative_path, recursive) {
                continue;
            }

            if discovered.len() >= MAX_DISCOVERED_FILES {
                tracing::warn!(
                    "Recursive discovery reached the file limit ({}); results are truncated",
                    MAX_DISCOVERED_FILES
                );
                break 'crawl;
            }

            insert_entry(
                &mut discovered,
                RecursiveEntry {
                    url: with_root_credentials(&response.final_url, &root).to_string(),
                    relative_path,
                    size_hint: response.size_hint,
                },
                recursive,
            )?;
        }
    }

    // `releases` next to a listed `releases/` is that same directory; as a
    // file it would hold the listing's HTML and block the directory on disk.
    discovered.retain(|_, entry| !listed_directories.contains(&entry.url));
    resolve_file_directory_conflicts(&mut discovered, recursive)?;

    Ok(RecursiveManifest {
        root_url: root.to_string(),
        entries: discovered.into_values().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::{
        build_relative_path, insert_entry, is_url_in_scope, normalize_path, normalize_url,
        normalized_scope_prefix, path_is_selected, pattern_matches, MAX_DISCOVERED_FILES,
        MAX_DISCOVERED_PAGES,
    };
    use crate::types::RecursiveOptions;
    use crate::{DownloadEngine, DownloadOptions, EngineConfig, EngineError, RecursiveEntry};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tempfile::TempDir;
    use tokio::time::timeout;
    use url::Url;
    use wiremock::matchers::{header, method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn normalize_url_resolves_relative_paths_and_strips_fragments() {
        let base = Url::parse("https://example.com/pub/index.html").unwrap();

        let normalized = normalize_url("./releases/app.tar.gz#download", &base).unwrap();

        assert_eq!(
            normalized.as_str(),
            "https://example.com/pub/releases/app.tar.gz"
        );
    }

    #[test]
    fn normalize_url_collapses_parent_segments() {
        let base = Url::parse("https://example.com/pub/").unwrap();

        let normalized = normalize_url("../../etc/passwd", &base).unwrap();
        assert_eq!(normalized.as_str(), "https://example.com/etc/passwd");
    }

    #[test]
    fn normalize_url_rejects_unsupported_schemes() {
        let base = Url::parse("https://example.com/pub/").unwrap();

        let err = normalize_url("javascript:alert(1)", &base).unwrap_err();
        assert!(err.to_string().contains("Unsupported scheme"));
    }

    #[test]
    fn normalize_path_preserves_directory_suffix() {
        let normalized = normalize_path("/pub/releases/./v1/", true).unwrap();
        assert_eq!(normalized, "/pub/releases/v1/");
    }

    #[test]
    fn normalized_scope_prefix_uses_parent_for_index_pages() {
        let root = Url::parse("https://example.com/pub/index.html").unwrap();
        let recursive = RecursiveOptions::default();

        let prefix = normalized_scope_prefix(&root, &recursive).unwrap();
        assert_eq!(prefix, "/pub/");
    }

    #[test]
    fn normalized_scope_prefix_honors_explicit_prefix() {
        let root = Url::parse("https://example.com/pub/index.html").unwrap();
        let recursive = RecursiveOptions {
            allowed_prefix: Some("pub/releases".to_string()),
            ..RecursiveOptions::default()
        };

        let prefix = normalized_scope_prefix(&root, &recursive).unwrap();
        assert_eq!(prefix, "/pub/releases/");
    }

    #[test]
    fn scope_rejects_cross_host_links() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let other = Url::parse("https://cdn.example.com/pub/file.tar.gz").unwrap();

        assert!(!is_url_in_scope(
            &other,
            &root,
            &RecursiveOptions::default(),
            1
        ));
    }

    #[test]
    fn same_host_only_compares_scheme_and_port_too() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let recursive = RecursiveOptions::default();
        assert!(is_url_in_scope(
            &Url::parse("https://example.com/pub/a.bin").unwrap(),
            &root,
            &recursive,
            1
        ));
        assert!(!is_url_in_scope(
            &Url::parse("http://example.com/pub/a.bin").unwrap(),
            &root,
            &recursive,
            1
        ));
        assert!(!is_url_in_scope(
            &Url::parse("https://example.com:8443/pub/a.bin").unwrap(),
            &root,
            &recursive,
            1
        ));
    }

    #[test]
    fn relative_paths_reject_decoded_separators() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let recursive = RecursiveOptions::default();
        // `%2F` decodes to a separator inside one segment.
        let url = Url::parse("https://example.com/pub/a%2F..%2Fb.bin").unwrap();
        assert!(build_relative_path(&url, &root, &recursive).is_err());
        // `%2e%2e` decodes to `..`.
        let url = Url::parse("https://example.com/pub/x/%2e%2e%2e/b.bin").unwrap();
        let rel = build_relative_path(&url, &root, &recursive).unwrap();
        assert_eq!(rel, PathBuf::from("x/.../b.bin"));
        let url = Url::parse("https://example.com/pub/my%20dir/file%20name.bin").unwrap();
        assert_eq!(
            build_relative_path(&url, &root, &recursive).unwrap(),
            PathBuf::from("my dir/file name.bin")
        );
    }

    #[test]
    fn scope_rejects_sibling_directories() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let sibling = Url::parse("https://example.com/public/file.tar.gz").unwrap();

        assert!(!is_url_in_scope(
            &sibling,
            &root,
            &RecursiveOptions::default(),
            1
        ));
    }

    #[test]
    fn scope_rejects_paths_that_escape_the_root_prefix() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let escaped = Url::parse("https://example.com/etc/passwd").unwrap();

        assert!(!is_url_in_scope(
            &escaped,
            &root,
            &RecursiveOptions::default(),
            1
        ));
    }

    #[test]
    fn scope_accepts_nested_paths_under_root_prefix() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let nested = Url::parse("https://example.com/pub/releases/v1/app.tar.gz").unwrap();

        assert!(is_url_in_scope(
            &nested,
            &root,
            &RecursiveOptions::default(),
            2
        ));
    }

    #[test]
    fn scope_rejects_urls_beyond_max_depth() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let nested = Url::parse("https://example.com/pub/releases/v1/app.tar.gz").unwrap();
        let recursive = RecursiveOptions {
            max_depth: 1,
            ..RecursiveOptions::default()
        };

        assert!(!is_url_in_scope(&nested, &root, &recursive, 2));
    }

    #[test]
    fn build_relative_path_preserves_nested_structure() {
        let root = Url::parse("https://example.com/pub/").unwrap();
        let url = Url::parse("https://example.com/pub/releases/v1/app.tar.gz").unwrap();

        let relative = build_relative_path(&url, &root, &RecursiveOptions::default()).unwrap();
        assert_eq!(relative, PathBuf::from("releases/v1/app.tar.gz"));
    }

    #[test]
    fn pattern_matches_supports_wildcards() {
        assert!(pattern_matches("*.txt", "readme.txt"));
        assert!(pattern_matches("releases/*", "releases/app.tar.gz"));
        assert!(pattern_matches("release-?.txt", "release-a.txt"));
        assert!(!pattern_matches("*.txt", "archive.tar.gz"));
    }

    #[test]
    fn path_selection_uses_exclude_precedence() {
        let recursive = RecursiveOptions {
            include_patterns: vec!["*.txt".to_string()],
            exclude_patterns: vec!["readme.txt".to_string()],
            ..RecursiveOptions::default()
        };

        assert!(!path_is_selected(&PathBuf::from("readme.txt"), &recursive));
        assert!(path_is_selected(&PathBuf::from("notes.txt"), &recursive));
        assert!(!path_is_selected(
            &PathBuf::from("archive.tar.gz"),
            &recursive
        ));
    }

    #[test]
    fn insert_entry_rejects_colliding_relative_paths() {
        let mut discovered = BTreeMap::new();
        let recursive = RecursiveOptions::default();

        insert_entry(
            &mut discovered,
            RecursiveEntry {
                url: "https://example.com/pub/file.txt?one".to_string(),
                relative_path: PathBuf::from("file.txt"),
                size_hint: None,
            },
            &recursive,
        )
        .unwrap();

        let err = insert_entry(
            &mut discovered,
            RecursiveEntry {
                url: "https://example.com/pub/file.txt?two".to_string(),
                relative_path: PathBuf::from("file.txt"),
                size_hint: None,
            },
            &recursive,
        )
        .unwrap_err();

        assert!(matches!(err, EngineError::AlreadyExists(_)));
    }

    async fn create_engine(temp_dir: &TempDir) -> std::sync::Arc<DownloadEngine> {
        let config = EngineConfig {
            download_dir: temp_dir.path().to_path_buf(),
            ..Default::default()
        };

        DownloadEngine::new(config).await.unwrap()
    }

    #[tokio::test]
    async fn discover_builds_manifest_for_nested_directory_indexes() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .and(header(
                "user-agent",
                format!("gosh-dl/{}", env!("CARGO_PKG_VERSION")).as_str(),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="releases/">releases/</a>
                            <a href="readme.txt">readme.txt</a>
                            <a href="https://other.example.com/file.txt">external</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/pub/releases/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="app.tar.gz">app.tar.gz</a>
                            <a href="../ignore.txt">ignore.txt</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            paths,
            vec!["ignore.txt", "readme.txt", "releases/app.tar.gz"]
        );
    }

    #[tokio::test]
    async fn discover_concurrent_matches_sequential_manifest() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        let dir_page = |links: &[&str]| {
            let body = links
                .iter()
                .map(|link| format!(r#"<a href="{link}">{link}</a>"#))
                .collect::<String>();
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/html")
                .set_body_string(format!("<html><body>{body}</body></html>"))
        };

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(dir_page(&["a/", "b/", "c/", "top.txt"]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/pub/a/"))
            .respond_with(dir_page(&["one.bin", "nested/"]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/pub/a/nested/"))
            .respond_with(dir_page(&["deep.bin"]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/pub/b/"))
            .respond_with(dir_page(&["two.bin"]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/pub/c/"))
            .respond_with(dir_page(&[]))
            .mount(&server)
            .await;

        let root = format!("{}/pub/", server.uri());
        let sequential = engine
            .discover_http_recursive(
                &root,
                &DownloadOptions::default(),
                &RecursiveOptions {
                    max_discovery_concurrency: 1,
                    ..RecursiveOptions::default()
                },
            )
            .await
            .unwrap();
        let concurrent = engine
            .discover_http_recursive(
                &root,
                &DownloadOptions::default(),
                &RecursiveOptions {
                    max_discovery_concurrency: 4,
                    ..RecursiveOptions::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(sequential, concurrent);
        let paths: Vec<_> = concurrent
            .entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            paths,
            vec!["a/nested/deep.bin", "a/one.bin", "b/two.bin", "top.txt"]
        );
    }

    #[tokio::test]
    async fn discover_treats_non_html_root_as_single_file() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/archive.tar.gz"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "application/gzip")
                    .insert_header("Content-Length", "12")
                    .set_body_bytes(b"hello world!".to_vec()),
            )
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/archive.tar.gz", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(
            manifest.entries[0].relative_path,
            PathBuf::from("archive.tar.gz")
        );
        assert_eq!(manifest.entries[0].size_hint, Some(12));
    }

    #[tokio::test]
    async fn discover_propagates_headers_and_cookies() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/private/"))
            .and(header("authorization", "Bearer token"))
            .and(header("cookie", "session=abc"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"<html><body><a href="file.bin">file.bin</a></body></html>"#,
                    ),
            )
            .mount(&server)
            .await;

        let options = DownloadOptions {
            headers: vec![("Authorization".to_string(), "Bearer token".to_string())],
            cookies: Some(vec!["session=abc".to_string()]),
            ..DownloadOptions::default()
        };

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/private/", server.uri()),
                &options,
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].relative_path, PathBuf::from("file.bin"));
    }

    #[tokio::test]
    async fn add_http_recursive_downloads_child_files() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="readme.txt">readme.txt</a>
                            <a href="releases/">releases/</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/pub/releases/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"<html><body><a href="app.tar.gz">app.tar.gz</a></body></html>"#,
                    ),
            )
            .mount(&server)
            .await;

        for file_path in ["/pub/readme.txt", "/pub/releases/app.tar.gz"] {
            Mock::given(method("HEAD"))
                .and(path(file_path))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("Content-Length", "11")
                        .insert_header("Accept-Ranges", "bytes"),
                )
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path(file_path))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("Content-Length", "11")
                        .set_body_bytes(b"hello world".to_vec()),
                )
                .mount(&server)
                .await;
        }

        let job = engine
            .add_http_recursive(
                &format!("{}/pub/", server.uri()),
                DownloadOptions::default(),
                RecursiveOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(job.child_ids.len(), 2);

        timeout(Duration::from_secs(10), async {
            loop {
                let statuses = job
                    .child_ids
                    .iter()
                    .filter_map(|id| engine.status(*id))
                    .collect::<Vec<_>>();
                if statuses
                    .iter()
                    .all(|status| matches!(status.state, crate::DownloadState::Completed))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(temp_dir.path().join("readme.txt"))
                .await
                .unwrap(),
            "hello world"
        );
        assert_eq!(
            tokio::fs::read_to_string(temp_dir.path().join("releases").join("app.tar.gz"))
                .await
                .unwrap(),
            "hello world"
        );
    }

    #[tokio::test]
    async fn discover_applies_include_and_exclude_patterns_to_files() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="readme.txt">readme.txt</a>
                            <a href="archive.tar.gz">archive.tar.gz</a>
                            <a href="releases/">releases/</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/pub/releases/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="notes.txt">notes.txt</a>
                            <a href="app.tar.gz">app.tar.gz</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        let recursive = RecursiveOptions {
            include_patterns: vec!["*.txt".to_string()],
            exclude_patterns: vec!["readme.txt".to_string()],
            ..RecursiveOptions::default()
        };

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &recursive,
            )
            .await
            .unwrap();

        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, vec!["releases/notes.txt"]);
    }

    #[tokio::test]
    async fn discover_strips_autoindex_queries_from_directory_links() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="?C=N;O=D">Name</a>
                            <a href="?C=M;O=A">Last modified</a>
                            <a href="?C=S;O=A">Size</a>
                            <a href="releases/">releases/</a>
                            <a href="releases/?C=N;O=D">releases sorted</a>
                            <a href="report.bin?version=2">report.bin</a>
                        </body></html>
                        "#,
                    ),
            )
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/pub/releases/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="?C=M;O=D">Last modified</a>
                            <a href="app.tar.gz">app.tar.gz</a>
                        </body></html>
                        "#,
                    ),
            )
            .expect(1)
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, vec!["releases/app.tar.gz", "report.bin"]);

        // File URLs keep their query string; it may be load-bearing.
        let report = manifest
            .entries
            .iter()
            .find(|entry| entry.relative_path == Path::new("report.bin"))
            .unwrap();
        assert!(
            report.url.ends_with("/pub/report.bin?version=2"),
            "unexpected file URL: {}",
            report.url
        );

        // MockServer verifies the .expect(1) counters on drop: each directory
        // page is fetched exactly once despite the sort-link variants.
    }

    #[tokio::test]
    async fn discover_truncates_at_page_limit() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        let dir_count = MAX_DISCOVERED_PAGES + 100;
        let root_body = (0..dir_count)
            .map(|idx| format!(r#"<a href="d{idx}/">d{idx}/</a>"#))
            .collect::<String>();

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(format!("<html><body>{root_body}</body></html>")),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path_regex(r"^/pub/d\d+/$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"<html><body><a href="file.bin">file.bin</a></body></html>"#,
                    ),
            )
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions {
                    max_discovery_concurrency: 1,
                    ..RecursiveOptions::default()
                },
            )
            .await
            .unwrap();

        // The root page plus MAX_DISCOVERED_PAGES - 1 directory pages are
        // fetched before the limit stops the crawl; each directory
        // contributes one file to the truncated manifest.
        assert_eq!(manifest.entries.len(), MAX_DISCOVERED_PAGES - 1);
    }

    #[tokio::test]
    async fn discover_truncates_at_file_limit() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        let file_count = MAX_DISCOVERED_FILES + 50;
        let body = (0..file_count)
            .map(|idx| format!(r#"<a href="f{idx:05}.bin">f{idx:05}.bin</a>"#))
            .collect::<String>();

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(format!("<html><body>{body}</body></html>")),
            )
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        assert_eq!(manifest.entries.len(), MAX_DISCOVERED_FILES);
    }

    #[tokio::test]
    async fn discover_skips_pages_that_fail_to_fetch() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="broken/">broken/</a>
                            <a href="good/">good/</a>
                            <a href="top.txt">top.txt</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        // "/pub/broken/" has no mock and returns 404; the crawl should keep
        // the rest of the discovery instead of aborting.
        Mock::given(method("GET"))
            .and(path("/pub/good/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"<html><body><a href="file.bin">file.bin</a></body></html>"#,
                    ),
            )
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, vec!["good/file.bin", "top.txt"]);
    }

    #[tokio::test]
    async fn discover_fails_when_root_fetch_fails() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        // No mock for the root: wiremock answers 404.
        let err = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap_err();

        assert!(
            matches!(err, EngineError::Network { .. }),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn discover_skips_oversized_nested_page() {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pub/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(
                        r#"
                        <html><body>
                            <a href="huge/">huge/</a>
                            <a href="ok.txt">ok.txt</a>
                        </body></html>
                        "#,
                    ),
            )
            .mount(&server)
            .await;

        let oversized = "x".repeat(super::MAX_DISCOVERY_HTML_BYTES + 1);
        Mock::given(method("GET"))
            .and(path("/pub/huge/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html")
                    .set_body_string(oversized),
            )
            .mount(&server)
            .await;

        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub/", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();

        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.relative_path.to_string_lossy().to_string())
            .collect();
        assert_eq!(paths, vec!["ok.txt"]);
    }

    fn html_response(body: impl Into<Vec<u8>>) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .insert_header("Content-Type", "text/html")
            .set_body_bytes(body)
    }

    fn links_page(links: &[&str]) -> ResponseTemplate {
        html_response(
            links
                .iter()
                .map(|link| format!(r#"<a href="{link}">x</a>"#))
                .collect::<String>(),
        )
    }

    async fn mount_page(server: &MockServer, route: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// Run a discovery and return `(relative path, URL)` pairs.
    async fn try_discover(
        root: &str,
        recursive: &RecursiveOptions,
    ) -> crate::Result<Vec<(String, String)>> {
        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let manifest = engine
            .discover_http_recursive(root, &DownloadOptions::default(), recursive)
            .await?;
        Ok(manifest
            .entries
            .into_iter()
            .map(|entry| {
                let relative = entry.relative_path.to_string_lossy().replace('\\', "/");
                (relative, entry.url)
            })
            .collect())
    }

    async fn discover_paths(root: &str, recursive: &RecursiveOptions) -> Vec<String> {
        try_discover(root, recursive)
            .await
            .unwrap()
            .into_iter()
            .map(|(relative, _)| relative)
            .collect()
    }

    #[tokio::test]
    async fn discover_resolves_links_against_base_href() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            html_response(
                r#"<html><head><base href="/pub/files/"></head>
                   <body><a href="a.bin">a</a></body></html>"#,
            ),
        )
        .await;

        let entries = try_discover(
            &format!("{}/pub/", server.uri()),
            &RecursiveOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            entries,
            vec![(
                "files/a.bin".to_string(),
                format!("{}/pub/files/a.bin", server.uri())
            )]
        );
    }

    #[tokio::test]
    async fn oversized_base_href_is_ignored() {
        let server = MockServer::start().await;
        let base = format!(
            r#"<base href="/pub/{}/"><a href="a.bin">a</a>"#,
            "b".repeat(20_000)
        );
        mount_page(&server, "/pub/", html_response(base)).await;
        assert_eq!(
            discover_paths(
                &format!("{}/pub/", server.uri()),
                &RecursiveOptions::default()
            )
            .await,
            vec!["a.bin"]
        );
    }

    #[tokio::test]
    async fn discover_reads_links_inside_noscript() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            html_response(r#"<body><noscript><a href="a.bin">a</a></noscript></body>"#),
        )
        .await;
        assert_eq!(
            discover_paths(
                &format!("{}/pub/", server.uri()),
                &RecursiveOptions::default()
            )
            .await,
            vec!["a.bin"]
        );
    }

    #[tokio::test]
    async fn slashless_directory_root_does_not_widen_the_scope() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub",
            ResponseTemplate::new(301).insert_header("Location", "/pub/"),
        )
        .await;
        mount_page(&server, "/pub/", links_page(&["../", "a.bin"])).await;
        mount_page(&server, "/", links_page(&["pub/", "secret.bin"])).await;

        let temp_dir = TempDir::new().unwrap();
        let engine = create_engine(&temp_dir).await;
        let manifest = engine
            .discover_http_recursive(
                &format!("{}/pub", server.uri()),
                &DownloadOptions::default(),
                &RecursiveOptions::default(),
            )
            .await
            .unwrap();
        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|entry| entry.relative_path.clone())
            .collect();
        assert_eq!(paths, vec![PathBuf::from("a.bin")]);
        // The engine derives the children's redirect scope from this URL.
        assert_eq!(manifest.root_url, format!("{}/pub/", server.uri()));
    }

    #[tokio::test]
    async fn discover_keeps_root_url_credentials_for_nested_pages_and_files() {
        let server = MockServer::start().await;
        // base64("user:pass")
        let auth = "Basic dXNlcjpwYXNz";
        for (route, links) in [
            ("/pub/", vec!["sub/", "/pub/abs.bin", "top.bin"]),
            ("/pub/sub/", vec!["nested.bin"]),
        ] {
            Mock::given(method("GET"))
                .and(path(route))
                .and(header("authorization", auth))
                .respond_with(links_page(&links))
                .mount(&server)
                .await;
        }

        let authority = server.address().to_string();
        let entries = try_discover(
            &format!("http://user:pass@{authority}/pub/"),
            &RecursiveOptions::default(),
        )
        .await
        .unwrap();
        let expected: Vec<_> = ["abs.bin", "sub/nested.bin", "top.bin"]
            .into_iter()
            .map(|name| {
                (
                    name.to_string(),
                    format!("http://user:pass@{authority}/pub/{name}"),
                )
            })
            .collect();
        assert_eq!(entries, expected);
    }

    #[tokio::test]
    async fn root_url_credentials_stay_on_the_root_origin() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            links_page(&["http://other.invalid/pub/x.bin"]),
        )
        .await;
        let entries = try_discover(
            &format!("http://user:pass@{}/pub/", server.address()),
            &RecursiveOptions {
                same_host_only: false,
                ..RecursiveOptions::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            entries,
            vec![(
                "x.bin".to_string(),
                "http://other.invalid/pub/x.bin".to_string()
            )]
        );
    }

    #[tokio::test]
    async fn equivalent_percent_encodings_are_one_file() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            links_page(&["a~b.bin", "a%7Eb.bin", "a%7eb.bin", "c%2b.bin", "c+.bin"]),
        )
        .await;
        assert_eq!(
            discover_paths(
                &format!("{}/pub/", server.uri()),
                &RecursiveOptions::default()
            )
            .await,
            vec!["a~b.bin", "c+.bin"]
        );
    }

    #[test]
    fn scope_compares_decoded_path_segments() {
        let recursive = RecursiveOptions::default();
        let root = Url::parse("https://example.com/~user/[x]/").unwrap();
        for in_scope in [
            "https://example.com/~user/[x]/a.bin",
            "https://example.com/%7Euser/%5Bx%5D/a.bin",
            "https://example.com/%7euser/%5bx%5d/a.bin",
        ] {
            let url = Url::parse(in_scope).unwrap();
            assert!(is_url_in_scope(&url, &root, &recursive, 1), "{in_scope}");
            assert_eq!(
                build_relative_path(&url, &root, &recursive).unwrap(),
                PathBuf::from("a.bin"),
                "{in_scope}"
            );
        }
        // An encoded separator never counts as one.
        let url = Url::parse("https://example.com/~user%2F[x]/a.bin").unwrap();
        assert!(!is_url_in_scope(&url, &root, &recursive, 1));
    }

    #[test]
    fn allowed_prefix_may_be_written_unencoded() {
        let root = Url::parse("https://example.com/my files/été/").unwrap();
        let recursive = RecursiveOptions {
            allowed_prefix: Some("/my files/".to_string()),
            ..RecursiveOptions::default()
        };
        let url = root.join("a.bin").unwrap();
        assert!(is_url_in_scope(&url, &root, &recursive, 1));
        assert_eq!(
            build_relative_path(&url, &root, &recursive).unwrap(),
            PathBuf::from("été/a.bin")
        );
    }

    #[tokio::test]
    async fn one_unmappable_link_does_not_abort_discovery() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            links_page(&["group%2Fproject", "back%5Cslash.txt", "ok.bin", "..%2Fup/"]),
        )
        .await;
        // A server that decodes `%2F` before routing would list the parent.
        mount_page(&server, "/pub/..%2Fup/", links_page(&["leak.bin"])).await;
        assert_eq!(
            discover_paths(
                &format!("{}/pub/", server.uri()),
                &RecursiveOptions::default()
            )
            .await,
            vec!["ok.bin"]
        );
    }

    #[tokio::test]
    async fn slashless_link_to_a_crawled_directory_is_not_a_file() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            links_page(&["/pub", "releases", "releases/", "top.bin"]),
        )
        .await;
        mount_page(
            &server,
            "/pub/releases/",
            links_page(&["/pub", "/pub/releases", "app.bin"]),
        )
        .await;
        assert_eq!(
            discover_paths(
                &format!("{}/pub/", server.uri()),
                &RecursiveOptions::default()
            )
            .await,
            vec!["releases/app.bin", "top.bin"]
        );
    }

    #[tokio::test]
    async fn file_that_is_also_a_directory_is_a_collision() {
        let server = MockServer::start().await;
        // `a-z.bin` sorts between `a` and `a/b.bin`.
        mount_page(&server, "/pub/", links_page(&["a", "a-z.bin", "a/b/c.bin"])).await;
        let root = format!("{}/pub/", server.uri());

        let err = try_discover(&root, &RecursiveOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::AlreadyExists(_)), "{err}");

        let overwrite = RecursiveOptions {
            overwrite_existing: true,
            ..RecursiveOptions::default()
        };
        assert_eq!(
            discover_paths(&root, &overwrite).await,
            vec!["a-z.bin", "a/b/c.bin"]
        );
    }

    #[tokio::test]
    async fn patterns_see_the_remote_path_when_flattening() {
        let server = MockServer::start().await;
        mount_page(&server, "/pub/", links_page(&["private/", "public/"])).await;
        mount_page(&server, "/pub/private/", links_page(&["secret.bin"])).await;
        mount_page(&server, "/pub/public/", links_page(&["open.bin"])).await;
        let root = format!("{}/pub/", server.uri());

        let exclude = RecursiveOptions {
            preserve_paths: false,
            exclude_patterns: vec!["private/*".to_string()],
            ..RecursiveOptions::default()
        };
        assert_eq!(discover_paths(&root, &exclude).await, vec!["open.bin"]);

        let include = RecursiveOptions {
            preserve_paths: false,
            include_patterns: vec!["private/*".to_string()],
            ..RecursiveOptions::default()
        };
        assert_eq!(discover_paths(&root, &include).await, vec!["secret.bin"]);
    }

    #[test]
    fn question_mark_matches_one_character_not_one_byte() {
        assert!(pattern_matches("caf?.txt", "café.txt"));
        assert!(!pattern_matches("caf??.txt", "café.txt"));
    }

    #[tokio::test]
    async fn excluded_directories_are_not_requested() {
        let server = MockServer::start().await;
        mount_page(&server, "/pub/", links_page(&["private/", "a.bin"])).await;
        // Typical access control: bounce to a login page outside the root.
        Mock::given(method("GET"))
            .and(path("/pub/private/"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/login"))
            .expect(0)
            .mount(&server)
            .await;
        mount_page(&server, "/login", html_response("login")).await;

        let recursive = RecursiveOptions {
            exclude_patterns: vec!["private/*".to_string()],
            ..RecursiveOptions::default()
        };
        assert_eq!(
            discover_paths(&format!("{}/pub/", server.uri()), &recursive).await,
            vec!["a.bin"]
        );
    }

    #[test]
    fn only_patterns_covering_a_whole_subtree_prune_it() {
        let recursive = |pattern: &str| RecursiveOptions {
            exclude_patterns: vec![pattern.to_string()],
            ..RecursiveOptions::default()
        };
        let dir = Path::new("private");
        for pattern in ["private/*", "private*", "*", "*/*"] {
            assert!(super::subtree_is_excluded(dir, &recursive(pattern)));
        }
        for pattern in ["private", "private/", "private/*.txt", "*.bin", "other/*"] {
            assert!(!super::subtree_is_excluded(dir, &recursive(pattern)));
        }
    }

    #[tokio::test]
    async fn manifest_does_not_depend_on_response_timing() {
        let server = MockServer::start().await;
        // `shared/` is two levels down via `slow/` and three via `fast/mid/`;
        // only the short route leaves enough depth for `shared/leaf/`.
        mount_page(&server, "/pub/", links_page(&["slow/", "fast/"])).await;
        mount_page(
            &server,
            "/pub/slow/",
            links_page(&["/pub/shared/"]).set_delay(Duration::from_millis(250)),
        )
        .await;
        mount_page(&server, "/pub/fast/", links_page(&["mid/"])).await;
        mount_page(&server, "/pub/fast/mid/", links_page(&["/pub/shared/"])).await;
        mount_page(&server, "/pub/shared/", links_page(&["leaf/"])).await;
        mount_page(&server, "/pub/shared/leaf/", links_page(&["deep.bin"])).await;

        for max_discovery_concurrency in [1, 4] {
            let recursive = RecursiveOptions {
                max_depth: 4,
                max_discovery_concurrency,
                ..RecursiveOptions::default()
            };
            assert_eq!(
                discover_paths(&format!("{}/pub/", server.uri()), &recursive).await,
                vec!["shared/leaf/deep.bin"],
                "concurrency {max_discovery_concurrency}"
            );
        }
    }

    #[tokio::test]
    async fn non_utf8_pages_are_decoded_as_windows_1252() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/html; charset=ISO-8859-1")
                .set_body_bytes(b"<a href=\"caf\xe9 \x80.txt\">x</a>".to_vec()),
        )
        .await;
        let entries = try_discover(
            &format!("{}/pub/", server.uri()),
            &RecursiveOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            entries,
            vec![(
                "café €.txt".to_string(),
                format!("{}/pub/caf%C3%A9%20%E2%82%AC.txt", server.uri())
            )]
        );
    }

    #[tokio::test]
    async fn compressed_root_page_is_an_error_not_an_empty_manifest() {
        let server = MockServer::start().await;
        mount_page(
            &server,
            "/pub/",
            html_response(vec![0x1f, 0x8b, 0x08, 0x00]).insert_header("Content-Encoding", "gzip"),
        )
        .await;
        let err = try_discover(
            &format!("{}/pub/", server.uri()),
            &RecursiveOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("gzip"), "{err}");
    }

    #[test]
    fn hostile_markup_is_scanned_in_linear_time() {
        let start = std::time::Instant::now();
        let nested = format!("{}<a href=x>x</a>", "<div>".repeat(20_000));
        assert_eq!(super::extract_links(&nested).1, vec!["x"]);
        let attributes = (0..20_000).map(|i| format!("a{i}=1 ")).collect::<String>();
        let wide = format!("<a {attributes} href=y>y</a>");
        assert_eq!(super::extract_links(&wide).1, vec!["y"]);
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(3), "took {elapsed:?}");
    }

    #[test]
    fn extract_links_follows_html_tokenization() {
        let html = r#"<!doctype html><title><a href="title"></title>
            <!-- <a href="comment"> --><!--><a href='single "quoted"'>1</a>
            <script>"<a href='script'>"</SCRIPT ><A class="a>b" HREF = "x&amp;y">2</A>
            <a href=dir/>3</a><a data-href="no">4</a><a href="first" href="second">5</a>
            <base target="_blank"><base href="b1/"><base href="b2/">
            <a href="unterminated"#;
        let (base, links) = super::extract_links(html);
        assert_eq!(base.as_deref(), Some("b1/"));
        assert_eq!(links, vec!["single \"quoted\"", "x&y", "dir/", "first"]);
    }

    #[test]
    fn only_real_compressions_reject_a_page() {
        for encoding in ["gzip", "identity, BR", " zstd "] {
            assert!(super::is_compressed(encoding), "{encoding}");
        }
        for encoding in ["", "identity", "none", "utf-8"] {
            assert!(!super::is_compressed(encoding), "{encoding}");
        }
    }

    #[tokio::test]
    async fn pages_with_oversized_urls_are_skipped() {
        let server = MockServer::start().await;
        // Each short link on this page would become a 20 KB entry URL.
        let dir = "d".repeat(20_000);
        mount_page(
            &server,
            "/pub/",
            links_page(&[&format!("{dir}/"), "ok.bin"]),
        )
        .await;
        mount_page(&server, &format!("/pub/{dir}/"), links_page(&["1", "2"])).await;
        assert_eq!(
            discover_paths(
                &format!("{}/pub/", server.uri()),
                &RecursiveOptions::default()
            )
            .await,
            vec!["ok.bin"]
        );
    }
}
