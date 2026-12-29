# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- User guide in `docs/`, as a Docs7 site.

### Fixed
- The README example for download options imported `ExpectedChecksum` from the
  crate root, where it is not exported.

## [0.8.0] - 2026-12-29

An audit of what happens to files and states when downloads overlap, are
paused, retried, repaired, or shut down, and of the recursive crawler,
Metalink, and uTP code that 0.7.0 only skimmed. The defects below are covered
by new tests in `tests/lifecycle_regressions.rs`,
`tests/lifecycle_torrent_regressions.rs`, and the affected modules; every
integration test in the first two was confirmed to fail against 0.7.0.

### Upgrading
- `add_torrent` / `add_magnet` now fail with `EngineError::AlreadyExists` if
  the same torrent is already in the list, unfinished, with the same
  `save_dir`.
- Seeding torrents no longer count towards `max_concurrent_downloads`, so more
  torrents can be active at the same time than before.
- `torrent::TorrentConfig` and `torrent::WebSeedConfig` have a new `http`
  field, `DownloadOptions` a new `prefer_server_filename` field, and
  `RecursiveOptions` a new `share_headers_across_hosts` field. Code that builds
  these with `..Default::default()` is not affected.
- Recursive jobs with `same_host_only: false` no longer send your headers,
  cookies, referer, and URL credentials to other hosts. Set
  `share_headers_across_hosts` if those hosts need them. An `http://` root that
  redirects to `https://` counts as another origin; name the `https://` URL.
- A failed segmented download now reports the underlying error (`DiskFull`,
  `HttpStatus(403)`, ...) instead of always `ConnectionReset` or `Other`.
- uTP selective ACKs now follow BEP 29, which 0.7.0 and older do not. A uTP
  connection between an old and a new version misreads them when packets are
  lost and can stall; connections to other clients improve.

### Security
- A redirect leading out of a recursive job's scope was followed first and
  rejected afterwards. The other host had by then received the request with
  all custom headers, such as an API key, which `same_host_only` promises
  never happens. Such redirects are now refused before anything is sent, in
  discovery and in child downloads.
- With `same_host_only: false`, every host that a recursive root linked or
  redirected to received the caller's custom headers, `Authorization`, cookies,
  and referer. They now only go to the origin of the root URL.
- HTTP(S) trackers and web seeds ignored `HttpConfig::proxy_url` and
  `accept_invalid_certs`. The README claimed trackers used the proxy, so
  announces exposed the address of users who relied on it. Both now use these
  settings. UDP and WebSocket trackers, DHT, LPD, and peers still connect
  directly; the documentation says so.
- Parsing a hostile directory page took time quadratic in its nesting depth
  or attribute count (9 s for 80 KB in a debug build) on a runtime thread, and
  short links on a page with a very long URL could multiply into a manifest of
  hundreds of megabytes. Link extraction is linear now and such pages are
  skipped.
- `serde_json` 1.0.157 and `serde_bencode` 0.2.5 are now the minimum versions,
  for RUSTSEC-2026-0649, -0650, -0659, and -0715 (stack overflow on deeply
  nested bencode, which the DHT library parses). `Cargo.lock` also moves
  `curve25519-dalek` to 5.1.1 for RUSTSEC-2026-0620.

### Added
- `RecursiveOptions::share_headers_across_hosts` (off by default), for jobs
  that need the caller's headers on other hosts.
- `DownloadEngine::set_speed_limits(id, download, upload)` changes a
  download's own limits while it runs; the change is persisted.
- `DownloadEngine::queue_position(id)`.
- `DownloadOptions::prefer_server_filename` prefers the server's
  `Content-Disposition` name over the last segment of the URL, for links like
  `/download.php?id=7`.
- `Retry-After` (seconds or HTTP date) is honoured when retrying `408`, `429`,
  and `5xx` responses, up to `max_retry_delay_ms`.
- SOCKS4 and SOCKS5 proxies. `proxy_url` was documented to accept them, but
  the crate was built without support and every request failed.

### Changed
- `cargo clippy --all-targets -- -D warnings` passes for every feature
  combination. Internal code that nothing used is gone, and the hashing,
  random number, and URL encoding dependencies are only built with the
  protocols that need them.

### Fixed

#### HTTP downloads
- Two unfinished downloads with the same output name wrote to the same
  `.part` file and corrupted each other. Each now has its own.
- Saved segment progress was applied to any existing `.part` file. If a
  single-connection attempt had started the file over in between, the result
  was a "completed" file with zeros in it.
- A segmented download was renamed to its final name before its checksum was
  verified, so a corrupt transfer replaced a good file of that name. It is
  verified first, and a mismatch discards the data so that a retry can
  succeed.
- A server error or dropped connection while probing, for instance a passing
  `503`, was taken for "no range support": new downloads were reduced to one
  connection, and resumed ones threw their progress away. Probes are retried,
  and a resumable `.part` file is kept.
- `429` and `408` on a segment failed the whole download at once.
- A permanent error from one mirror (say, a `404`) failed a segmented download
  that the primary URL could have completed.
- `repair()` on a download that had never completed deleted an unrelated file
  with its final name, and `verify()` judged that file.
- A name taken from `Content-Disposition` was unknown to the engine until the
  download completed, so `cancel(id, true)` left the `.part` file behind.
- `Content-Disposition` parsing: `filename*` now wins over `filename`;
  parameter names are case-insensitive; quoted names may contain `;` and
  escaped quotes; non-ASCII bytes no longer discard the header; directories in
  the name are dropped instead of failing the download.
- A full disk is reported as `DiskFull`, which is not retried, rather than
  `Io`.

#### Lifecycle
- A `pause()` just as a download left the queue could be overwritten by its
  worker, leaving it `Downloading` for good with nothing behind it.
- A download resumed into the queue was still stored as `Paused` and did not
  start after a restart.
- `set_priority()` right after adding a download could be ignored.
- `shutdown()` took up to 5 to 10 seconds per torrent, one after the other. It
  stops all downloads at the same time now.

#### Torrents
- Seeding torrents kept their concurrency slot, so `max_concurrent_downloads`
  of them blocked the queue indefinitely.
- Shutting down while seeding stored the torrent as `Completed`, which cannot
  be resumed, so it never seeded again.
- Adding the same torrent twice started two workers on the same files.
- A magnet lost its trackers once its metadata had arrived: it stopped
  announcing, and after a restart it found no peers. Its web seeds (`ws=`)
  were never used.
- The first announce had to finish before any peer was contacted, so one dead
  tracker delayed the start by tens of seconds.
- Trackers and the listening port stayed in use after the seed ratio was
  reached, and a paused torrent kept its uTP port.
- DHT and LPD lookups went on after a magnet's metadata turned out to be that
  of a private torrent.

#### uTP
- Selective ACKs were written and read with the bits of each byte reversed, so
  other clients were told that the wrong packets had arrived.
- A dropped connection discarded data and the closing packet still in flight.
  It now stays for up to 10 seconds until the peer has acknowledged them, and
  tells the peer that it is gone.
- Congestion control took a long-lasting queue for the normal delay after 13
  samples and never yielded to other traffic. It also misread "no measurement
  yet" and delays that wrap around zero.
- A full receive window was never announced as open again once the application
  had caught up, which stalled the transfer until a retransmission. Data was
  sent beyond the peer's window, and one missing packet could be refused for
  good when out-of-order data filled the window.
- A retransmitted handshake answered with a sequence number that made the peer
  skip data already sent.
- A reset for one connection could end a neighboring one, a new connection
  could take over the ID of a live one, and one failed datagram could stop the
  UDP socket for every connection.
- Every lost packet cost at least a 500 ms timeout, which also collapsed the
  window. A packet is now sent again as soon as three later ones have been
  acknowledged, and the window is halved.
- A timeout sent everything outstanding again at once. That overflowed the
  buffer that had dropped it, until the connection was given up. Lost packets
  now go out oldest first, as the window allows, and progress keeps a
  connection alive.
- The timeout grew to many seconds: it kept doubling over separate losses, and
  counted the time packets waited behind a lost one as round trip time.
- Only 256 packets were kept and reported behind a missing one, although the
  advertised window admits about 750. The rest was dropped.
- Together: over a simulated link with a 40 ms round trip, 0.7.0 did not finish
  a 2 MiB transfer within 40 s; it now takes about 0.7 s. With
  one in nine packets dropped, a 128 KiB transfer took 2.8 s on average and
  24 s at worst; now 0.5 s and 0.7 s.
- The 30-second limit on a stalled write never expired.
- Writing after `shutdown()` reported success for data that was never
  delivered. It is an error now.

#### Recursive HTTP
- A root such as `/pub` that redirects to `/pub/` used its parent as the
  scope, so "Parent Directory" links mirrored the whole host. The manifest's
  `root_url` and relative paths are now those of the directory.
- Credentials in the root URL (`user:pass@`) were lost after the first page.
- Links whose percent-encoding differs from the root's were treated as out of
  scope; two spellings of one URL aborted the discovery as a collision; an
  unencoded `allowed_prefix` never matched.
- One link that cannot be mapped to a file name (`a%2Fb`) aborted the whole
  discovery. It is skipped.
- Directories covered by an exclude pattern ending in `*` were requested
  anyway, and one that redirected to a login page aborted the discovery.
- With several requests in flight, which files were found near `max_depth`
  depended on response timing.
- `<base href>` and links inside `<noscript>` were ignored; pages that are not
  UTF-8 produced broken URLs; a compressed root page gave an empty manifest
  instead of an error.
- `releases` next to a crawled `releases/` was queued as a file holding the
  listing. A path that is both a file and a directory is now reported as a
  collision by discovery instead of failing during the download.
- With `preserve_paths: false`, patterns only saw the file name, so
  `private/*` excluded nothing. `?` matched a byte instead of a character.

#### Metalink
- Metalink 3 documents returned an empty list. They are an error now.
- `x` and `./x` were not recognised as the same file.
- Spaces next to an entity (`Rock &amp; Roll`) were dropped.

## [0.7.0] - 2026-11-26

Deep-dive audit of the whole engine, plus issues #20 and #21. The defects
below are covered by new tests in `tests/deep_dive_regressions.rs`,
`tests/deep_dive_torrent_regressions.rs`, and the affected modules; each
integration test was confirmed to fail against 0.6.4 before the fix.

0.6.4 was never tagged or published to crates.io, so for users of the
published crate this release also contains everything listed under 0.6.4
below.

### Security
- `cancel(id, true)` on a multi-file torrent ran `remove_dir_all` on
  `<save_dir>/<torrent name>`. A torrent named after a directory that already
  existed took every other file in it along. Only the files listed in the
  torrent are removed now, followed by the directories that leaves empty.
- `rusqlite` 0.43 / `libsqlite3-sys` 0.40 for the bundled-SQLite advisory
  RUSTSEC-2026-0459. This raises the minimum supported Rust version to 1.89.
- With `EncryptionPolicy::Required` the MSE handshake still offered the
  plaintext method, and any `crypto_select` that was not RC4 (including
  values that were never offered) was treated as plaintext. Plaintext is no
  longer offered when encryption is required and the selection is validated.
- Hardened untrusted input: HTTP tracker responses are capped at 2 MiB; a web
  seed that ignores `Range` is refused for resources over 32 MiB instead of
  being buffered whole, once per piece; the known-peer set is capped at 5000
  addresses; PEX only relays peers we dialed and are connected to, at most
  50 per message.

### Added
- `DownloadEngine::set_file_conflict_policy` with `FileConflictPolicy`
  (`Overwrite`, `Rename`, `Fail`) controls what happens when a finished HTTP
  download's name is already taken (#21). The default is unchanged
  (`Overwrite`). `Rename` saves as `name (1).ext`; `Fail` keeps the data in
  the `.part` file and reports a storage error of kind `AlreadyExists`, after
  which `resume()` completes the download.
- `DhtClient::announce_async`, which does not block the async runtime.

### Changed
- Minimum supported Rust version is 1.89 (was 1.85).
- Dependencies: `rusqlite` 0.43, `mainline` 8, `sha1`/`sha2`/`md-5` 0.11,
  `base64` 0.23, `dirs` 7, `num-bigint` 0.5, `quick-xml` 0.42, `scraper`
  0.29, `tokio-tungstenite` 0.30, and all compatible updates. `parking_lot`
  stays on 0.12 (0.13 requires Rust 1.95).
- Capability probing falls back from `HEAD` to `GET` + `Range: bytes=0-0`
  when `HEAD` is refused (#20). URLs that answer `GET` only, such as
  pre-signed S3-style URLs, now get multi-connection downloads and resume
  instead of a single connection that restarted from byte 0 every time.
- The single-connection HTTP path retries failed requests and transient
  statuses (`408`, `429`, `5xx`) with back-off, as the segmented path already
  did. Requests that die on an established connection without a response are
  classified as retryable instead of aborting every segment.
- A segment's retry budget starts over once it has made progress, so a long
  transfer is no longer limited to `max_retries` interruptions in total.
- Tracker announces run concurrently; dead trackers no longer delay the start
  of a torrent by the sum of their timeouts.
- An empty DHT lookup is retried after 15s (backing off) rather than after
  five minutes.
- The bencode parser accepts dictionaries with unsorted keys, as sent by many
  trackers; duplicate keys are still rejected.
- Zero-valued `tick_interval_ms`, `connect_interval_secs` and
  `choking_interval_secs`, an inverted or oversized MSE padding range, and a
  NaN `seed_ratio` are rejected by `EngineConfig::validate`.

### Fixed
- Disk-write errors could be lost. tokio reports a failed file write on the
  next operation, and several paths dropped or synced the file first:
  torrent pieces were recorded as stored when the write had failed (disk
  full), segmented HTTP progress was advanced past a failed write and left a
  hole after resume, and `FileStorage` could rename a truncated record over
  a good one.
- A torrent piece that could not be written stayed in the pending set
  forever and the torrent hung in `Downloading`. The piece is released, and
  an unwritable output now fails the download with a `Failed` event.
- Resuming a single-connection download whose `.part` file was already
  complete got `416` and failed on every attempt; it restarts from byte 0.
- A segment body longer than its range was written before it was checked and
  overwrote the next segment's data.
- Saved segments were resumed without checking that they match the current
  file size; a changed remote file without validators failed on every retry.
- A snapshot written by the periodic persistence task could land after a
  cancel, completion, or pause and overwrite the newer record: cancelled
  downloads reappeared after a restart and completed ones were restored as
  paused.
- Two overlapping `resume()` calls could both start a worker; for torrents
  restored from storage that meant two downloaders on the same files.
- A failed `add_http` / `add_torrent` / `add_magnet` start left an entry in
  `Queued` that the caller had no id for.
- `Have` messages were never sent, so peers only knew the pieces we held at
  connect time.
- A receive timeout in the middle of a peer message discarded the bytes
  already read and desynchronised the stream (permanently, with RC4).
- The connected-peer count leaked when a peer dropped right after the
  handshake, eventually refusing all inbound connections at `max_peers`.
- Blocks requested from a peer that then choked us or disconnected stayed
  reserved until the whole piece timed out and was discarded.
- Endgame mode ignored file selection and downloaded pieces of deselected
  files whenever ten or fewer pieces were missing overall.
- UDP trackers were unreachable when the resolver returned an IPv6 address
  first; DNS resolution for UDP trackers is now bounded as well.
- Local Peer Discovery discarded every LAN peer that listened on the same
  port as this client; own announcements are recognised by a BEP 14 cookie.
- `ChokingManager::new` and `PexState::new` panicked when the system had
  been up for less than a minute or two (`Instant` subtraction).
- Magnet metadata was re-encoded before being stored, which changed the
  info-hash of a non-canonical info dict.
- A piece completed by a peer and a web seed at the same time was counted
  twice.
- Mirror failover also ran on pause/cancel and for local storage errors.
- The `storage` feature did not compile without `http`.
- DHT announces blocked a runtime worker thread for several seconds.

## [0.6.4] - 2026-10-09

Application audit release: every item below was reproduced with a failing
test against 0.6.3 before being fixed, and the new tests ship in
`tests/audit_regressions.rs`, `tests/audit_torrent_regressions.rs`, and the
affected modules.

### Security
- `cancel(id, true)` joined the raw torrent `name` or magnet `dn` onto the
  download directory and called `remove_dir_all`, so a magnet such as
  `dn=..%2Fvictim` could delete a directory outside the download root. The
  output path is now re-validated before any deletion, magnets have no
  output name until metadata arrives, and `Metainfo::parse` rejects names
  and file paths containing `..`, absolute components, or nothing at all.
- HTTP `cancel(id, true)` no longer recursively deletes a directory, or a
  pre-existing file, that merely shares the download's final name; an
  incomplete download only owns its `.part` file.
- URL-derived filenames are percent-decoded before validation, so an encoded
  traversal (`..%2F..%2Fevil`) is rejected instead of being saved verbatim.
- Hardened untrusted torrent input: piece lengths above 256 MiB and file
  sizes that overflow are rejected at parse time; a Local Peer Discovery
  datagram with multi-byte UTF-8 in the info-hash no longer panics the LPD
  listener; the BEP 9 metadata assembler rejects `total_size` changes
  mid-fetch; PEX messages, tracker peer lists, and pre-handshake inbound
  connections are capped; web-seed responses are size-bounded before they
  are buffered; the uTP receive buffer honours the advertised window and
  dropped uTP sockets no longer leak multiplexer entries; a degenerate DH
  public value from a peer aborts the MSE handshake.
- Tracker peer entries are parsed as IP literals only; hostnames no longer
  trigger blocking DNS lookups inside the engine's peer lock. `trackerid`
  values are percent-encoded before being echoed to the tracker.
- Dependency updates for published advisories: `rustls` 0.23.45
  (RUSTSEC-2026-0285), `h2` 0.4.20 (RUSTSEC-2026-0258), `quinn-proto`
  0.11.19 (RUSTSEC-2026-0185), and `quick-xml` 0.41 (RUSTSEC-2026-0194/0195).

### Fixed
- With the default `Preferred` encryption policy the engine could not
  download from plaintext-only peers: a failed MSE exchange was reported as
  "plaintext" on the same, already-poisoned socket. Failures now trigger the
  documented fallback, a fresh plaintext connection.
- `pause()` and `cancel()` returned before the HTTP worker had stopped, so a
  worker stalled in a rate-limiter or back-off wait could append to the
  `.part` file after `resume()` had reopened it, corrupting the result (or
  leaving the partial file behind on cancel). Every wait on the HTTP path is
  now cancellable and lifecycle operations drain the worker (bounded).
- Cancelling or pausing an active torrent aborted the peer loop without its
  per-peer connection tasks, which could write pieces back to disk after the
  files had been deleted. `stop()` now aborts them.
- Streaming readers stalled forever on torrents with pieces larger than
  16 KiB (every real-world torrent) because they requested 64 KiB blocks
  that the piece manager rejects; and could end early when the final rename
  raced a read of the `.part` file.
- `resume(id)` refused downloads in the `Error` state, so the segment
  progress saved on failure was unreachable and the only recovery was
  `repair()`, which discards it. Failed downloads can now be resumed.
- `DownloadOptions { max_connections: Some(0) }` hung forever on a
  zero-permit semaphore; it is now rejected before enqueueing.
- `add_*` and `resume` after `shutdown()` started work whose progress and
  persistence tasks were gone; they now return `EngineError::Shutdown`.
- Global bandwidth limits set through `set_config` / the scheduler reached the
  limiters only with the `http` feature enabled.
- `with_retry` never attempted the request at all when `max_retries` was 0
  (recursive discovery reported "Max retries exceeded" without a request).
- Web seeds: BEP 19 multi-file ranges used torrent-global offsets for pieces
  inside a non-first file (416 or wrong bytes); seeds beyond
  `max_connections` got stuck in `Downloading` with their piece never
  reselected; a zero-length file inside a piece underflowed; BEP 17 URLs
  with an existing query were malformed; `max_connections: 0` panicked;
  in-flight piece tasks survived `shutdown()`.
- `read_block` read a whole piece from disk to serve one 16 KiB block.
- Peers advertising more than 262,144 pieces had their bitfield rejected by
  the 32 KiB message limit; the limit now scales with the piece count.
- The info-hash locator matched `4:infod` inside string values (e.g. a
  comment), producing a wrong info-hash for such torrents.
- Recursive HTTP: `preserve_paths: false` was ignored; `same_host_only`
  ignored scheme and port (credentials could be replayed over plaintext or
  to another port); link text was not percent-decoded; directory pages at
  `max_depth` were fetched but never parsed; the crawl frontier was neither
  deduplicated nor bounded; a slow page could block discovery forever
  (now 120 s per page); a child enqueued after its fail-fast group had
  already tripped still ran; a restored tripped group could trip again;
  `remove_recursive_job` aborted on a child that was concurrently removed;
  one unreadable persisted recursive record prevented engine startup;
  aggregate job state reported the terminal-looking `Partial` while
  children were still paused or queued; progress-driven job events are now
  coalesced to four per second per job.
- Metalink documents with duplicate `<file name>` entries are rejected
  instead of starting two downloads onto one `.part` file.
- `EngineConfig::validate` rejects `torrent.webseed.max_connections: 0`.
- Retry back-off arithmetic saturates instead of overflowing on huge
  configured delays.

### Changed
- `DownloadStatus::metadata.filename` is `None` for magnets until metadata
  is received (`metadata.name` still carries the `dn` display name).
- `RecursiveJobState`: `Running`/`Queued`/`Paused` are reported while any
  child can still change state; `Completed`/`Failed`/`Partial` are terminal.
- `RecursiveOptions::same_host_only` compares the full origin.

### Documentation
- README: broadcast-channel `Lagged` handling in the event loops, resume-
  from-error, cancel/delete semantics, torrent `Seeding` vs `Completed`,
  which `set_config` fields apply live, recursive option semantics, and the
  known gaps (web seeds ignore the HTTP proxy settings; `io-uring` is a
  reserved no-op). The uTP config doc no longer calls the transport
  non-functional.

## [0.6.3] - 2026-09-05

### Added
- `DownloadOptions::start_paused` creates HTTP, torrent, magnet, and recursive
  child downloads paused without starting transfer workers. Explicit resume
  starts them; recursive directory discovery still performs requests.

### Fixed
- Retain metainfo for torrents created paused without storage, allowing later
  verification and resume without a live worker.

### Compatibility
- The new option defaults to false, including when reading older saved options.
  Existing struct literals should use `..Default::default()` or provide
  `start_paused: false` explicitly.

## [0.6.2] - 2026-09-05

This release includes the download and streaming fixes from
[0.6.1](https://github.com/goshitsarch-eng/gosh-dl/releases/tag/v0.6.1),
which was distributed on GitHub only, and enables automated registry publishing.

### Release engineering
- Publish to crates.io using GitHub OIDC Trusted Publishing after the complete
  CI suite and source-package verification pass. No stored API token is needed.
- Create the GitHub release after registry publication succeeds. A rerun skips
  an already-published crate only when its checksum matches the verified package.
- Pin the crates.io authentication action and restrict its temporary token to
  the publishing step.

### Documentation
- Use crates.io installation examples for 0.6.2 and document the one-time
  Trusted Publisher configuration and release recovery process.

## [0.6.1] - 2026-09-05

Rollout hardening for the 0.6 API. This GitHub release also includes the
0.6.0 changes listed below, which were previously committed without a
corresponding GitHub release.

### Fixed
- Reject unsafe or empty HTTP filenames before enqueueing, so lifecycle
  operations cannot act on an unvalidated output path.
- Authenticated HTTP probes now include custom headers, Referer, and cookies.
  Failed HEAD probes fall back to GET, and error-response metadata is ignored.
- Single-stream downloads create nested parent directories. Completed download
  metadata preserves relative subdirectories for readers, verify, repair, and delete.
- Dropping a streaming reader stops its background task. Missing or truncated
  completed HTTP files terminate the stream rather than retrying forever.
- Paused and restored segmented readers expose only the contiguous downloaded
  prefix, preventing preallocated gaps from being returned as valid data.
- Paused torrents release their queue slot, and queued torrents remain paused
  until explicitly resumed. Resume reconstructs a worker and re-enters the queue.
- Torrent repair restarts the worker instead of merely changing engine state;
  this allows seeding, completed, and failed live handles to fetch bad pieces again.
- Restored torrents can be verified and streamed from persisted metainfo without
  starting network peers first.
- uTP re-acknowledges duplicate data after a lost acknowledgment and reports
  out-of-order packets with selective ACKs even when the cumulative ACK is unchanged.
- Verification rejects queued downloads and no longer accepts directories as
  valid HTTP files when checking size.
- Metalink parsing rejects unclosed and multiple roots. Unsupported transport
  URLs no longer hide a usable HTTP/HTTPS mirror with a lower priority.

### Release engineering
- Added regression tests for HTTP, streaming, torrent lifecycle, and Metalink defects.
- Added recursive HTTP and combined optional-feature coverage to the Linux,
  macOS, and Windows CI matrix; checks use the committed lockfile.
- Added a GitHub release workflow gated on the complete CI suite, with versioned
  changelog notes and a verified Rust source package attached to the release.
- Changelog updates also trigger the release gate so corrections to an unpublished
  version can be validated and released from the corrected commit.
- Release-note extraction stops the version heading at its newline, preserving
  the selected version's notes when the changelog contains multiple releases.

### Documentation
- Updated installation, filename precedence, pause/resume, streaming EOF,
  verify/repair, persistence, and Metalink guidance for 0.6.1.
- Aligned the technical specification and recursive HTTP status documents with
  implemented behaviour and CI coverage; replaced machine-local document links.
- Documented the GitHub source-package release process separately from registry
  publishing and corrected changelog comparison links.

## [0.6.0] - 2026-08-22

This version adds the engine features and security fixes listed below.
Testing varies by feature; see the README for coverage and limitations.

### Security
- Server-supplied filenames (Content-Disposition, percent-decoded URL
  segments) are now validated on the segmented download path too — a
  malicious range-capable server could previously write outside `save_dir`
  via `..%2F` traversal
- Bencode parsing is depth-limited (untrusted tracker/peer input could
  overflow the stack) and peer-claimed metadata sizes are bounded (one
  malicious `ut_metadata` message could drive unbounded allocations)
- Fixed panics on untrusted input: multi-byte UTF-8 in magnet info-hashes
  (found by fuzzing) and in GID strings; out-of-range metadata piece indices
  no longer wedge metadata assembly
- UDP tracker responses are verified against the transaction ID before any
  parsing, so stale or forged datagrams can no longer fail an announce
- Fuzz targets (bencode, metainfo, magnet, Content-Disposition) now run in CI

### Added
- **Streaming read API**: `DownloadEngine::open_reader(id, offset)` returns a
  `DownloadReader` implementing `AsyncRead` that yields bytes as they land on
  disk. For torrents, the read position feeds piece selection so the swarm
  fetches what the reader needs next
- **Verify & repair**: `DownloadEngine::verify(id)` re-checks on-disk data
  (checksum for HTTP, full piece re-hash for torrents); `repair(id)`
  re-downloads whatever failed
- **Metalink (RFC 5854)** behind the new `metalink` feature:
  `add_metalink()` / `add_metalink_file()` expand `.meta4` documents into
  downloads wired with mirrors and checksums
- **Mirror segment striping**: segmented downloads assign each segment a
  mirror round-robin with per-URL health tracking; mirrors are cross-checked
  by Content-Range total, and only the primary URL carries If-Range validators
- **Inbound peer connections**: each torrent binds a TCP listener on
  `listen_port_range` (walking the range; port 0 = OS-assigned) and serves
  inbound peers — the advertised port finally accepts connections
- **Unified rate limiting**: a debt-based token-bucket limiter
  (`gosh_dl::RateLimiter`) shared by segmented HTTP, single-stream HTTP,
  torrent peers, and webseeds; per-download `max_download_speed` /
  `max_upload_speed` now work for both protocols, and limits below 16 KiB/s
  are enforced
- **Cross-restart resume validation**: ETag/Last-Modified are persisted and
  checked before resuming a partial file; a changed remote file restarts from
  zero instead of silently merging two versions
- Torrent lifetime transfer totals persist across restarts, so seed-ratio
  decisions survive a restart (and no longer divide by zero on resumed
  complete torrents)
- Engine-level `Seeding` state is now reported with a `StateChanged` event
- `TorrentDownloader::bound_listen_port()` and `utp_listen_port()` accessors

### Changed
- **uTP transport rebuilt** (BEP 29): per-socket driver task (ACKs,
  retransmission, LEDBAT delay feedback), spec-correct connection IDs,
  SYN-ACK sequence handling, selective-ACK processing, inbound uTP
  acceptance, and tuning config that actually reaches the stack. Covered by
  loopback, packet-loss, and full-torrent-transfer tests; still opt-in
- Torrents now respect `max_concurrent_downloads` and priority ordering
  (previously HTTP-only)
- Peers now receive keep-alives; idle peers are disconnected only after 150s
  of true silence instead of 30s; choking decisions apply on idle ticks too
- Periodic tracker re-announce honoring the announce interval; failed peers
  back off exponentially (60s doubling, 15min cap); paused torrents stop
  dialing peers
- Rarest-first piece selection is live (availability tracked from
  bitfield/have messages and decremented on disconnect); requested blocks are
  marked so peers no longer all fetch the same blocks; endgame duplicates are
  cancelled on receipt and `enable_endgame` is honored
- The default encryption policy is honored as configured — a default
  "Preferred" config was previously rewritten to "Disabled"; the MSE
  initiator now handles responder PadB (mainstream clients no longer fail
  with "Invalid VC"), and `Allowed` attempts MSE with plaintext fallback
- `DownloadOptions` persist across restarts, so resume keeps file selection,
  sequential mode, connection caps, and speed limits; restored `Queued`
  downloads auto-start
- Recursive discovery: autoindex sort links no longer multiply crawls, page
  and file limits truncate (with a warning) instead of discarding all
  progress, one failed page no longer aborts discovery, and HTML bodies are
  streamed against the size cap
- WebSeeds: BEP 17 vs BEP 19 seeds are typed correctly, BEP 19 URLs include
  the torrent-name directory, and webseed tasks stop on `stop()`
- UDP tracker announces follow a scaled-down BEP 15 retry schedule
  (5s/10s/20s) with 60s connection-ID reuse; WebTorrent (WSS) announces use
  binary-string encoding as the protocol requires
- File preallocation (`allocation_mode`) is wired and runs before torrent
  verification; `choking_interval_secs` below 10s is honored
- `governor` dependency replaced by the built-in rate limiter

### Fixed
- Segmented download retries re-measure the partial file each attempt instead
  of appending range bytes at a stale offset (silent corruption); reopened
  partials are truncated to the expected size; saved segments are discarded
  when the partial file is missing (zero-filled holes) or the remote file
  changed
- Three priority-queue races that could permanently wedge the queue (lost
  wakeup, pop-wrong-entry, permit released after notification)
- `cancel()`/`shutdown()` dropped the torrent `stop()` future un-polled, so
  shutdown never ran and peer tasks kept downloading; shutdown now persists a
  final snapshot including segment state
- The engine's background tasks held strong self-references, making `Drop`
  unreachable; they now hold weak references
- Pausing a segmented download no longer surfaces as a fatal "size mismatch"
  error that also churned mirror failover
- Torrent piece re-verification clears stale bits, so corruption after the
  initial check is detected (verify/repair depends on this)
- SQLite migrations run in a transaction (a crash mid-migration previously
  disabled persistence forever, silently); a configured-but-broken database
  is now a hard error instead of a silent no-persistence downgrade
- The SQLite upsert covers all mutable columns (resolved magnet names were
  never persisted); `save_torrent_data`/`save_runtime_metadata` return
  `NotFound` instead of silently doing nothing
- `FileStorage` fsyncs before rename (torn records on power loss);
  `compact()` no longer races in-flight writes; `MemoryStorage::delete_download`
  removes torrent data
- Cancel-with-delete removes the correctly-named partial file
  (`file.zip.part`, not `file.part`)
- Segmented downloads report aggregate speed instead of one connection's rate
- `min_segment_size: 0` is rejected by config validation (division by zero);
  the uTP `enabled` serde default matches `Default` (a config file omitting
  the key no longer silently enabled uTP)

## [0.5.0] - 2026-06-09

### Added
- Batch operations: `pause_all()`, `resume_all()`, and `cancel_all()` engine APIs with per-download outcomes reported via the new `BatchResult` type (#11)
- Pluggable persistence: `DownloadEngine::with_storage()` accepts any custom `Storage` implementation, enabling resume-from-breakpoint without the built-in SQLite storage or the `storage` feature (#11)
- `FileStorage`: built-in file-based storage using one JSON sidecar per download (aria2 control-file analog) with atomic temp-file writes
- `Segment` and `SegmentState` now derive `Serialize`/`Deserialize`, and `async_trait` is re-exported from `gosh_dl::storage`, making third-party `Storage` implementations easier

### Changed
- `pause()` (and `pause_all()`) now accepts downloads in the `Queued` state, so pausing the whole queue no longer lets waiting downloads get promoted into freed slots
- Recursive discovery now fetches pages concurrently, honoring the previously unused `RecursiveOptions::max_discovery_concurrency` option (#10)
- Updated transitive dependencies to pick up security fixes: quinn-proto 0.11.14, aws-lc-rs 1.17.0 / aws-lc-sys 0.41.0, rustls 0.23.40, rustls-webpki 0.103.13, reqwest 0.13.4, rand 0.9.4 / 0.10.1

### Fixed
- Pausing or cancelling a queued download no longer leaves an orphaned entry in the priority queue that could later acquire a download slot
- CI workflow now declares least-privilege `permissions: contents: read` (CodeQL alerts #1, #2, #3, #5)

## [0.4.0] - 2026-04-11

### Added
- Recursive HTTP directory mirroring behind the `recursive-http` feature flag
- `discover_http_recursive()` and `add_http_recursive()` engine APIs
- Recursive boundary types: `RecursiveOptions`, `RecursiveManifest`, `RecursiveJob`, `TrackedRecursiveJob`, `RecursiveJobStatus`, and `RecursiveJobEvent`
- Recursive parent job lifecycle APIs: `list_recursive_jobs()`, `recursive_job()`, `cancel_recursive_job()`, `remove_recursive_job()`, and `subscribe_recursive_jobs()`
- Dedicated recursive parent event stream separate from `DownloadEvent`
- SQLite schema v4 support for persisted tracked recursive jobs
- Regression coverage for HTTP limiter accounting, mirror failover, magnet preference retention, live config updates, and recursive parent-job behavior

### Changed
- Recursive HTTP child downloads now reuse the standard HTTP pipeline while carrying redirect-scope and fail-fast runtime metadata through persistence/restart
- Runtime configuration updates now propagate to live HTTP bandwidth limits and download queue concurrency
- Torrent downloads now derive runtime transport, webseed, and scheduling settings from `EngineConfig::torrent`

### Fixed
- Recursive enqueue is now transactional: if child creation fails partway through, already-added children are rolled back instead of being left orphaned
- Recursive redirect scope is enforced during discovery, child downloads, and resumed child downloads restored from storage
- HTTP rate limiting now charges exact byte counts instead of incorrect fixed-size chunks
- Per-download HTTP mirrors and `max_connections` are now wired into execution
- Resume now preserves priority, checksum, and mirrors
- Magnet `selected_files` and `sequential` preferences now persist until metadata is available
- Torrent webseed, transport policy, and encryption settings are now wired through without regressing plaintext/TCP defaults
- Recursive HTTP child downloads no longer deadlock in `Queued` during state-transition updates

### Documentation
- Updated the README, technical spec, and recursive design/checklist docs to match the current shipped recursive feature set and remaining follow-up work

## [0.3.2] - 2026-03-11

### Fixed
- **Downloads bombing out on mid-stream connection drops**: body/decode errors from reqwest were classified as non-retryable `NetworkErrorKind::Other`, making the retry loop dead code for the most common failure mode — now correctly classified as `ConnectionReset` (retryable)
- **Double retryability bug in `From<reqwest::Error>`**: the `From` impl computed a narrow retryable set (only Timeout and ConnectionRefused) instead of using the standard `EngineError::network()` constructor which also covers ConnectionReset, Unreachable, 408, 429, and 5xx
- **Segment errors hardcoded as non-retryable**: segment request send and stream errors manually constructed `NetworkErrorKind::Other` instead of using proper reqwest error conversion — all segment errors now classify correctly
- **Segmented download aggregate error always non-retryable**: when segments failed with retryable errors (e.g. 500s), the aggregate error was wrapped as `Other` (non-retryable) — now preserves retryability from underlying segment errors
- **Single-stream downloads never retrying on stream errors**: `stream_to_file()` had no retry mechanism — stream errors now trigger automatic retry with resume (via Range requests when supported) or restart from byte 0 (when server lacks range support)
- **Segment progress lost on failure**: the engine error handler never saved segment progress, so retrying a failed segmented download restarted from zero — segment progress is now saved to both memory cache and database before marking failure
- **Sibling segments wasting bandwidth after fatal error**: when one segment hit a non-retryable error (403, 404), other segments continued downloading until completion — added a child cancellation token that stops siblings promptly

### Changed
- Default `max_retries` increased from 3 to 5 for better resilience on flaky connections

### Added
- 6 new integration tests: retry exhaustion with retryable flag, permanent 4xx non-retry, 416 fallback to single-stream, ETag change restart, sibling cancellation on fatal segment error, segment progress preservation on failure

## [0.3.1] - 2026-03-08

### Fixed
- **Segmented downloads stopping late when range support disappears**: segmented HTTP transfers now downgrade to a single stream and restart safely from byte `0` instead of failing after a server or CDN ignores a later `Range` request
- **Resume attempts failing hard on ignored `Range` responses**: single-connection HTTP resumes now restart cleanly from byte `0` when the server returns a full-body response instead of an appendable partial response
- **Poor diagnostics for `If-Range` mismatches**: ranged-response validation now distinguishes likely validator/resource changes from plain ignored ranges and surfaces restart-required errors without reintroducing over-100% progress

## [0.3.0] - 2026-03-08

### Fixed
- **HTTP progress still exceeding 100% on compressed responses**: disabled transparent `gzip`/`brotli` decoding for engine-managed downloads and now force `Accept-Encoding: identity` so byte accounting matches the on-the-wire `Content-Length`
- **Incorrect total size when `HEAD` and `GET` disagree**: single-connection downloads now prefer the actual `GET` response length, log mismatches, and fail early if streamed bytes exceed the expected total instead of drifting past completion
- **WebSeed byte accounting drift**: WebSeed requests now use the same identity-encoding behavior as HTTP downloads so torrent-backed web downloads keep progress aligned with transferred bytes

## [0.2.9] - 2026-03-08

### Fixed
- **HTTP progress exceeding 100%**: resumed and segmented downloads now reject `200 OK` responses to `Range` requests and require valid `206 Partial Content` + `Content-Range`, preventing duplicate byte accounting when servers falsely advertise range support
- **Segment retry policy not honoring retryable HTTP statuses**: `408`, `429`, and `5xx` responses are now marked retryable so segmented downloads actually retry transient server failures before surfacing an error
- **Progress invariant coverage**: added regression tests for lying range support, segmented retry/resume edge cases, and torrent progress bounds so `completed_size` no longer silently drifts past `total_size`

## [0.2.8] - 2026-03-06

### Changed
- Updated `rand` from 0.9 to 0.10 — avoids duplicate dependencies in downstream projects
  - Migrated from `Rng` trait to `RngExt` trait (renamed in 0.10)
- Tightened `mainline` version from `"6"` to `"6.1.0"` to prevent resolving unexpectedly old versions

## [0.2.7] - 2026-02-14

### Fixed
- **CI formatting failure**: `rustfmt` required line-wrapping on `tracing::debug!` macro calls added in v0.2.6

## [0.2.6] - 2026-02-14

### Fixed
- **Completed downloads lost on restart**: `persist_active_downloads()` only saved downloads where `is_active()` returned true (Downloading/Seeding/Connecting), so completed state was never written to the database — added event-driven persistence that saves state immediately when a download completes
- **Completed downloads invisible after reload**: `load_persisted_downloads()` had an explicit `continue` that skipped any download with `Completed` state, making completed downloads vanish from the UI on restart — removed the skip so completed downloads load as inert entries
- **Error state not persisted**: downloads that failed were also never persisted (same `is_active()` filter), so error state and messages were lost on restart — added persistence at all five error transition sites

## [0.2.5] - 2026-02-14

### Fixed
- **CI failures across all jobs**: removed phantom `test_http_large` example entry from Cargo.toml that referenced a file not committed to the repository
- **Clippy `too_many_arguments` lint**: added `#[allow]` on `SegmentedDownload::start()` which grew to 8 parameters after the retry policy addition
- **Code formatting**: ran `cargo fmt` on files modified in v0.2.4 (`engine.rs`, `segment.rs`, `webseed.rs`)

## [0.2.4] - 2026-02-13

### Fixed
- **Torrent completion event never fires**: added success-path handling after `run_peer_loop()` in both torrent and magnet download paths — downloads reaching 100% now correctly emit `DownloadEvent::Completed`
- **HTTP pause/resume loses progress without storage**: cached segment data in memory so resume works even without a `database_path` configured
- **WebSeed connections not counted in peer stats**: `progress()` now includes active WebSeed connections in the connected peers count
- **"Piece N not found in pending" race condition**: `verify_and_save()` now returns `Ok(false)` for duplicate/late blocks instead of erroring, preventing spurious failures in endgame mode
- **Slow torrent speeds**: increased `max_pending_requests` from 16 to 64, allowing higher throughput on fast connections
- **Dead tracker URLs in magnet example**: replaced non-functional tracker URLs in `magnet_smoke.rs` with operational ones

## [0.2.3] - 2026-02-13

### Fixed
- **Large file downloads failing at ~400MB**: the reqwest HTTP client was configured with `.timeout()` which sets a total request deadline (default 60s), not a per-read idle timeout — downloads taking longer than 60 seconds would be killed mid-stream; switched to `.read_timeout()` which resets after each successful read
- **Segment failures killing entire download**: wired the existing `RetryPolicy` into the segmented download path — each segment now retries with exponential backoff and resumes from the byte position already written instead of failing the whole download immediately
- **Rate limiter silent overflow**: speed limits were cast from `u64` to `u32` with truncation; values above `u32::MAX` now clamp instead of wrapping to zero
- **SQLite busy errors with concurrent readers**: added `busy_timeout(5s)` so external tools (GUI, CLI monitors) reading the database don't cause `SQLITE_BUSY` failures
- **Segment persistence not atomic**: wrapped `save_segments()` DELETE+INSERT in an explicit transaction to prevent corrupt resume data on crash
- **WebSeed unbounded memory growth**: replaced unbounded event channel with a bounded channel (`max_connections * 2` capacity) to apply backpressure when the consumer falls behind
- **WebSeed timeout same as main client**: applied the same `.timeout()` → `.read_timeout()` fix to the WebSeed HTTP client

## [0.2.2] - 2026-02-07

### Fixed
- **CI caching**: sanitize feature flag matrix values in cache keys to avoid commas rejected by `Swatinem/rust-cache`

## [0.2.1] - 2026-02-07

### Fixed
- **CI formatting**: ran `cargo fmt` across all source files to pass format check
- **MSRV bumped to 1.85**: `curve25519-dalek` v5 (transitive dep from `mainline`) requires Rust edition 2024, which needs Rust 1.85+

## [0.2.0] - 2026-02-07

This is a major milestone release that significantly improves the BitTorrent stack,
adds proper infrastructure, and restructures the public API.

### Added

#### Infrastructure
- **Feature flags**: `http`, `torrent`, `storage`, `full` — compile only what you need
- **SQLite schema versioning**: `PRAGMA user_version` with automatic migrations
- **GitHub Actions CI**: test matrix, fmt, clippy, MSRV verification
- **Fuzz targets**: bencode, metainfo, magnet URI, and content-disposition parsers

#### API & Ergonomics
- **`DownloadOptions` builder**: 16 chainable builder methods (`new`, `priority`, `save_dir`, `filename`, etc.)
- **Error helpers**: `is_not_found()`, `is_network()`, `is_shutdown()` on `EngineError`
- **Examples**: `http_download.rs`, `torrent_download.rs`, `progress_display.rs`

#### BitTorrent Protocol
- **uTP transport** (BEP 29): fully wired into peer connections with `TorrentConfig.enable_utp` opt-in flag; uTP-first with TCP fallback
- **IPv6 compact peers** (BEP 7): `peers6` key parsing in HTTP tracker responses (18-byte compact format)
- **Cross-file WebSeed pieces** (BEP 19): separate HTTP Range requests per file segment for pieces spanning multiple files
- **Torrent crash recovery**: resume downloads from SQLite-stored torrent data (schema v2 migration)
- **24 torrent integration tests** using MockPeer for handshake, bitfield, and piece serving

### Fixed
- **MSE cipher state sync**: RC4 cipher instances are now correctly reused across handshake phases instead of being re-derived
- **`DownloadId::from_gid()` round-trip**: documented lossy behavior (8/16 UUID bytes); added `matches_gid()` for safe comparison
- **Tracker panic on TLS failure**: `TrackerClient::new()` now returns `Result` instead of panicking
- **Peer connection timeout**: dedicated 10s constant (`PEER_CONNECT_TIMEOUT`) prevents indefinite hangs
- **DHT blocking**: `get_peers()` wrapped in `spawn_blocking` to avoid starving the Tokio runtime
- **uTP accept() remote address**: `PendingConnection` now stores the actual remote address instead of `0.0.0.0:0`
- **Magnet link resume**: verify existing files when metadata is received, so partial downloads resume instead of restarting from scratch (thanks to [@fentas](https://github.com/fentas) for [reporting and fixing this](https://github.com/goshitsarch-eng/gosh-dl/pull/9))

### Changed
- **Unified `&self` API**: all public methods now take `&self` via `Arc::new_cyclic` + `Weak<Self>` pattern (previously mixed `&self` and `&Arc<Self>`)
- **Internal visibility**: restricted sub-module exports with `pub(crate)` across http, torrent, storage, and lib modules
- **README**: restructured feature list into honest maturity tiers (Tested / Lightly Tested / Planned)

## [0.1.6] - 2026-01-24

### Changed
- Updated `rand` from 0.8 to 0.9
  - Migrated from `thread_rng().gen()` to `rng().random()` API
  - Migrated from `thread_rng().fill()` to `rng().fill()` API
- Updated `tokio-tungstenite` from 0.24 to 0.28
  - Adapted to `Message::Text` now using `Utf8Bytes` instead of `String`
- Updated `rusqlite` from 0.32 to 0.38
  - Fixed `u64` no longer implementing `ToSql` directly
- Updated `reqwest` from 0.12 to 0.13
  - Renamed `rustls-tls` feature to `rustls`
- Updated `governor` from 0.8 to 0.10
- Updated `socket2` from 0.5 to 0.6
- Updated `dirs` from 5 to 6
- Updated `bytes` from 1 to 1.11

## [0.1.5] - 2026-01-12

### Fixed
- Fixed progress reporting exceeding 100% in BitTorrent endgame mode
  - Race condition in `verify_and_save()` allowed multiple threads to increment `verified_bytes` for the same piece
  - Now only the first thread to remove a piece from pending increments the counters

## [0.1.4] - 2025-01-10

### Added
- WebSocket Secure (WSS) tracker support for WebTorrent compatibility
  - Supports both `wss://` and `ws://` tracker URLs
  - JSON-based announce protocol with dictionary and compact peer formats
  - Full timeout handling and error reporting

### Fixed
- UDP tracker DNS resolution now uses async `tokio::net::lookup_host()` instead of blocking `std::net::ToSocketAddrs`
  - Prevents blocking the tokio runtime thread during DNS lookups
  - Improves performance and reliability for UDP tracker announces

### Dependencies
- Added `tokio-tungstenite` 0.24 for WebSocket support
- Added `base64` 0.22 for compact peer decoding in WSS responses

## [0.1.3] - 2024-12-XX

### Fixed
- Priority changes via `set_priority()` are now persisted immediately to the database
  - Previously, priority changes were only saved during the periodic 30-second persistence cycle
  - This ensures priority survives application restarts even if changed shortly before shutdown

### Documentation
- Added persistence note to `set_priority()` doc comment

## [0.1.2] - 2024-12-XX

### Security
- Updated `mainline` crate to v6 to resolve LRU cache soundness vulnerability
  - The previous version had a potential memory safety issue in the underlying LRU implementation

## [0.1.1] - 2024-12-XX

### Fixed
- Fixed missing `storage.delete_download(id)` call when canceling downloads
  - Previously, canceled downloads were not properly removed from the database
  - This caused orphaned entries that could accumulate over time

## [0.1.0] - 2024-12-XX

### Added
- Initial release of gosh-dl download engine library

#### HTTP/HTTPS Downloads
- Multi-connection segmented downloads (up to 16 parallel connections)
- Automatic resume with ETag/Last-Modified validation
- Connection pooling with token bucket rate limiting
- Custom headers (User-Agent, Referer, cookies)
- Mirror/fallback URL support with automatic failover
- Checksum verification (MD5, SHA256)
- Proxy support (HTTP, HTTPS, SOCKS5)

#### BitTorrent Protocol
- Full protocol support (BEP 3)
- Magnet URI parsing and metadata fetching (BEP 9)
- DHT for trackerless downloads (BEP 5)
- Peer Exchange (BEP 11)
- Local Peer Discovery (BEP 14)
- HTTP and UDP tracker support (BEP 3, BEP 15)
- WebSeeds (BEP 17 Hoffman-style, BEP 19 GetRight-style)
- Message Stream Encryption (MSE/PE)
- uTP transport protocol (BEP 29) with LEDBAT congestion control
- Private torrent handling (BEP 27)

#### Download Management
- Priority queue (Critical, High, Normal, Low)
- Bandwidth scheduling with time-based rules
- Partial torrent downloads (file selection)
- Sequential download mode for streaming
- File preallocation (none, sparse, full)

#### Reliability
- SQLite-based state persistence with WAL mode
- Automatic retry with exponential backoff and jitter
- Crash recovery and resume
- Segment-level progress tracking for HTTP downloads

[Unreleased]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.8.0...HEAD
[0.8.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.6.3...v0.7.0
[0.6.4]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/goshitsarch-eng/gosh-dl/compare/d475e65feedf1fd5da88bb9e29d99bc8696467a0...v0.6.1
[0.6.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.5.0...d475e65feedf1fd5da88bb9e29d99bc8696467a0
[0.5.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.3.2...v0.4.0
[0.3.2]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.9...v0.3.0
[0.2.9]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.8...v0.2.9
[0.2.8]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.7...v0.2.8
[0.2.7]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.6...v0.2.7
[0.2.6]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.5...v0.2.6
[0.2.5]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.4...v0.2.5
[0.2.4]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.3...v0.2.4
[0.2.3]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.2...v0.2.3
[0.2.2]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.6...v0.2.0
[0.1.6]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.5...v0.1.6
[0.1.5]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.4...v0.1.5
[0.1.4]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.3...v0.1.4
[0.1.3]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.2...v0.1.3
[0.1.2]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/goshitsarch-eng/gosh-dl/releases/tag/v0.1.0

[0.6.3]: https://github.com/goshitsarch-eng/gosh-dl/compare/v0.6.2...v0.6.3
