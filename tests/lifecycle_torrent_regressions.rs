#![cfg(feature = "torrent")]
//! Torrent regression tests for defects found while preparing 0.8.0: the
//! life of a torrent around queueing, seeding, magnets, and shutdown.
//!
//! Each test documents the original failure in its doc comment so the
//! behaviour it guards is clear without reading the fix.

mod test_helpers;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gosh_dl::config::EncryptionPolicy;
use gosh_dl::storage::{MemoryStorage, Storage};
use gosh_dl::torrent::{BencodeValue, Metainfo, PeerMessage};
use gosh_dl::{
    DownloadEngine, DownloadId, DownloadOptions, DownloadState, DownloadStatus, EngineConfig,
    EngineError,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use test_helpers::TestTorrentBuilder;

const PIECE: usize = 16 * 1024;

fn engine_config(dir: &TempDir) -> EngineConfig {
    let mut config = EngineConfig {
        download_dir: dir.path().to_path_buf(),
        enable_dht: false,
        enable_pex: false,
        enable_lpd: false,
        ..Default::default()
    };
    // The scripted peers below speak plaintext only.
    config.torrent.encryption.policy = EncryptionPolicy::Disabled;
    config.torrent.connect_interval_secs = 1;
    config
}

fn content(pieces: usize, seed: usize) -> Vec<u8> {
    (0..PIECE * pieces)
        .map(|i| ((i / 7 + seed) % 251) as u8)
        .collect()
}

fn build_torrent(name: &str, data: &[u8]) -> Vec<u8> {
    TestTorrentBuilder::new(name)
        .piece_length(PIECE as u64)
        .add_file(name, data.to_vec())
        .build()
        .0
}

/// `torrent` with its top-level `key` set to `value`.
fn with_key(torrent: &[u8], key: &str, value: BencodeValue) -> Vec<u8> {
    let mut parsed = BencodeValue::parse_exact(torrent).unwrap();
    if let BencodeValue::Dict(ref mut dict) = parsed {
        dict.insert(key.as_bytes().to_vec(), value);
    }
    parsed.encode()
}

fn bytes(value: &str) -> BencodeValue {
    BencodeValue::Bytes(value.as_bytes().to_vec())
}

async fn wait_for(
    engine: &DownloadEngine,
    id: DownloadId,
    timeout: Duration,
    mut done: impl FnMut(&DownloadStatus) -> bool,
) -> DownloadStatus {
    let result = tokio::time::timeout(timeout, async {
        loop {
            let status = engine.status(id).expect("download should exist");
            if done(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    match result {
        Ok(status) => status,
        Err(_) => panic!(
            "download did not reach the expected state in time, it is {:?}",
            engine.status(id).map(|s| (s.state, s.progress))
        ),
    }
}

fn is_seeding(status: &DownloadStatus) -> bool {
    status.state == DownloadState::Seeding
}

/// A tracker that accepts connections and never answers. Returns its
/// announce URL and the number of connections it has seen.
async fn black_hole_tracker() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&hits);
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            open.push(sock);
        }
    });
    (url, hits)
}

fn tracker_reply(peer: SocketAddr) -> Vec<u8> {
    let std::net::IpAddr::V4(ip) = peer.ip() else {
        panic!("test peers bind IPv4");
    };
    let mut body = b"d8:intervali1800e5:peers6:".to_vec();
    body.extend_from_slice(&ip.octets());
    body.extend_from_slice(&peer.port().to_be_bytes());
    body.push(b'e');
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(&body);
    reply
}

/// An HTTP tracker that hands out exactly one peer. Returns its address and
/// the request lines it receives.
async fn tracker(peer: SocketAddr) -> (SocketAddr, Arc<parking_lot::Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let log = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match sock.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let line = String::from_utf8_lossy(&head);
                log.lock()
                    .push(line.lines().next().unwrap_or_default().to_string());
                let _ = sock.write_all(&tracker_reply(peer)).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (addr, requests)
}

/// A scripted peer that has the whole torrent. It hands out the info dict
/// (BEP 9) and, unless `metadata_only`, the data.
struct Seeder {
    info_hash: [u8; 20],
    info: Vec<u8>,
    data: Vec<u8>,
    metadata_only: bool,
}

impl Seeder {
    fn new(torrent: &[u8], data: &[u8]) -> Self {
        let parsed = BencodeValue::parse_exact(torrent).unwrap();
        let BencodeValue::Dict(dict) = &parsed else {
            panic!("a torrent is a dict");
        };
        Self {
            info_hash: Metainfo::parse(torrent).unwrap().info_hash,
            info: dict[b"info".as_slice()].encode(),
            data: data.to_vec(),
            metadata_only: false,
        }
    }

    async fn start(self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seeder = Arc::new(self);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let seeder = Arc::clone(&seeder);
                tokio::spawn(async move {
                    let _ = seeder.handle(sock).await;
                });
            }
        });
        addr
    }

    async fn handle(&self, mut sock: TcpStream) -> std::io::Result<()> {
        let mut handshake = [0u8; 68];
        sock.read_exact(&mut handshake).await?;
        if handshake[28..48] != self.info_hash {
            return Ok(());
        }
        let mut reply = vec![19u8];
        reply.extend_from_slice(b"BitTorrent protocol");
        reply.extend_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]); // BEP 10
        reply.extend_from_slice(&self.info_hash);
        reply.extend_from_slice(b"-SE0001-scriptedpeer");
        sock.write_all(&reply).await?;

        let hello = format!(
            "d1:md11:ut_metadatai3ee13:metadata_sizei{}ee",
            self.info.len()
        );
        self.extended(&mut sock, 0, hello.as_bytes()).await?;
        if !self.metadata_only {
            let pieces = self.data.len().div_ceil(PIECE);
            let mut bitfield = vec![0u8; pieces.div_ceil(8)];
            for i in 0..pieces {
                bitfield[i / 8] |= 0x80 >> (i % 8);
            }
            sock.write_all(&PeerMessage::Bitfield { bitfield }.encode())
                .await?;
            sock.write_all(&PeerMessage::Unchoke.encode()).await?;
        }

        // The id under which the client wants to receive ut_metadata.
        let mut their_id = 0u8;
        loop {
            let mut len = [0u8; 4];
            sock.read_exact(&mut len).await?;
            let mut message = vec![0u8; u32::from_be_bytes(len) as usize];
            sock.read_exact(&mut message).await?;
            match message.first().copied() {
                Some(20) if message[1] == 0 => {
                    let hello = BencodeValue::parse_exact(&message[2..]).unwrap();
                    if let BencodeValue::Dict(hello) = hello {
                        if let Some(BencodeValue::Dict(m)) = hello.get(b"m".as_slice()) {
                            if let Some(BencodeValue::Integer(id)) =
                                m.get(b"ut_metadata".as_slice())
                            {
                                their_id = *id as u8;
                            }
                        }
                    }
                }
                Some(20) if message[1] == 3 => {
                    // The info dicts used here fit in one metadata piece.
                    let mut data = format!(
                        "d8:msg_typei1e5:piecei0e10:total_sizei{}ee",
                        self.info.len()
                    )
                    .into_bytes();
                    data.extend_from_slice(&self.info);
                    self.extended(&mut sock, their_id, &data).await?;
                }
                Some(6) if !self.metadata_only => {
                    let word = |i: usize| {
                        u32::from_be_bytes(message[i..i + 4].try_into().unwrap()) as usize
                    };
                    let (index, begin, length) = (word(1), word(5), word(9));
                    let start = index * PIECE + begin;
                    let piece = PeerMessage::Piece {
                        index: index as u32,
                        begin: begin as u32,
                        block: self.data[start..start + length].to_vec(),
                    };
                    sock.write_all(&piece.encode()).await?;
                }
                _ => {}
            }
        }
    }

    async fn extended(&self, sock: &mut TcpStream, id: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut message = ((payload.len() + 2) as u32).to_be_bytes().to_vec();
        message.extend_from_slice(&[20, id]);
        message.extend_from_slice(payload);
        sock.write_all(&message).await
    }
}

/// Original failure: a seeding torrent kept the concurrency slot it had
/// downloaded with. Seeding goes on until the seed ratio is reached, which
/// for an unpopular torrent is never, so `max_concurrent_downloads` such
/// torrents stopped everything else from ever starting.
#[tokio::test]
async fn seeding_torrents_do_not_block_the_queue() {
    let dir = TempDir::new().unwrap();
    let data = content(2, 1);
    std::fs::write(dir.path().join("done.bin"), &data).unwrap();
    let engine = DownloadEngine::new(EngineConfig {
        max_concurrent_downloads: 1,
        ..engine_config(&dir)
    })
    .await
    .unwrap();

    let seeding = engine
        .add_torrent(
            &build_torrent("done.bin", &data),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    wait_for(&engine, seeding, Duration::from_secs(10), is_seeding).await;

    let next = engine
        .add_torrent(
            &build_torrent("next.bin", &content(2, 2)),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    wait_for(&engine, next, Duration::from_secs(5), |s| {
        s.state == DownloadState::Downloading
    })
    .await;
    assert!(is_seeding(&engine.status(seeding).unwrap()));
    engine.shutdown().await.unwrap();
}

/// Original failure: shutting the engine down ended the seeding loop
/// without an error, which was taken for "seed ratio reached". The torrent
/// was stored as `Completed`, and since completed downloads cannot be
/// resumed it never seeded again.
#[tokio::test]
async fn shutdown_does_not_turn_seeding_into_completed() {
    let dir = TempDir::new().unwrap();
    let data = content(2, 3);
    std::fs::write(dir.path().join("seed.bin"), &data).unwrap();
    let storage = Arc::new(MemoryStorage::new());
    let engine = DownloadEngine::with_storage(
        engine_config(&dir),
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .await
    .unwrap();
    let id = engine
        .add_torrent(
            &build_torrent("seed.bin", &data),
            DownloadOptions::default(),
        )
        .await
        .unwrap();
    wait_for(&engine, id, Duration::from_secs(10), is_seeding).await;
    engine.shutdown().await.unwrap();
    // The worker used to write its verdict shortly after.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let record = storage.load_download(id).await.unwrap().unwrap();
    assert_ne!(record.state, DownloadState::Completed);

    // And the next session can go on seeding.
    let engine = DownloadEngine::with_storage(
        engine_config(&dir),
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .await
    .unwrap();
    engine.resume(id).await.unwrap();
    wait_for(&engine, id, Duration::from_secs(10), is_seeding).await;
    engine.shutdown().await.unwrap();
}

/// Original failure: adding a torrent that was already in the list started
/// a second worker writing the same files, each checking and rewriting the
/// other's pieces, with both reporting the full traffic.
#[tokio::test]
async fn adding_a_torrent_twice_is_refused() {
    let dir = TempDir::new().unwrap();
    let torrent = build_torrent("twice.bin", &content(2, 4));
    let engine = DownloadEngine::new(engine_config(&dir)).await.unwrap();
    let id = engine
        .add_torrent(&torrent, DownloadOptions::default())
        .await
        .unwrap();

    let again = engine
        .add_torrent(&torrent, DownloadOptions::default())
        .await;
    assert!(
        matches!(&again, Err(EngineError::AlreadyExists(existing)) if *existing == id.to_string()),
        "expected AlreadyExists naming the first download, got {again:?}"
    );
    let hash: String = Metainfo::parse(&torrent)
        .unwrap()
        .info_hash
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let magnet = engine
        .add_magnet(
            &format!("magnet:?xt=urn:btih:{hash}"),
            DownloadOptions::default(),
        )
        .await;
    assert!(matches!(magnet, Err(EngineError::AlreadyExists(_))));
    assert_eq!(engine.list().len(), 1);

    // Elsewhere on disk it is a separate download, and once the first one
    // is gone the torrent can be added again.
    let other_dir = TempDir::new().unwrap();
    engine
        .add_torrent(
            &torrent,
            DownloadOptions::default().save_dir(other_dir.path()),
        )
        .await
        .unwrap();
    engine.cancel(id, false).await.unwrap();
    engine
        .add_torrent(&torrent, DownloadOptions::default())
        .await
        .unwrap();
    engine.shutdown().await.unwrap();
}

/// Stores written by 0.7.0 can hold the same torrent twice (see above). Both
/// entries stay usable, just not at the same time.
#[tokio::test]
async fn stored_duplicates_can_be_resumed_one_at_a_time() {
    let dir = TempDir::new().unwrap();
    let torrent = build_torrent("stored.bin", &content(2, 5));
    let storage = Arc::new(MemoryStorage::new());
    let open = || {
        DownloadEngine::with_storage(
            engine_config(&dir),
            Arc::clone(&storage) as Arc<dyn Storage>,
        )
    };

    let engine = open().await.unwrap();
    let options = DownloadOptions {
        start_paused: true,
        ..Default::default()
    };
    let first = engine.add_torrent(&torrent, options).await.unwrap();
    engine.shutdown().await.unwrap();
    let mut record = storage.load_download(first).await.unwrap().unwrap();
    let second = DownloadId::new();
    record.id = second;
    storage.save_download(&record).await.unwrap();
    storage.save_torrent_data(second, &torrent).await.unwrap();

    let engine = open().await.unwrap();
    assert_eq!(engine.list().len(), 2);
    engine.resume(first).await.unwrap();
    let result = engine.resume(second).await;
    assert!(
        matches!(&result, Err(EngineError::AlreadyExists(twin)) if *twin == first.to_string()),
        "both entries would write the same files, got {result:?}"
    );
    assert_eq!(
        engine.status(second).unwrap().state,
        DownloadState::Paused,
        "the refused entry must be left as it was"
    );

    engine.pause(first).await.unwrap();
    engine.resume(second).await.unwrap();
    engine.shutdown().await.unwrap();
}

/// Original failure: shutdown stopped torrents one after the other and
/// waited out the full timeout for every one still queued (its worker never
/// noticed the stop flag) and for every one whose tracker did not answer.
/// Four torrents took about twenty seconds.
#[tokio::test]
async fn shutdown_time_does_not_add_up_over_torrents() {
    let dir = TempDir::new().unwrap();
    let (url, _) = black_hole_tracker().await;
    let engine = DownloadEngine::new(EngineConfig {
        max_concurrent_downloads: 1,
        ..engine_config(&dir)
    })
    .await
    .unwrap();
    for n in 0..4 {
        let torrent = build_torrent(&format!("queued-{n}.bin"), &content(1, 10 + n));
        engine
            .add_torrent(
                &with_key(&torrent, "announce", bytes(&url)),
                DownloadOptions::default(),
            )
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let started = Instant::now();
    engine.shutdown().await.unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(8),
        "shutdown took {elapsed:?} for four torrents"
    );
}

/// Original failure: a torrent only started connecting to peers after every
/// tracker had answered its first announce or timed out, so one dead
/// tracker in the list held the download up for tens of seconds.
#[tokio::test]
async fn a_dead_tracker_does_not_delay_the_download() {
    let dir = TempDir::new().unwrap();
    let data = content(3, 20);
    let torrent = build_torrent("quick.bin", &data);
    let peer = Seeder::new(&torrent, &data).start().await;
    let (dead, dead_hits) = black_hole_tracker().await;
    let (alive, _) = tracker(peer).await;
    let tier = |url: &str| BencodeValue::List(vec![bytes(url)]);
    let torrent = with_key(
        &torrent,
        "announce-list",
        BencodeValue::List(vec![tier(&format!("http://{alive}/announce")), tier(&dead)]),
    );

    let engine = DownloadEngine::new(engine_config(&dir)).await.unwrap();
    let id = engine
        .add_torrent(&torrent, DownloadOptions::default())
        .await
        .unwrap();
    wait_for(&engine, id, Duration::from_secs(8), is_seeding).await;
    assert!(
        dead_hits.load(Ordering::SeqCst) > 0,
        "the dead tracker was never contacted, so this proved nothing"
    );
    assert_eq!(std::fs::read(dir.path().join("quick.bin")).unwrap(), data);
    engine.shutdown().await.unwrap();
}

fn magnet_uri(torrent: &[u8], params: &[(&str, &str)]) -> String {
    let hash: String = Metainfo::parse(torrent)
        .unwrap()
        .info_hash
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut uri = format!("magnet:?xt=urn:btih:{hash}");
    for (key, value) in params {
        uri.push_str(&format!("&{key}={}", urlencoding::encode(value)));
    }
    uri
}

/// Original failure: once a magnet's metadata had arrived, the torrent was
/// rebuilt from the bare info dict and the magnet's trackers were dropped.
/// It stopped announcing, and after a restart (which starts from the stored
/// torrent data) it had no way to find a single peer.
#[tokio::test]
async fn a_magnet_keeps_its_trackers_across_a_restart() {
    let dir = TempDir::new().unwrap();
    let data = content(3, 30);
    let torrent = build_torrent("magnet.bin", &data);
    let mut seeder = Seeder::new(&torrent, &data);
    seeder.metadata_only = true;
    let peer = seeder.start().await;
    let (first_tracker, _) = tracker(peer).await;
    let announce = format!("http://{first_tracker}/announce");
    let uri = magnet_uri(&torrent, &[("tr", &announce)]);

    let storage = Arc::new(MemoryStorage::new());
    let engine = DownloadEngine::with_storage(
        engine_config(&dir),
        Arc::clone(&storage) as Arc<dyn Storage>,
    )
    .await
    .unwrap();
    let id = engine
        .add_magnet(&uri, DownloadOptions::default())
        .await
        .unwrap();
    wait_for(&engine, id, Duration::from_secs(10), |s| {
        s.torrent_info.is_some()
    })
    .await;
    // The torrent data is saved right after the status is updated.
    tokio::time::sleep(Duration::from_millis(700)).await;
    engine.shutdown().await.unwrap();

    let stored = storage.load_torrent_data(id).await.unwrap().unwrap();
    let metainfo = Metainfo::parse(&stored).unwrap();
    assert_eq!(
        metainfo.info_hash,
        Metainfo::parse(&torrent).unwrap().info_hash,
        "the info dict must be stored unchanged"
    );
    assert_eq!(metainfo.announce_list, vec![vec![announce]]);
}

/// Original failure: a magnet's `ws=` web seeds were looked for before the
/// metadata was there, found missing, and never used.
#[cfg(feature = "http")]
#[tokio::test]
async fn a_magnet_downloads_from_its_web_seed() {
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    let dir = TempDir::new().unwrap();
    let data = content(3, 40);
    let torrent = build_torrent("web.bin", &data);
    // The only peer knows the metadata but has no data to give.
    let mut seeder = Seeder::new(&torrent, &data);
    seeder.metadata_only = true;
    let peer = seeder.start().await;
    let (tracker_addr, _) = tracker(peer).await;

    let web = MockServer::start().await;
    let served = data.clone();
    Mock::given(method("GET"))
        .respond_with(move |request: &Request| {
            let range = request.headers.get("range").unwrap().to_str().unwrap();
            let (start, end) = range
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .unwrap();
            let (start, end): (usize, usize) = (start.parse().unwrap(), end.parse().unwrap());
            ResponseTemplate::new(206)
                .insert_header(
                    "Content-Range",
                    format!("bytes {start}-{end}/{}", served.len()),
                )
                .set_body_bytes(served[start..=end].to_vec())
        })
        .mount(&web)
        .await;

    let uri = magnet_uri(
        &torrent,
        &[
            ("tr", &format!("http://{tracker_addr}/announce")),
            ("ws", &format!("{}/web.bin", web.uri())),
        ],
    );
    let engine = DownloadEngine::new(engine_config(&dir)).await.unwrap();
    let id = engine
        .add_magnet(&uri, DownloadOptions::default())
        .await
        .unwrap();
    wait_for(&engine, id, Duration::from_secs(15), is_seeding).await;
    assert_eq!(std::fs::read(dir.path().join("web.bin")).unwrap(), data);
    engine.shutdown().await.unwrap();
}

/// Original failure: HTTP trackers were contacted directly even with
/// `proxy_url` set, although the README said the proxy applied to them:
/// the announce, with the user's address, went around the proxy.
#[tokio::test]
async fn tracker_announces_use_the_configured_proxy() {
    let dir = TempDir::new().unwrap();
    let data = content(2, 50);
    let torrent = build_torrent("proxied.bin", &data);
    let peer = Seeder::new(&torrent, &data).start().await;
    // A plain HTTP proxy receives the absolute URL and answers for it. The
    // tracker's own name does not resolve.
    let (proxy, requests) = tracker(peer).await;
    let torrent = with_key(
        &torrent,
        "announce",
        bytes("http://tracker.invalid/announce"),
    );

    let mut config = engine_config(&dir);
    config.http.proxy_url = Some(format!("http://{proxy}"));
    let engine = DownloadEngine::new(config).await.unwrap();
    let id = engine
        .add_torrent(&torrent, DownloadOptions::default())
        .await
        .unwrap();
    wait_for(&engine, id, Duration::from_secs(8), is_seeding).await;
    let first = requests.lock().first().cloned().unwrap_or_default();
    assert!(
        first.starts_with("GET http://tracker.invalid/announce?"),
        "unexpected request {first:?}"
    );
    engine.shutdown().await.unwrap();
}
