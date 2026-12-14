# Status

Last updated: 2026-12-08

## Summary

The repository now contains the Rust workspace described by the design documents. Two crates build headlessly: `dafa-core` holds the domain, application and infrastructure layers; `dafa-app` holds the eframe interface, native wry webview and the composition root.

## Implemented in this repository

- Workspace manifest with `crates/core` and `crates/app`.
- Domain download state machine, progress invariants, queue ordering and concurrency limit.
- Command pattern: ten commands with stable IDs, a shared context and a dispatcher.
- Download service with queueing, start, pause, resume, retry, cancel, remove, progress events and synchronous transfer execution on a background thread.
- Typed errors at every module boundary.
- Embedded English catalog with English fallback; `locales/en.json`.
- JSON configuration with defaults, field-level recovery, atomic save and round-trip tests.
- Download list persisted to `downloads.json` outside the configuration, restored on startup with paused downloads resumable after a restart.
- `AppPaths` for Windows and Linux configuration, log and download locations.
- Tracing logger with daily rotation, bounded retention and a flush guard.
- Filesystem storage with separate append `.part` and preallocated `.pdl` layouts, resume and atomic publication.
- Numbered destination allocation: a download never overwrites an existing or already tracked file name.
- HTTP transport with range-based resume, `If-Range` validators and cooperative cancellation.
- File extension correction on completion, using the response content type or magic bytes, so captured images open in normal viewers.
- Browser screen, downloads screen and settings screen built from a shared theme module.
- Manual download entry from the Downloads tab: URL dialog, background metadata inspection and a pre-filled confirmation dialog.
- Modular page scanners behind one contract; images ship first, other file types plug in without touching existing scanners.
- Scan dialog with a file-type filter (Images, Videos, Audio, Documents, Compressed, plus All) wired to the implemented scanners.
- Native wry webview with page-load detection, image scanning through IPC, a scan-results modal and link capture into the download queue.
- Unit tests in the same files as the code. No integration tests and no display-dependent tests.
- `cargo build`, `cargo test`, `cargo fmt --check` and strict clippy pass on the Windows target.

## Documented but not implemented

| Capability | Where described | Status |
|---|---|---|
| Segmented (multi-connection) transfers | [architecture.md](architecture.md) | Transport performs one resumable range stream. `segment_count` is stored but not yet split across workers. |
| Config recovery notice in the interface | [architecture.md](architecture.md) | Malformed files fall back to defaults; the interface does not yet show a recovery banner. |
| Unsupported config version migration | [architecture.md](architecture.md) | No version field exists yet. |
| Remaining catalogue keys for future screens | [architecture.md](architecture.md) | Only keys used by the current screens exist. |
| Linux build verification | [AGENTS.md](../AGENTS.md) | Not run in this environment. |

## Verification

Commands run in this repository:

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

All passed on the Windows target with the Rust 1.100 toolchain. GUI behaviour is left to the user as required by [AGENTS.md](../AGENTS.md).
