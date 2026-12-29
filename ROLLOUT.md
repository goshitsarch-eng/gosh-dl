# 0.6.1 rollout audit

Audit baseline: `d475e65` (`main`, version 0.6.0). The latest GitHub release
at audit time was 0.5.0. No open GitHub issues were returned.

## Defects addressed

| Area | Observable failure | Resolution |
| --- | --- | --- |
| HTTP authentication | The initial HEAD probe omitted authorization, Referer, and cookies, so valid authenticated downloads could fail before GET. | Apply request credentials to probes and the single-stream metadata request. |
| HEAD fallback | A failed HEAD request prevented the documented GET fallback. Error-page headers could also become download metadata. | Fall back to GET and use only successful HEAD metadata. |
| Output paths | Unsafe filenames were stored before worker-side validation; small nested downloads could not create their parent directories. | Validate before enqueue and create nested parents. |
| Nested lifecycle | Completion kept only the basename, so verify/read/repair/delete later targeted the wrong file. | Preserve the path relative to the download directory. |
| Streaming lifetime | Dropping a reader while it waited for data left its task and engine reference alive. | Abort the pump on reader drop. |
| Missing completed files | Readers retried missing/truncated completed HTTP files indefinitely. | Terminate the stream; callers can detect short reads from the expected size. |
| Segmented streaming | Paused/restarted downloads used aggregate byte counts as readable prefixes, exposing preallocated holes. | Restore segment state and compute the gap-free prefix. |
| Torrent pause/resume | Queued torrents could start after pause; paused torrents held concurrency slots. | Stop the old worker and resume through a fresh queued worker. |
| Torrent repair | Changing the engine state did not restart a finished worker or leave seeding mode. | Reconstruct the downloader with its metainfo and restart through the queue. |
| Torrent restart APIs | Verify and streaming depended on a live downloader handle. | Build a verified piece bitmap from persisted metainfo without starting peers. |
| uTP packet loss | A lost ACK could stall a transfer because duplicate and out-of-order data did not cause fresh feedback. | Re-ack data regardless of cumulative ACK advancement and include selective ACK gaps. |
| Verification | Queued downloads could be verified while about to start; directories could satisfy an HTTP size-only check. | Reject queued verification and require regular files. |
| Metalink | Truncated/multiple roots were accepted; an FTP URL could prevent use of an available HTTP mirror. | Enforce root closure and choose supported transports. |
| CI and release | Recursive HTTP was absent from platform tests; no automated release gate existed; fuzz lockfile still described 0.5.0. | Expand the matrix, refresh lockfiles, and gate source-package releases on CI. |

The first five new HTTP regressions were run against the unmodified
implementation and all failed. The corrected implementation passes them.
Further tests cover restored segmented reads, torrent queue/repair/restart,
and malformed or mixed-transport Metalinks.

The first release validation run exposed a uTP packet-loss timeout on macOS.
A deterministic lost-ACK regression then failed against that code; the fix
restores acknowledgments for duplicate and out-of-order data without relaxing
the packet-loss test or the release gate.

## Validation and release gate

- Full feature tests exercise HTTP retries/resume, checksums, mirrors,
  recursive jobs, storage, Metalink, mock torrent peers, inbound connections,
  and uTP transfers.
- Minimal-feature tests check that HTTP/torrent integrations remain optional.
- Formatting, Clippy, Rust 1.89 compatibility with the committed lockfile,
  and verified Cargo packaging are release gates.
- GitHub CI runs the feature matrix on Linux, macOS, and Windows, plus the
  four existing fuzz smoke targets. The release workflow runs this suite
  before creating a version tag and attaching the `.crate` source package.
- This is a library release, not a standalone application binary. Version 0.6.1
  was published on GitHub only. Starting with 0.6.2, the workflow publishes to
  crates.io through Trusted Publishing before creating the GitHub release.
  See the README for the one-time crate-owner configuration.

## Remaining scope and validation work

| Priority | Area | Remaining work |
| --- | --- | --- |
| Before broad network rollout | DHT, PEX, LPD, encryption, trackers and proxies | Run interoperability and long-duration tests with representative real servers/clients. DHT network tests are intentionally ignored locally; proxies are covered by minimal local SOCKS5 and HTTP fixtures only. Fixture tests do not prove every real-world combination. |
| Before depending on inbound encryption | MSE responder | Inbound MSE remains unimplemented. Outgoing encryption is implemented; inbound peers are plaintext-only under compatible policies. |
| Before depending on IPv6-only trackerless discovery | DHT IPv6 | Remains dependent on upstream `mainline` support. |
| Before using Metalink as a complete RFC implementation | Metalink subsets | Torrent `metaurl`, piece hashes, and unsupported whole-file hash algorithms remain ignored; declared size is parsed but not an independent download integrity constraint. Supply a supported whole-file checksum. |
| Before enabling experimental features broadly | uTP and recursive mirroring | Keep opt-in during deployment trials. Test large swarms, lossy/WAN paths, authentication redirects, large directory trees, and filesystem behavior used by the consuming app. |
| Follow-up hardening | Persistence and lifecycle concurrency | Add process-kill/power-loss recovery tests and simultaneous pause/resume/cancel stress tests. Current tests cover selected restart and queue scenarios, not every operation interleaving. |

The 0.6.1 patch addresses the reproducible failures above. It does not claim
that every optional feature is production-proven, and it is not a 1.0 API
stability declaration.

## 0.8.0 lifecycle audit

This pass went after the gaps listed under 0.7.0: what happens to files and
states when downloads overlap, are paused, retried, or shut down, plus the
two areas skimmed last time (uTP and the recursive crawler). See the 0.8.0
changelog entry, `tests/lifecycle_regressions.rs`, and
`tests/lifecycle_torrent_regressions.rs`; every test in those two files was
confirmed to fail against 0.7.0. Closed from the 0.7.0 list: downloads
sharing one `.part`, duplicate torrents, seeding torrents holding their slot,
and server-chosen names unknown until completion; from the 0.6.4 list: web
seeds (and, contrary to the README, trackers) ignoring the proxy settings.

Remaining validation gaps after 0.8.0: each torrent still opens its own DHT,
LPD, and uTP sockets; UDP/WebSocket trackers, DHT, LPD, and peers do not use
the proxy; failing over to another mirror restarts a download from zero
unless the servers send matching validators; and the repository has no CI at
the moment, so this release was tested on Linux only.

## 0.7.0 deep-dive audit

A line-by-line read of the HTTP, engine, storage, and torrent core (piece
manager, peer wire, trackers, web seeds, DHT/LPD/PEX glue, MSE handshake),
with each defect reproduced by a failing test where a test could reach it;
see the 0.7.0 changelog entry, `tests/deep_dive_regressions.rs` and
`tests/deep_dive_torrent_regressions.rs`. Notable items: disk-write errors
lost on drop (torrent pieces recorded as stored on a full disk), cancel with
delete removing a whole same-named directory, stale persistence snapshots
resurrecting cancelled downloads, `Have` messages never being sent, peer
streams desynchronised by receive timeouts, and `HEAD`-only probing
(issue #20). 0.6.4 was never tagged or published; 0.7.0 supersedes it.

Remaining validation gaps after 0.7.0: the uTP socket/multiplexer/congestion
code and the recursive crawler were only skimmed in this pass; a download's
name taken from `Content-Disposition` is not known to the engine until
completion, so `cancel(id, true)` before then can leave that `.part` file
behind; two downloads given the same output name share one `.part` file;
adding the same torrent twice is not detected; seeding torrents keep their
concurrency slot; each torrent opens its own DHT, LPD, and uTP sockets; the
items listed under 0.6.4 below still apply. The minimum Rust version is 1.89,
required by the SQLite security fix.

## 0.6.4 application audit

A full audit of the engine (lifecycle, security, protocol input handling,
recursive mirroring, web seeds, documentation) reproduced each defect with a
failing test before fixing it; see the 0.6.4 changelog entry and the
`tests/audit_*.rs` suites. Notable items: path traversal through torrent
names and magnet `dn` on delete, the default encryption policy being unable
to reach plaintext-only peers, pause/resume racing the HTTP worker on the
`.part` file, peer tasks surviving cancel, and the streaming reader stalling
on real-world piece sizes.

Remaining validation gaps after 0.6.4: web seeds do not honour the HTTP
proxy/TLS settings; DHT, LPD, PEX, uTP, and MSE are still validated with
local fixtures rather than public swarms; Windows and macOS are exercised by
CI only.

## 0.6.3 queue creation

The CLI review exposed a race when an application starts downloads and then
pauses them to simulate queue-only work. `DownloadOptions::start_paused` now
creates paused records before any worker exists. Regressions verify no HTTP
requests before resume, paused recursive children, restart recovery, and
in-memory torrent/magnet creation and resume.
