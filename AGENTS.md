# AGENTS.md

Instructions for AI agents and human contributors working in this repository. This file is the only home for project rules; other documents link here instead of restating them.

## What this project is

A desktop download manager written in Rust. The UI runs on `eframe` / `egui`. An embedded `wry` webview acts as the internal browser so the user can find a link and queue it. Architecture is Command Pattern + Clean Architecture + SOLID.

Read [docs/architecture.md](docs/architecture.md) and [docs/ui-design.md](docs/ui-design.md) before changing structure or UI.

## Commands

```bash
cargo build
cargo run
cargo test <filter>         # single test or module
cargo fmt --all
```

## Before finishing any task

These must pass:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

## Hard rules

1. **One responsibility per file, folder and method.** If a method needs "and" to describe it, split it.
2. **Every feature and every bug fix ships with tests.** A bug fix adds a test that fails before the fix and passes after.
3. **Tests are unit tests only.** Unit tests live in the same file as the code. Use `#[cfg(test)] mod tests`. There are no integration tests and no `tests/` directories. No test may depend on the `app` crate or require a display; every test runs headless against `core`.
4. **Two crates, nothing else.** `core` holds domain, application and infrastructure. `app` holds rendering, view models, the webview and the composition root. `app` depends on `core`; `core` never depends on `app`.
5. **Respect layer direction.** `domain` depends on nothing, `application` on `domain`, `infrastructure` on both. `app` uses only `core`'s public API, never `core::infrastructure`.
6. **Every error is handled.** `unwrap`, `expect`, `panic!`, `todo!` and `unimplemented!` are forbidden outside tests. Return typed errors (one `thiserror` enum per module boundary) and let the UI render them.
7. **No path literals.** All filesystem locations come from `AppPaths` in `core`. Only the config file and the logs live in the platform's local app-data directory (`%LOCALAPPDATA%` on Windows, the XDG directories on Linux).
8. **No user-visible string literals in widgets.** Every label, tooltip and error comes from the i18n catalog through `t("dotted.key")`. Keys are dotted and lowercase.
9. **Every command has an ID.** Each `Command` exposes a stable `id()` used for dispatch, logging and tests.
10. **The UI never blocks.** Downloads, filesystem work, locale loading and webview work run in background tasks. The egui loop only polls results and repaints.
11. **Windows and Linux are both supported.** Use platform-neutral APIs; hide OS differences behind an adapter. Test both targets.
12. **Do not edit generated output, `target/`, or lockfile by hand.**
13. **GUI testing belongs to the user.** Never test the GUI manually: do not launch the executable, click through the window, or take screenshots. The user performs all GUI verification; agents verify only through the automated checks above.
14. **Never draw an overlay over the webview.** The native child webview always paints above the egui surface, so egui cannot cover it. Render every dialog, modal or overlay that must appear over the webview in its own native viewport through `Context::show_viewport_immediate`, as `app::show_overlays` does. Do not hide, move or destroy the webview to make room for an overlay: WebView2 leaves a gray or black surface behind.

## Design principles

1. **KISS.** Prefer straightforward code over clever one-liners or deep nesting. Use early returns and guard clauses to keep control flow flat.
2. **YAGNI.** Do not build speculative abstractions or features until there is a real requirement.
3. **DRY, with judgment.** Extract genuinely shared logic, but do not force a premature abstraction on code that only looks similar today.
4. **Clarity and correctness first.** Performance is less important; cleverness is to be avoided.
5. **Comment the why, not the what.** Explain trade-offs, invariants and edge cases. Keep the comment close enough to the code to stay true.
6. **Separate the layers.** Interface, business logic and data access stay apart. See the hard rules on crates and layer direction.

## Conventions

- Rust edition 2021. `snake_case` files and modules, `PascalCase` types, `SCREAMING_SNAKE_CASE` constants.
- Prefer small structs and enums over boolean flags.
- Public items get a doc comment that states the responsibility in one sentence.
- Keep functions and types small, with one responsibility each. Keep functions short enough to read without scrolling; extract helpers instead of nesting.
- Use clear, descriptive names for variables, functions and files.
- Inject dependencies instead of constructing them inside the code. The composition root wires them; tests pass in-memory fakes.
- Logging: `tracing` only. `info` for lifecycle, `debug` for flow, `warn` for recoverable problems, `error` for failures the user must see. Never log secrets, cookies or full URLs with query strings.
- Tests: names describe behaviour, one assertion focus, Arrange / Act / Assert. Tests are fast, repeatable and deterministic: same result every run. Fake ports in memory instead of touching network or disk. Use `tempfile` for filesystem tests. Inject time and randomness. Never weaken or delete an existing test to make a change pass.

## Working on specific areas

### Adding an i18n string
1. Add the key to `locales/en.json` at the repository root.
2. Reference it as `t("your.key")` in the widget.
3. Add a test that the key resolves.

### Adding a config field
1. Add it to the config struct with `#[serde(default)]`.
2. Add the default value function.
3. Document the field in `docs/architecture.md`.
4. Add a round-trip test in the config adapter file.

### Adding a command
1. Define the struct in `core::application::commands`.
2. Implement the `Command` trait: `id()` and `execute()`.
3. Register it in the dispatcher.
4. Add unit tests in the same file.
5. Expose it through a view-model method, not directly from a widget.

## Documentation rules

- Each rule and instruction has exactly one owner: rules -> this file, structure and data locations -> [docs/architecture.md](docs/architecture.md), interface behavior -> [docs/ui-design.md](docs/ui-design.md).
- Other documents link to the owner. At most a one-line orientation summary; never restate rules, commands, checklists, examples, file listings or schema details.
- Before writing or editing any document, check whether another document already owns the content. Update the owner and adjust links instead of repeating.
- Never copy a rule or instruction into another document as a reminder, even when it looks relevant.
- When a rule changes, edit only its owner. Change links elsewhere only if their wording became stale.
- Duplicated or drifting instructions are a defect: delete the duplicate and keep the owner.

## What not to do

- Do not bypass the command layer from the UI.
- Do not put business rules in widgets or in `main.rs`.
- Do not introduce global mutable state or `lazy_static` singletons.
- Do not mix formatting changes with behavioural changes.
