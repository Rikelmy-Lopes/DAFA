# Architecture

Structure, boundaries and data locations. Mandatory rules are in [AGENTS.md](../AGENTS.md); interface behavior is in [UI Design](ui-design.md). This file owns structure and data.

## Goals

- Download manager with an embedded browser: browse, capture and queue without leaving the app.
- Domain logic free of egui, `wry`, the filesystem and the network.
- Every user action expressed as a command with a stable ID; results published as events.
- Configuration and logs discoverable by the user.

## Principles

- **Clean Architecture:** dependencies point inward. The domain has no external dependencies; the application depends on the domain and on ports it declares; infrastructure implements those ports; the composition root wires them together.
- **Command Pattern:** a UI intent becomes a `Command` value. A dispatcher executes it through an application use case and publishes events. The UI polls results; it does not run work inline.
- **Single responsibility:** a module, file or type has one reason to change. Extract a helper rather than nest behavior.
- **Headless core:** `core` builds and tests on a machine with no display.

## Crate split

The workspace contains two crates: `crates/core` (`dafa-core`) and `crates/app` (`dafa-app`).

| Crate | Owns | Constraint |
|-------|-----|------------|
| `core` | Domain, application use cases, events, and infrastructure adapters | Headless. No egui, `wry` or GUI types. |
| `app` | eframe/egui rendering, view models, the wry webview and the composition root | Depends on `core`'s public API only. Never calls `core::infrastructure`. |

Dependency direction:

```text
app ──> core::application, core::domain
          │
core::application ──> core::domain
core::infrastructure ──> core::application, core::domain
core::domain ──> (nothing)
```

Inside `core`, the layers are modules:

| Layer | Responsibility |
|-------|----------------|
| `domain` | Entities, value objects, errors and pure rules |
| `application` | Commands, queries, use cases and domain events |
| `infrastructure` | Adapters for config, logging, i18n, HTTP transport and filesystem |

Inside `app`, `ui` holds screens and widgets, `viewmodel` holds screen state and command methods, and `webview` holds the embedded browser adapter. The composition root builds the context and starts the application.

Ports are declared by the layer that needs them, implemented by infrastructure, and injected by the composition root. The application orchestrates use cases; it does not call concrete adapters directly.

## Project structure

```text
dafa/
├── crates/
│   ├── core/
│   │   └── src/
│   └── app/
│       └── src/
├── locales/
├── docs/
└── Cargo.toml
```

Add modules under these boundaries. A new concern belongs in the layer that owns its rule, not in whichever crate happens to need it first.

## Execution flow

1. A widget raises an intent. The view model creates a `Command` value; the widget contains no business rules.
2. The dispatcher validates the command and dispatches it to its application use case.
3. The use case loads or updates domain objects, enforces invariants and calls ports.
4. Infrastructure adapters perform network, filesystem, config, logging or i18n work.
5. The use case emits domain events. The dispatcher publishes them to the GUI.
6. The view model applies events and repaints. The UI thread polls results; it never blocks on network or disk.

Reads use queries; writes use commands. The webview is a GUI adapter, not a core port: it reports links and messages to the composition root, and the application enqueues captures through a use case. Core never sees `wry`.

## Domain model

| Concept | Responsibility |
|---------|----------------|
| `Download` | Identity, source URL, destination, state, progress and last error |
| `DownloadState` | `Added`, `Queued`, `Running`, `Paused`, `Completed`, `Failed`, `Cancelled` |
| `Queue` | Ordering, concurrency limits and membership operations |

The queue owns ordering and concurrency. A download owns its state and progress. A link captured from the webview becomes a download request; it is not a separate long-lived domain entity.

```text
Added -> Running (start) or Paused, or Queued when the start waits
Queued -> Running -> Completed
Added/Queued/Running -> Paused -> Running
Running/Paused -> Failed
Failed -> Queued (retry) or Cancelled
Added/Queued/Running/Paused/Failed -> Cancelled
```

`Completed` and `Cancelled` are terminal. Remove is a queue operation, not a state. Progress is monotonic within a run and bounded by the total size. `Added` is the initial state of a download registered without starting: the scheduler ignores it until an explicit start or resume, the saved file records it as `added`, and a restart restores it as `added`. `Queued` is runtime-only: the saved file records it as `Paused`, and a restart restores it as `Paused`.

Domain events include `DownloadQueued`, `DownloadStarted`, `DownloadProgress`, `DownloadPaused`, `DownloadResumed`, `DownloadCompleted`, `DownloadFailed`, `DownloadCancelled` and `QueueChanged`. Progress is coalesced before it reaches the UI; the UI does not need every transport chunk.

## Ports and adapters

| Port | Adapter | Responsibility |
|------|---------|----------------|
| `DownloadTransport` | HTTP transport adapter | Range requests, segment transfers, resume, cancellation and progress |
| `DownloadStorage` | Filesystem adapter | Temporary files and their sidecars, byte writes, resume offsets, resume validators, segment-progress manifests, atomic publication and deletion |
| `ConfigRepository` | JSON config adapter | Load, validate, migrate and atomically save configuration |
| `DownloadRepository` | JSON download adapter | Load and atomically save the download list, kept apart from the configuration |
| `Logger` | Logging adapter | Structured logs, rotation and redaction |
| `TranslationProvider` | Catalog adapter | Key lookup with English fallback |
| `Clock` | System clock adapter | Timestamps for events and logs |
| `IdGenerator` | ID adapter | Download and queue identifiers |
| `FileOpener` | System opener adapter | Opens a finished download with the platform's associated program |

The webview is intentionally absent from this table. It lives in `app`; the composition root bridges its messages into application commands and events.

A new transport or storage backend implements the existing port. Change the domain only when the domain concept, invariant or port itself changes.

## Configuration

`AppPaths` resolves the per-user locations. Code contains no path literals.

| Data | Windows | Linux |
|------|---------|-------|
| Config | `%LOCALAPPDATA%\DAFA\config.json` | `$XDG_CONFIG_HOME/dafa/config.json` (default `~/.config/dafa/config.json`) |
| Logs | `%LOCALAPPDATA%\DAFA\logs\` | `$XDG_STATE_HOME/dafa/logs/` (default `~/.local/state/dafa/logs/`) |
| Download list | `%LOCALAPPDATA%\DAFA\downloads.json` | `$XDG_STATE_HOME/dafa/downloads.json` (default `~/.local/state/dafa/downloads.json`) |
| Downloads | `%USERPROFILE%\Downloads` | `~/Downloads` |

Initial config schema:

| Field | Type | Default | Purpose |
|-------|------|---------|---------|
| `locale` | string | `en` | Interface language |
| `theme` | `system` \| `light` \| `dark` | `system` | Colour theme |
| `max_concurrent_downloads` | positive integer | `2` | Global download limit |
| `segment_count` | positive integer | `4` | Segments per download |
| `webview_enabled` | boolean | `true` | Embedded browser visibility |
| `download_speed_limit` | non-negative integer (0 = `MAX`/unlimited) | `0` | Global shared bandwidth cap; one of the fixed preset steps |
| `log_level` | `error` \| `warn` \| `info` \| `debug` \| `trace` | `info` | Minimum log level |

The config adapter owns defaults, validation and migration. A missing file is created with defaults. A malformed file is renamed to `config.json.bak`, falls back to defaults, logs a warning and informs the user. An invalid known field falls back to that field's default; unknown fields are ignored. Unsupported versions are treated as malformed. Saves are atomic: write a temporary file in the same directory, flush it, then rename it into place. The initial log level is read from configuration before the logger starts; later changes update the running logger.

The transport may reduce `segment_count` when the server does not support ranges. Each segment runs as an async task on the runtime the transport owns, and that runtime is an infrastructure detail: every port method stays synchronous and enters the runtime once. Concurrent transfers share the runtime's worker threads, so the segment count is no longer a thread count. Progress reaches the caller at most once per second, so a burst of segment chunks cannot drive a repaint per chunk.

Partial files use one file per layout and the two never share a path. The single-stream transport appends to a `.part` file. A resume stores the server's strong `ETag`, or `Last-Modified` when no strong ETag exists, in a sidecar beside it. The next request sends it as `If-Range`, verifies that a partial response starts at the saved offset and rejects a changed validator. A `416` response whose `Content-Range` total equals the appended length means the file is already complete, so the transport publishes it instead of deleting it.

A parallel transfer writes a preallocated `.pdl` file and keeps its per-segment progress in a `.segments.json` manifest. A `.pdl` file already has its full size before any byte arrives, so its length never counts as downloaded bytes. Storage owns both sidecars: reset, discard and publication delete them with the rest of the partial state. Only the parallel transport reads the `.pdl` length and the manifest, and it resumes them only when the file still exists at the recorded total size and every segment fits the current layout. When a `.pdl` file or a manifest exists, the append length reports zero: the single-stream transport therefore starts over instead of resuming a file it did not write. Publication removes the partial of the other layout. A parallel transfer falls back to one stream only when the server refuses or mis-serves byte ranges: a `200`, a mismatched `Content-Range` or a `4xx` on a ranged request other than `408` and `429`. Any other failure keeps the partial file and the manifest, so the next attempt resumes the same parallel session.

A `429` is about pace, not about the parts: the transport holds every segment back, honouring `Retry-After` in whole seconds when the server sends it, then retries the same ranges. A `408` is treated as a refused request and retried the same way. Only when the retry budget is spent does the transfer fail, with a rate-limit error the UI can show, and the manifest still resumes later.

The global speed cap is a shared token bucket, not a per-transfer throttle. Every active transfer registers with the bandwidth coordinator and receives an equal share of the configured cap; the share is recomputed whenever a transfer starts, pauses, finishes or is cancelled, so a freed slot immediately raises the remaining downloads' shares. Queued and paused transfers hold no share. The settings slider previews the new cap on running transfers and persists it only when the user saves.

## Download list persistence

The download list lives in its own `downloads.json`, never in the configuration file. The service saves the list after every lifecycle change: queue, start, pause, resume, failure, completion, cancellation and removal. Saves are atomic, following the same temporary-file-and-rename rule as configuration.

On startup the list is restored in queue order. A download saved while running or queued is restored as paused, because no transfer or queue membership survives the process; the user resumes it explicitly. Startup restores the saved progress without touching disk. When a transfer begins from a start or resume request, the service reads the append partial file and replaces the saved progress with its real length, so a deleted partial file resets the progress and the transfer starts from zero. A preallocated `.pdl` file contributes no progress: its length is not downloaded bytes. The waiting list is not persisted, so after a restart a queued or paused download waits for a new start or resume request. A malformed or unsupported file is renamed to `downloads.json.bak`, logged as a warning and the application starts with an empty list. A file that parses keeps every valid record; an unreadable record is skipped with a warning.

## Logging

Logs go under the logs directory. The logger writes daily and retains a bounded number of files; the oldest are deleted at startup. Entries include timestamp, level, event or context, a stable download ID where one exists, and a message. Record download start, progress, pause, resume, completion, failure and cancellation, plus config and webview lifecycle problems.

Never log secrets, credentials or a full URL with a query string. Log a redacted URL or the download ID instead. If a log file cannot be written, the application keeps working. Log messages are for developers and are not translated.

## i18n

- English is the only shipped language and the fixed fallback. The catalog is `locales/en.json`, embedded at build time; no catalog is read from disk at runtime.
- Additional languages can be added as catalog files. A key missing from the selected language resolves in English. Lookup never falls back to the OS locale or another language.
- Date and time formatting follow the selected language, not the OS locale.
- All user-visible text comes from the catalog. See [AGENTS.md](../AGENTS.md) rule 8.

## Concurrency and lifecycle

The egui thread owns UI state. The webview owns its platform UI-thread lifecycle and communicates only by messages. Download and filesystem work runs on background workers; results cross back through channels or messages. Only the UI thread touches egui state.

The view model sends every command to one ordered worker, so feedback arrives in intent order. Consecutive speed-limit previews collapse to the newest value before they run. Start, resume, retry and queue-and-start commands enqueue their transfer and return immediately; the transfer itself runs on its own worker, so a long download never delays a toast or another command.

Speed-limit previews are applied in request order: each preview takes a sequence number when it starts and only a newer request may replace it. A preview updates only the speed field, so it cannot overwrite a concurrent configuration save.

Segment transfers are bounded by both `segment_count` and the global download limit. The storage adapter coordinates byte writes so segments do not corrupt the destination. Cancellation is cooperative: workers stop at checkpoints, and the use case decides whether partial data is kept for resume or removed. Shutdown stops new work, waits for or cancels active work, flushes logs and saves configuration atomically.

When the download limit is reached, a start or resume request does not fail. The download joins a first-in, first-out waiting list in request order, and the service starts the next waiting download as soon as an active transfer ends. A raised limit also pumps the waiting list immediately, and the released downloads run on their own workers instead of blocking the settings call. Only an explicit start or resume joins this list, so a download added without starting stays queued until the user starts it.

There is no global mutable state. The composition root owns the object graph and injects it.

## Errors

Errors are typed at module boundaries. The concrete ban on panics and unwraps outside tests is in [AGENTS.md](../AGENTS.md) rule 6. This section defines the categories:

| Category | Examples | Handling |
|----------|----------|----------|
| Domain | Invalid transition, invalid progress, invalid queue operation | Reject the command; no partial state change |
| Application | Queue limit, unsupported transfer, retry exhausted | Return a typed use-case error; update domain state first |
| Infrastructure | Transport failure, filesystem failure, config read/write failure | Adapt to a typed error; preserve retry where safe |

Cancellation is not a failure. The application maps infrastructure errors to user-facing categories; the mapping policy is here, and the presentation is in [UI Design](ui-design.md). Error logs include the download ID and actionable context, never secrets or full query strings.

## Extensibility

- **New protocol or transport:** implement `DownloadTransport`. Add a domain port or variant only when the protocol introduces a new concept.
- **New storage backend:** implement `DownloadStorage`.
- **New screen:** add a GUI screen, view model and commands. Add a core use case only when a new rule or workflow needs it.
- **New language:** add a catalog file. No code change.
- **New platform:** add an adapter behind an existing port. Core should not change.

Domain changes are limited to concepts, invariants or ports. UI changes stay in `app` unless they expose a new command.

## Related documents

- Rules: [AGENTS.md](../AGENTS.md)
- Interface behavior: [UI Design](ui-design.md)
- Implementation status: [status.md](status.md)
