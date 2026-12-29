#![cfg(feature = "http")]
//! HTTP regression tests for defects found while preparing 0.8.0: what
//! happens to files, partial files, and states around pausing, cancelling,
//! repairing, retrying, and restarting.
//!
//! Each test documents the original failure in its doc comment so the
//! behaviour it guards is clear without reading the fix.

use gosh_dl::http::ExpectedChecksum;
use gosh_dl::storage::{MemoryStorage, Storage};
use gosh_dl::{
    DownloadEngine, DownloadId, DownloadOptions, DownloadState, EngineConfig, FileConflictPolicy,
    HttpConfig,
};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn config(dir: &TempDir) -> EngineConfig {
    EngineConfig {
        download_dir: dir.path().into(),
        http: HttpConfig {
            max_retries: 0,
            retry_delay_ms: 10,
            max_retry_delay_ms: 20,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A configuration under which even small files are split into segments.
fn segmented_config(dir: &TempDir) -> EngineConfig {
    EngineConfig {
        min_segment_size: 1024,
        max_connections_per_download: 4,
        ..config(dir)
    }
}

fn body(len: usize, seed: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 7 + seed) % 251) as u8).collect()
}

fn sha256(data: &[u8]) -> ExpectedChecksum {
    use sha2::{Digest, Sha256};
    let hex: String = Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    ExpectedChecksum::sha256(hex)
}

fn part_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.ends_with(".part"))
        .collect();
    names.sort();
    names
}

async fn wait_for(
    engine: &DownloadEngine,
    id: DownloadId,
    mut done: impl FnMut(&DownloadState) -> bool,
) -> DownloadState {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let state = engine.status(id).expect("download should exist").state;
            if done(&state) {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("download did not reach the expected state in time")
}

async fn finished(engine: &DownloadEngine, id: DownloadId) -> DownloadState {
    wait_for(engine, id, DownloadState::is_finished).await
}

/// Wait until `count` partial files hold data. (Progress is reported at
/// intervals, so it says nothing about a transfer that stalls right away.)
async fn wait_for_partial_data(dir: &TempDir, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let written = part_files(dir.path())
            .iter()
            .filter(|name| std::fs::metadata(dir.path().join(name)).is_ok_and(|m| m.len() > 0))
            .count();
        if written == count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {count} partial files with data, found {written}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct Request {
    method: String,
    path: String,
    /// Inclusive bounds of the `Range` header; an open end is `None`.
    range: Option<(usize, Option<usize>)>,
    /// The whole request head, in lower case.
    #[cfg(feature = "recursive-http")]
    head: String,
}

/// Read one request head from `sock`.
async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if sock.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        buf.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    let mut words = text.split(' ');
    Some(Request {
        method: words.next()?.to_string(),
        path: words.next()?.to_string(),
        range: text.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("range") {
                return None;
            }
            let (start, end) = value.trim().strip_prefix("bytes=")?.split_once('-')?;
            Some((start.parse().ok()?, end.parse().ok()))
        }),
        #[cfg(feature = "recursive-http")]
        head: text.to_ascii_lowercase(),
    })
}

/// A one-request-per-connection HTTP server; `handler` writes the response.
async fn serve<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(Request, TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some(request) = read_request(&mut sock).await {
                    handler(request, sock).await;
                }
            });
        }
    });
    addr
}

async fn send(sock: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n");
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body).await;
    let _ = sock.shutdown().await;
}

/// Serve `data` correctly, honouring ranges.
async fn send_file(request: &Request, sock: &mut TcpStream, data: &[u8]) {
    let total = data.len();
    match request.range {
        Some((start, end)) if start < total => {
            let end = end.unwrap_or(total - 1).min(total - 1);
            let slice = &data[start..=end];
            let headers = format!(
                "Accept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\n",
                slice.len()
            );
            send(sock, "206 Partial Content", &headers, slice).await;
        }
        _ => {
            let headers = format!("Accept-Ranges: bytes\r\nContent-Length: {total}\r\n");
            let body = if request.method == "HEAD" { &[] } else { data };
            send(sock, "200 OK", &headers, body).await;
        }
    }
}

/// Send the head and first half of `data` without range support, then keep
/// the connection open until the client gives up. `Connection: close` keeps
/// the client from sending another request on it (this also answers `HEAD`),
/// which would never be served and fail the download.
async fn send_half_and_hang(sock: &mut TcpStream, extra_headers: &str, data: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\n{extra_headers}Content-Length: {}\r\n\r\n",
        data.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(&data[..data.len() / 2]).await;
    let mut byte = [0u8; 1];
    let _ = sock.read(&mut byte).await;
}

/// Original failure: a segmented download was renamed to its final name
/// first and checked against its checksum second. With the default
/// `Overwrite` policy a corrupt transfer therefore replaced a good file of
/// the same name before the mismatch was noticed, and stayed there.
#[tokio::test]
async fn checksum_mismatch_never_replaces_the_existing_file() {
    let good = body(16 * 1024, 1);
    let corrupt = body(16 * 1024, 2);
    let serve_corrupt = Arc::new(AtomicUsize::new(1));
    let (good_served, flag) = (good.clone(), Arc::clone(&serve_corrupt));
    let addr = serve(move |request, mut sock| {
        let data = match flag.load(Ordering::SeqCst) {
            0 => good_served.clone(),
            _ => corrupt.clone(),
        };
        async move { send_file(&request, &mut sock, &data).await }
    })
    .await;

    let dir = TempDir::new().unwrap();
    let target = dir.path().join("data.bin");
    std::fs::write(&target, b"the previous version").unwrap();

    let engine = DownloadEngine::new(segmented_config(&dir)).await.unwrap();
    let id = engine
        .add_http(
            &format!("http://{addr}/data.bin"),
            DownloadOptions::default().checksum(sha256(&good)),
        )
        .await
        .unwrap();

    let state = finished(&engine, id).await;
    assert!(
        matches!(state, DownloadState::Error { .. }),
        "a corrupt transfer must fail, got {state:?}"
    );
    assert_eq!(
        std::fs::read(&target).unwrap(),
        b"the previous version",
        "the existing file must survive a corrupt transfer"
    );

    // Every byte of the partial file is suspect, so a retry starts over
    // rather than finding "everything complete" and failing the same way.
    serve_corrupt.store(0, Ordering::SeqCst);
    engine.resume(id).await.unwrap();
    assert_eq!(finished(&engine, id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(&target).unwrap(), good);
    engine.shutdown().await.unwrap();
}

/// Original failure: a `429 Too Many Requests` (or `408`) on one segment
/// failed the whole download at once, although the single-connection path
/// retried the same status. Servers that limit parallel connections answer
/// exactly like this.
#[tokio::test]
async fn segmented_download_retries_too_many_requests() {
    let data = body(32 * 1024, 3);
    let served = data.clone();
    let refusals = Arc::new(AtomicUsize::new(0));
    let refused = Arc::clone(&refusals);
    let addr = serve(move |request, mut sock| {
        let data = served.clone();
        let refuse = matches!(request.range, Some((start, _)) if start > 0)
            && refused.fetch_add(1, Ordering::SeqCst) < 2;
        async move {
            if refuse {
                send(
                    &mut sock,
                    "429 Too Many Requests",
                    "Retry-After: 0\r\n",
                    b"",
                )
                .await;
            } else {
                send_file(&request, &mut sock, &data).await;
            }
        }
    })
    .await;

    let dir = TempDir::new().unwrap();
    let mut config = segmented_config(&dir);
    config.http.max_retries = 3;
    let engine = DownloadEngine::new(config).await.unwrap();
    let id = engine
        .add_http(
            &format!("http://{addr}/limited.bin"),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(finished(&engine, id).await, DownloadState::Completed);
    assert!(refusals.load(Ordering::SeqCst) >= 2, "nothing was refused");
    assert_eq!(std::fs::read(dir.path().join("limited.bin")).unwrap(), data);
    engine.shutdown().await.unwrap();
}

/// Original failure: segments are spread over the mirrors, and a permanent
/// error from any one of them (a mirror that no longer has the file) failed
/// the download, even though the primary served every byte.
#[tokio::test]
async fn a_dead_mirror_does_not_fail_a_segmented_download() {
    let data = body(64 * 1024, 4);
    let served = data.clone();
    let primary = serve(move |request, mut sock| {
        let data = served.clone();
        async move { send_file(&request, &mut sock, &data).await }
    })
    .await;
    let mirror_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&mirror_hits);
    let mirror = serve(move |_, mut sock| {
        hits.fetch_add(1, Ordering::SeqCst);
        async move { send(&mut sock, "404 Not Found", "", b"").await }
    })
    .await;

    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(segmented_config(&dir)).await.unwrap();
    let id = engine
        .add_http(
            &format!("http://{primary}/file.bin"),
            DownloadOptions::default().mirror(format!("http://{mirror}/file.bin")),
        )
        .await
        .unwrap();
    assert_eq!(finished(&engine, id).await, DownloadState::Completed);
    assert!(
        mirror_hits.load(Ordering::SeqCst) > 0,
        "the dead mirror was never tried, so this proved nothing"
    );
    assert_eq!(std::fs::read(dir.path().join("file.bin")).unwrap(), data);
    engine.shutdown().await.unwrap();
}

/// Original failure: two unfinished downloads with the same output name
/// both wrote to `<name>.part`. Whichever finished first renamed a mixture
/// of the two onto the final name; the other then failed, or "completed"
/// with whatever was left.
#[tokio::test]
async fn downloads_with_the_same_name_do_not_share_a_partial_file() {
    let (first, second) = (body(40_000, 5), body(40_000, 6));
    let (a, b) = (first.clone(), second.clone());
    let release = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::clone(&release);
    let addr = serve(move |request, mut sock| {
        let data = if request.path.starts_with("/a/") {
            a.clone()
        } else {
            b.clone()
        };
        let gate = Arc::clone(&gate);
        async move {
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", data.len());
            let _ = sock.write_all(head.as_bytes()).await;
            if request.method == "HEAD" {
                return;
            }
            // Both transfers are half done before either may finish.
            let _ = sock.write_all(&data[..20_000]).await;
            gate.notified().await;
            let _ = sock.write_all(&data[20_000..]).await;
        }
    })
    .await;

    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    engine.set_file_conflict_policy(FileConflictPolicy::Rename);
    let mut ids = Vec::new();
    for (n, path) in ["a", "b"].into_iter().enumerate() {
        let id = engine
            .add_http(
                &format!("http://{addr}/{path}/same.bin"),
                DownloadOptions::default(),
            )
            .await
            .unwrap();
        ids.push(id);
        // Each download needs a partial file of its own.
        wait_for_partial_data(&dir, n + 1).await;
    }

    release.notify_waiters();
    let mut saved = Vec::new();
    for id in ids {
        assert_eq!(finished(&engine, id).await, DownloadState::Completed);
        let name = engine.status(id).unwrap().metadata.filename.unwrap();
        saved.push(std::fs::read(dir.path().join(name)).unwrap());
    }
    assert!(saved[0] == first, "the first download is corrupt");
    assert!(saved[1] == second, "the second download is corrupt");
    assert_eq!(part_files(dir.path()), Vec::<String>::new());
    engine.shutdown().await.unwrap();
}

/// Original failure: `repair()` on a download that had never completed
/// deleted whatever file had its final name, although the engine only ever
/// writes to that name when a download completes. `verify()` likewise
/// judged somebody else's file.
#[tokio::test]
async fn repairing_an_unfinished_download_leaves_other_files_alone() {
    let addr = serve(|_, mut sock| async move {
        send_half_and_hang(&mut sock, "", &body(20_000, 7)).await;
    })
    .await;

    let dir = TempDir::new().unwrap();
    let target = dir.path().join("report.bin");
    std::fs::write(&target, b"not written by this engine").unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    let id = engine
        .add_http(
            &format!("http://{addr}/report.bin"),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    wait_for_partial_data(&dir, 1).await;
    engine.pause(id).await.unwrap();

    let report = engine.verify(id).await.unwrap();
    assert!(!report.valid, "an unfinished download is not valid");
    engine.repair(id).await.unwrap();
    assert_eq!(
        std::fs::read(&target).ok().as_deref(),
        Some(&b"not written by this engine"[..]),
        "repair must not delete a file the download never wrote"
    );
    engine.shutdown().await.unwrap();
}

/// Original failure: a name that came from `Content-Disposition` was only
/// recorded when the download completed. Until then the engine believed the
/// file was called `download`, so cancelling with `delete_files` left the
/// partial file behind.
#[tokio::test]
async fn cancel_deletes_the_partial_file_of_a_server_named_download() {
    let addr = serve(|_, mut sock| async move {
        let name = "Content-Disposition: attachment; filename=\"server-name.bin\"\r\n";
        send_half_and_hang(&mut sock, name, &body(20_000, 8)).await;
    })
    .await;

    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    // No path in the URL, so no name to derive from it.
    let id = engine
        .add_http(&format!("http://{addr}/"), DownloadOptions::default())
        .await
        .unwrap();
    wait_for_partial_data(&dir, 1).await;
    assert_eq!(part_files(dir.path()), ["server-name.bin.part"]);
    assert_eq!(
        engine.status(id).unwrap().metadata.filename.as_deref(),
        Some("server-name.bin"),
        "the name should be visible while the download runs"
    );

    engine.cancel(id, true).await.unwrap();
    assert_eq!(part_files(dir.path()), Vec::<String>::new());
    engine.shutdown().await.unwrap();
}

/// Original failure: the worker announced `Connecting` and `Downloading`
/// without looking at the current state, so a `pause()` that landed just as
/// it left the queue was overwritten. The download then reported
/// `Downloading` for good with no worker behind it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_a_download_as_it_starts_sticks() {
    let addr = serve(|_, mut sock| async move {
        send_half_and_hang(&mut sock, "", &body(1_000, 9)).await;
    })
    .await;
    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        max_concurrent_downloads: 64,
        ..config(&dir)
    })
    .await
    .unwrap();

    for round in 0..1500u32 {
        let id = engine
            .add_http(
                &format!("http://{addr}/{round}.bin"),
                DownloadOptions::default(),
            )
            .await
            .unwrap();
        // The window is microseconds wide; sweep across it.
        let delay = Duration::from_micros((round % 60).into());
        let start = std::time::Instant::now();
        while start.elapsed() < delay {
            std::hint::spin_loop();
        }
        engine.pause(id).await.unwrap();
        let state = engine.status(id).unwrap().state;
        assert_eq!(state, DownloadState::Paused, "in round {round}");
        engine.cancel(id, true).await.unwrap();
    }
    engine.shutdown().await.unwrap();
}

/// Original failure: `resume()` only changed the state in memory. While the
/// download waited for a slot its stored record still said `Paused`, so
/// after a restart it stayed paused instead of being picked up again.
#[tokio::test]
async fn resuming_into_the_queue_is_persisted() {
    let addr = serve(|_, mut sock| async move {
        send_half_and_hang(&mut sock, "", &body(20_000, 10)).await;
    })
    .await;
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(MemoryStorage::new());
    let engine = DownloadEngine::with_storage(
        EngineConfig {
            max_concurrent_downloads: 1,
            ..config(&dir)
        },
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .await
    .unwrap();

    engine
        .add_http(&format!("http://{addr}/1.bin"), DownloadOptions::default())
        .await
        .unwrap();
    wait_for_partial_data(&dir, 1).await;
    let waiting = engine
        .add_http(&format!("http://{addr}/2.bin"), DownloadOptions::default())
        .await
        .unwrap();
    engine.pause(waiting).await.unwrap();
    engine.resume(waiting).await.unwrap();

    let record = storage.load_download(waiting).await.unwrap().unwrap();
    assert_eq!(record.state, DownloadState::Queued);
    engine.shutdown().await.unwrap();
}

/// Original failure: `proxy_url` accepted `socks5://` URLs and the docs
/// promised SOCKS support, but the crate was built without it, so creating
/// an engine with such a proxy failed.
#[tokio::test]
async fn downloads_go_through_a_socks5_proxy() {
    let data = body(30_000, 11);
    let served = data.clone();
    let origin = serve(move |request, mut sock| {
        let data = served.clone();
        async move { send_file(&request, &mut sock, &data).await }
    })
    .await;

    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy.local_addr().unwrap();
    let relayed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&relayed);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = proxy.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                // Greeting: version, method count, methods. No auth.
                let mut head = [0u8; 2];
                client.read_exact(&mut head).await.unwrap();
                assert_eq!(head[0], 5);
                let mut methods = vec![0u8; head[1] as usize];
                client.read_exact(&mut methods).await.unwrap();
                client.write_all(&[5, 0]).await.unwrap();
                // CONNECT to an IPv4 address; the reply needs no real one.
                let mut connect = [0u8; 10];
                client.read_exact(&mut connect).await.unwrap();
                assert_eq!(connect[..4], [5, 1, 0, 1]);
                let ip: [u8; 4] = connect[4..8].try_into().unwrap();
                let port = u16::from_be_bytes([connect[8], connect[9]]);
                let mut upstream = TcpStream::connect((std::net::Ipv4Addr::from(ip), port))
                    .await
                    .unwrap();
                client
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    let dir = TempDir::new().unwrap();
    let mut config = config(&dir);
    config.http.proxy_url = Some(format!("socks5://{proxy_addr}"));
    let engine = DownloadEngine::new(config)
        .await
        .expect("a SOCKS5 proxy is a valid configuration");
    let id = engine
        .add_http(
            &format!("http://{origin}/via-proxy.bin"),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(finished(&engine, id).await, DownloadState::Completed);
    assert!(relayed.load(Ordering::SeqCst) > 0, "the proxy was bypassed");
    assert_eq!(
        std::fs::read(dir.path().join("via-proxy.bin")).unwrap(),
        data
    );
    engine.shutdown().await.unwrap();
}

/// How the server in [`flaky_file_server`] behaves at the moment.
#[derive(Clone, Copy, PartialEq)]
#[repr(usize)]
enum Mood {
    /// Sends the first half of every requested range, then stalls.
    Stalling,
    /// Refuses the next probe (a `HEAD` and a ranged `GET`) with `503`, then
    /// turns healthy.
    Hiccup,
    /// Refuses `HEAD` and ranges for good; stalls plain downloads early on.
    NoRanges,
    Healthy,
}

struct FlakyServer {
    addr: SocketAddr,
    mood: Arc<AtomicUsize>,
    /// Requests answered with (part of) the file from byte 0 to the end.
    full_downloads: Arc<AtomicUsize>,
}

async fn flaky_file_server(data: Vec<u8>) -> FlakyServer {
    let mood = Arc::new(AtomicUsize::new(Mood::Stalling as usize));
    let full_downloads = Arc::new(AtomicUsize::new(0));
    let (current, full) = (Arc::clone(&mood), Arc::clone(&full_downloads));
    let addr = serve(move |request, mut sock| {
        let (data, current, full) = (data.clone(), Arc::clone(&current), Arc::clone(&full));
        async move {
            let total = data.len();
            let mood = current.load(Ordering::SeqCst);
            if request.method == "GET" && request.range.is_none() {
                full.fetch_add(1, Ordering::SeqCst);
            }
            if mood == Mood::Hiccup as usize {
                if request.method == "GET" {
                    current.store(Mood::Healthy as usize, Ordering::SeqCst);
                }
                send(&mut sock, "503 Service Unavailable", "", b"").await;
            } else if mood == Mood::NoRanges as usize {
                if request.method == "HEAD" || request.range.is_some() {
                    send(&mut sock, "403 Forbidden", "", b"").await;
                    return;
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n\r\n");
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&data[..total / 16]).await;
                let mut byte = [0u8; 1];
                let _ = sock.read(&mut byte).await;
            } else if mood == Mood::Stalling as usize && request.method == "GET" {
                let (start, end) = request.range.unwrap_or((0, None));
                let end = end.unwrap_or(total - 1);
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\n\r\n",
                    end - start + 1
                );
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock
                    .write_all(&data[start..start + (end - start).div_ceil(2)])
                    .await;
                let mut byte = [0u8; 1];
                let _ = sock.read(&mut byte).await;
            } else {
                send_file(&request, &mut sock, &data).await;
            }
        }
    })
    .await;
    FlakyServer {
        addr,
        mood,
        full_downloads,
    }
}

impl FlakyServer {
    fn set(&self, mood: Mood) {
        self.mood.store(mood as usize, Ordering::SeqCst);
    }
}

/// Start a segmented download from a stalling server and pause it once every
/// segment holds data.
async fn pause_halfway(server: &FlakyServer, dir: &TempDir) -> (Arc<DownloadEngine>, DownloadId) {
    let mut config = segmented_config(dir);
    config.http.max_retries = 1;
    let engine = DownloadEngine::new(config).await.unwrap();
    let id = engine
        .add_http(
            &format!("http://{}/half.bin", server.addr),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    wait_for_partial_data(dir, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    engine.pause(id).await.unwrap();
    (engine, id)
}

/// Original failure: the server is asked for its capabilities before every
/// attempt, and a failure to answer, even a passing `503`, was taken for "no
/// range support". Resuming at such a moment truncated the partial file and
/// fetched everything again over a single connection.
#[tokio::test]
async fn a_passing_server_error_on_resume_does_not_discard_progress() {
    let data = body(64 * 1024, 12);
    let server = flaky_file_server(data.clone()).await;
    let dir = TempDir::new().unwrap();
    let (engine, id) = pause_halfway(&server, &dir).await;

    server.set(Mood::Hiccup);
    engine.resume(id).await.unwrap();
    assert_eq!(finished(&engine, id).await, DownloadState::Completed);
    assert_eq!(std::fs::read(dir.path().join("half.bin")).unwrap(), data);
    assert_eq!(
        server.full_downloads.load(Ordering::SeqCst),
        0,
        "the finished half was downloaded again"
    );
    engine.shutdown().await.unwrap();
}

/// Original failure: saved segment progress was applied to any existing
/// partial file. If a single-connection attempt had started that file over
/// in the meantime, the ranges the segments claimed were no longer in it,
/// and the download "completed" with zeros in their place.
#[tokio::test]
async fn segment_progress_is_not_applied_to_a_restarted_partial_file() {
    let data = body(64 * 1024, 13);
    let server = flaky_file_server(data.clone()).await;
    let dir = TempDir::new().unwrap();
    let mut config = segmented_config(&dir);
    config.http.max_retries = 1;
    let storage = Arc::new(MemoryStorage::new());
    let engine = DownloadEngine::with_storage(config, Arc::clone(&storage) as Arc<dyn Storage>)
        .await
        .unwrap();
    let id = engine
        .add_http(
            &format!("http://{}/half.bin", server.addr),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    wait_for_partial_data(&dir, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    engine.pause(id).await.unwrap();
    let saved = storage.load_segments(id).await.unwrap();
    assert!(
        saved.iter().any(|segment| segment.downloaded > 0),
        "no segment progress was saved, so this would prove nothing"
    );

    // The file is started over, and that attempt does not finish either.
    server.set(Mood::NoRanges);
    engine.resume(id).await.unwrap();
    let part = dir.path().join("half.bin.part");
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::metadata(&part).unwrap().len() != data.len() as u64 / 16 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the partial file was not started over");
    engine.pause(id).await.unwrap();

    server.set(Mood::Healthy);
    engine.resume(id).await.unwrap();
    assert_eq!(finished(&engine, id).await, DownloadState::Completed);
    assert!(
        std::fs::read(dir.path().join("half.bin")).unwrap() == data,
        "the completed file is corrupt"
    );
    engine.shutdown().await.unwrap();
}

/// Original failure: whether a redirect stayed inside the recursive scope
/// was checked after following it. By then the request had been delivered to
/// the other host, including custom headers such as an API key, which
/// `same_host_only` promises never happens.
#[cfg(feature = "recursive-http")]
#[tokio::test]
async fn out_of_scope_redirects_are_not_followed_with_the_callers_headers() {
    use gosh_dl::RecursiveOptions;

    let foreign_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&foreign_hits);
    let foreign = serve(move |_, mut sock| {
        hits.fetch_add(1, Ordering::SeqCst);
        async move { send(&mut sock, "200 OK", "Content-Length: 4\r\n", b"data").await }
    })
    .await;
    let origin = serve(move |request, mut sock| async move {
        let html = "Content-Type: text/html\r\n";
        match request.path.as_str() {
            "/files/" => send(&mut sock, "200 OK", html, b"<a href=\"a.bin\">a</a>").await,
            "/pages/" => send(&mut sock, "200 OK", html, b"<a href=\"sub/\">s</a>").await,
            _ => {
                let location = format!("Location: http://{foreign}{}\r\n", request.path);
                send(&mut sock, "302 Found", &location, b"").await
            }
        }
    })
    .await;

    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    let options = DownloadOptions::default().header("X-Api-Key", "secret");

    // During discovery...
    let err = engine
        .discover_http_recursive(
            &format!("http://{origin}/pages/"),
            &options,
            &RecursiveOptions::default(),
        )
        .await
        .expect_err("a page redirecting off the host must fail the discovery");
    assert!(
        err.to_string().contains("redirect escaped recursive scope"),
        "unexpected error: {err}"
    );
    assert_eq!(foreign_hits.load(Ordering::SeqCst), 0, "during discovery");

    // ...and when downloading what was discovered.
    let job = engine
        .add_http_recursive(
            &format!("http://{origin}/files/"),
            options,
            RecursiveOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(job.child_ids.len(), 1);
    let state = finished(&engine, job.child_ids[0]).await;
    assert!(
        matches!(&state, DownloadState::Error { message, retryable: false, .. }
            if message.contains("redirect escaped recursive scope")),
        "unexpected state: {state:?}"
    );
    assert_eq!(foreign_hits.load(Ordering::SeqCst), 0, "during download");
    engine.shutdown().await.unwrap();
}

/// Original failure: with `same_host_only: false`, every host the root linked
/// or redirected to received the headers, cookies, and referer meant for the
/// root. They belong to its origin alone unless the caller says otherwise.
#[cfg(feature = "recursive-http")]
#[tokio::test]
async fn other_hosts_do_not_get_the_callers_headers() {
    use gosh_dl::RecursiveOptions;
    use std::sync::Mutex;

    const SECRETS: [&str; 4] = ["x-api-key", "authorization", "cookie", "referer"];
    let html = "Content-Type: text/html\r\n";
    let data = body(200_000, 21);

    // Which secrets each server saw, as "path header".
    let seen_by_foreign = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_by_origin = Arc::new(Mutex::new(Vec::<String>::new()));
    let record = |log: &Arc<Mutex<Vec<String>>>, request: &Request| {
        for name in SECRETS {
            if request.head.contains(&format!("\r\n{name}:")) {
                log.lock().unwrap().push(format!("{} {name}", request.path));
            }
        }
    };

    let (log, content) = (Arc::clone(&seen_by_foreign), data.clone());
    let foreign = serve(move |request, mut sock| {
        record(&log, &request);
        let content = content.clone();
        async move {
            match request.path.as_str() {
                "/pub/" => send(&mut sock, "200 OK", html, b"<a href=\"f.bin\">f</a>").await,
                "/pub/sub/" => send(&mut sock, "200 OK", html, b"<a href=\"s.bin\">s</a>").await,
                _ => send_file(&request, &mut sock, &content).await,
            }
        }
    })
    .await;
    let (log, content) = (Arc::clone(&seen_by_origin), data.clone());
    let origin = serve(move |request, mut sock| {
        record(&log, &request);
        let content = content.clone();
        async move {
            let index = format!(
                "<a href=\"own.bin\">o</a><a href=\"moved.bin\">m</a>\
                 <a href=\"http://{foreign}/pub/linked.bin\">l</a><a href=\"sub/\">s</a>"
            );
            match request.path.as_str() {
                "/pub/" => send(&mut sock, "200 OK", html, index.as_bytes()).await,
                "/pub/own.bin" => send_file(&request, &mut sock, &content).await,
                _ => {
                    let slash = if request.path == "/pub" { "/" } else { "" };
                    let location = format!("Location: http://{foreign}{}{slash}\r\n", request.path);
                    send(&mut sock, "302 Found", &location, b"").await
                }
            }
        }
    })
    .await;

    let options = || {
        DownloadOptions::default()
            .header("X-Api-Key", "secret")
            .header("Authorization", "Bearer secret")
            .cookies(vec!["session=secret".to_string()])
            .referer("https://intranet.example/secret")
    };
    let download = |root: String, recursive: RecursiveOptions| {
        let data = data.clone();
        async move {
            let dir = TempDir::new().unwrap();
            let engine = DownloadEngine::new(segmented_config(&dir)).await.unwrap();
            let job = engine
                .add_http_recursive(&root, options(), recursive)
                .await
                .unwrap();
            for id in &job.child_ids {
                let state = finished(&engine, *id).await;
                assert_eq!(state, DownloadState::Completed);
            }
            let mut names = Vec::new();
            for id in &job.child_ids {
                let status = engine.status(*id).unwrap();
                let path = status.metadata.save_dir.join(&status.metadata.name);
                assert!(std::fs::read(path).unwrap() == data, "wrong content");
                names.push(status.metadata.name);
            }
            names.sort();
            engine.shutdown().await.unwrap();
            names
        }
    };
    let any_host = RecursiveOptions {
        same_host_only: false,
        ..Default::default()
    };

    // Links and redirects to another host, for pages and files alike.
    let names = download(format!("http://{origin}/pub/"), any_host.clone()).await;
    assert_eq!(names, ["linked.bin", "moved.bin", "own.bin", "s.bin"]);
    assert_eq!(*seen_by_foreign.lock().unwrap(), Vec::<String>::new());
    for path in ["/pub/", "/pub/sub/", "/pub/own.bin", "/pub/moved.bin"] {
        for name in SECRETS {
            let entry = format!("{path} {name}");
            assert!(
                seen_by_origin.lock().unwrap().contains(&entry),
                "the root's own host must still get them: {entry}"
            );
        }
    }

    // A root that moves to another host does not take them along.
    let names = download(format!("http://{origin}/pub"), any_host.clone()).await;
    assert_eq!(names, ["f.bin"]);
    assert_eq!(*seen_by_foreign.lock().unwrap(), Vec::<String>::new());

    // Unless the caller trusts every host the root leads to.
    let trusting = RecursiveOptions {
        share_headers_across_hosts: true,
        ..any_host
    };
    download(format!("http://{origin}/pub/"), trusting).await;
    let seen = seen_by_foreign.lock().unwrap();
    assert!(seen.contains(&"/pub/linked.bin x-api-key".to_string()));
    assert!(seen.contains(&"/pub/moved.bin x-api-key".to_string()));
}
