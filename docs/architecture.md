# Architecture

Structure, boundaries and storage locations. Rules for writing code live in [AGENTS.md](../AGENTS.md); do not repeat them here.

## Goals

- Download manager with an embedded browser: browse, capture and queue without leaving the app.
- Domain logic free of egui, `wry`, the filesystem and the network.
- Every user action expressed as a command.
- Configuration and logs discoverable by the user.

## Style

Command Pattern + Clean Architecture + SOLID. UI intent becomes a `Command` value, a dispatcher executes it and publishes events.

## Crate split

The workspace contains two crates: `crates/core` (`dafa-core`) and `crates/gui` (`dafa-gui`).

| Crate | Responsibility |
|-------|----------------|
| core  | Domain, application and infrastructure adapters. Headless. |
| gui   | eframe/egui rendering, view models, wry webview, composition root. Depends on `core`. |

`core` must build and test on a machine with no display.

Inside `core`, the Clean Architecture layers are modules:

| Layer            | Responsibility |
|------------------|----------------|
| `domain`         | Entities, value objects, errors, port traits, pure rules |
| `application`    | Commands, queries, use cases, events |
| `infrastructure` | Adapters for config, logging, i18n, HTTP transport and filesystem |

Inside `gui`, presentation holds screens, widgets and view models. The composition root builds the context and starts the application.

Ports are traits that the domain declares; adapters implement them; the composition root injects them.

## Storage

Three durable data locations:

| Data   | Windows                                      | Linux |
|--------|----------------------------------------------|-------|
| Config | `%LOCALAPPDATA%\DAFA\config.json` | `$XDG_CONFIG_HOME/dafa/config.json` |
| Logs   | `%LOCALAPPDATA%\DAFA\logs\`       | `$XDG_STATE_HOME/dafa/logs/` |
| Downloads | `%USERPROFILE%\Downloads`                  | `~/Downloads` |

Downloaded files go to the OS Downloads folder; `AppPaths` resolves the per-user location.

Catalogs live in the repository's `locales/` directory and are embedded in the executable at build time; they are not files on disk at runtime. A missing or malformed config falls back to defaults, logs a warning and informs the user. Config writes are atomic.

The config stores user preferences such as locale, theme, concurrency, segment count, webview toggle and log level.

## Logging

Written under the logs directory with daily rotation and a bounded number of retained files. The level comes from config, read once before the logger starts.

## i18n

- English is the only shipped language. The catalog lives in `locales/en.json` and is embedded in the executable.
- Other languages can be added later as files in `locales/`; the lookup falls back to English.
- Date and time formatting follow the selected language, not the OS locale.
- String handling follows [AGENTS.md](../AGENTS.md) rule 8.

## Concurrency

The webview engine owns its platform UI-thread lifecycle and communicates only by message passing. The non-blocking rule is [AGENTS.md](../AGENTS.md) rule 10.

## Errors

Error handling follows [AGENTS.md](../AGENTS.md) rule 6. Error presentation follows [UI Design](ui-design.md).

## Extensibility

New protocol: a new transport adapter. New screen: a screen, a view model and the commands it raises. New language: another file in `locales/`. None of these change the domain.
