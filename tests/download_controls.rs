#![cfg(feature = "http")]
//! Tests for the per-download controls added in 0.8.0: live speed limits,
//! queue positions, server-chosen file names, and `Retry-After`.

use gosh_dl::storage::{MemoryStorage, Storage};
use gosh_dl::{
    DownloadEngine, DownloadId, DownloadOptions, DownloadPriority, DownloadState, EngineConfig,
    EngineError, HttpConfig,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(dir: &TempDir) -> EngineConfig {
    EngineConfig {
        download_dir: dir.path().into(),
        http: HttpConfig {
            max_retries: 2,
            retry_delay_ms: 10,
            max_retry_delay_ms: 5_000,
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn finished(engine: &DownloadEngine, id: DownloadId, timeout: Duration) -> DownloadState {
    tokio::time::timeout(timeout, async {
        loop {
            let state = engine.status(id).unwrap().state;
            if state.is_finished() {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("still {:?}", engine.status(id).unwrap()))
}

async fn serve(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(response)
        .mount(&server)
        .await;
    server
}

/// Raising the limit must reach the transfer that is already running, not
/// just the next one, and be remembered.
#[tokio::test]
async fn speed_limit_changes_apply_to_a_running_download() {
    let size = 2 * 1024 * 1024;
    let server = serve(ResponseTemplate::new(200).set_body_bytes(vec![7u8; size])).await;
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(MemoryStorage::new());
    let engine =
        DownloadEngine::with_storage(config(&dir), Arc::clone(&storage) as Arc<dyn Storage>)
            .await
            .unwrap();

    // At 64 KiB/s this takes about half a minute.
    let id = engine
        .add_http(
            &format!("{}/big.bin", server.uri()),
            DownloadOptions::default().max_download_speed(64 * 1024),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        engine.status(id).unwrap().state,
        DownloadState::Downloading,
        "the initial limit had no effect"
    );

    engine.set_speed_limits(id, None, Some(1000)).await.unwrap();
    assert_eq!(
        finished(&engine, id, Duration::from_secs(8)).await,
        DownloadState::Completed
    );

    let stored = storage.load_runtime_metadata(id).await.unwrap().unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert!(stored["options"]["max_download_speed"].is_null());
    assert_eq!(stored["options"]["max_upload_speed"], 1000);
    engine.shutdown().await.unwrap();
}

/// A limit set before the download starts, and one set while it is paused,
/// hold for the worker that starts later.
#[tokio::test]
async fn speed_limits_survive_pause_and_resume() {
    let size = 1024 * 1024;
    let server = serve(ResponseTemplate::new(200).set_body_bytes(vec![7u8; size])).await;
    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    let options = DownloadOptions {
        start_paused: true,
        ..Default::default()
    };
    let id = engine
        .add_http(&format!("{}/later.bin", server.uri()), options)
        .await
        .unwrap();
    engine
        .set_speed_limits(id, Some(32 * 1024), None)
        .await
        .unwrap();
    engine.resume(id).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(engine.status(id).unwrap().state, DownloadState::Downloading);

    engine.pause(id).await.unwrap();
    engine.set_speed_limits(id, Some(0), None).await.unwrap();
    engine.resume(id).await.unwrap();
    assert_eq!(
        finished(&engine, id, Duration::from_secs(8)).await,
        DownloadState::Completed,
        "zero means unlimited"
    );
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn speed_limits_of_an_unknown_download_are_an_error() {
    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    let result = engine
        .set_speed_limits(DownloadId::new(), Some(1), None)
        .await;
    assert!(matches!(result, Err(EngineError::NotFound(_))));
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn queue_positions_follow_priority_then_arrival() {
    let server = serve(ResponseTemplate::new(200).set_delay(Duration::from_secs(60))).await;
    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        max_concurrent_downloads: 1,
        ..config(&dir)
    })
    .await
    .unwrap();

    let mut ids = Vec::new();
    for n in 0..4 {
        ids.push(
            engine
                .add_http(
                    &format!("{}/{n}.bin", server.uri()),
                    DownloadOptions::default(),
                )
                .await
                .unwrap(),
        );
        // Let each one reach the queue before the next.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let positions =
        || -> Vec<Option<usize>> { ids.iter().map(|id| engine.queue_position(*id)).collect() };
    assert_eq!(positions(), [None, Some(1), Some(2), Some(3)]);

    engine
        .set_priority(ids[3], DownloadPriority::Critical)
        .unwrap();
    assert_eq!(positions(), [None, Some(2), Some(3), Some(1)]);
    engine.pause(ids[1]).await.unwrap();
    assert_eq!(positions(), [None, None, Some(2), Some(1)]);
    engine.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_server_can_be_preferred_for_the_file_name() {
    let server = MockServer::start().await;
    Mock::given(path("/download.php"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "Content-Disposition",
                    "attachment; filename=\"plan.pdf\"; filename*=UTF-8''pl%C3%A4n.pdf",
                )
                .set_body_bytes(b"pdf".to_vec()),
        )
        .mount(&server)
        .await;
    Mock::given(path("/plain.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"txt".to_vec()))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    let prefer = DownloadOptions::default().prefer_server_filename(true);
    for (url, options, expected) in [
        // Unchanged default: the URL's name wins.
        (
            "download.php?id=1",
            DownloadOptions::default(),
            "download.php",
        ),
        ("download.php?id=2", prefer.clone(), "plän.pdf"),
        // The server has no suggestion: back to the URL.
        ("plain.txt", prefer.clone(), "plain.txt"),
        // An explicit name beats both.
        (
            "download.php?id=3",
            prefer.clone().filename("mine.pdf"),
            "mine.pdf",
        ),
    ] {
        let id = engine
            .add_http(&format!("{}/{url}", server.uri()), options)
            .await
            .unwrap();
        assert_eq!(
            finished(&engine, id, Duration::from_secs(8)).await,
            DownloadState::Completed
        );
        let metadata = engine.status(id).unwrap().metadata;
        assert_eq!(metadata.filename.as_deref(), Some(expected), "for {url}");
        assert!(dir.path().join(expected).is_file(), "no file for {url}");
    }
    engine.shutdown().await.unwrap();
}

/// The configured back-off here is 10 ms; the server asks for a second.
#[tokio::test]
async fn retries_wait_as_long_as_the_server_asks() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"done".to_vec()))
        .mount(&server)
        .await;

    let dir = TempDir::new().unwrap();
    let engine = DownloadEngine::new(config(&dir)).await.unwrap();
    let started = Instant::now();
    let id = engine
        .add_http(
            &format!("{}/busy.bin", server.uri()),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        finished(&engine, id, Duration::from_secs(8)).await,
        DownloadState::Completed
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(1),
        "retried after {elapsed:?}"
    );
    engine.shutdown().await.unwrap();
}
