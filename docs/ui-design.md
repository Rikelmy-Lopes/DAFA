# UI Design

Interface principles for the egui front end. Every screen in the app crate follows this document. When a screen needs to break a rule, record the reason in a comment on that screen.

## Principles

1. **The browser is part of the window.** Browse, capture and queue without losing context.
2. **One primary action per screen.** Competing click targets are a bug.
3. **Progress is always visible.** Queue state is reachable from every screen.
4. **Fast feedback.** Any network action shows a pending state before the result arrives.

## Screens

- **Downloads** — the queue, each download's state, the actions available on it and manual entry. Active on startup.
- **Browser** — icon navigation controls, a URL field that fills the toolbar, and link capture for the download queue.
- **Settings** — user preferences, with save as the only primary action. The download speed limit is a discrete slider over fixed presets from `128 KB/s` to `100 MB/s` plus `MAX` (unlimited), defaults to `MAX`, and caps all active downloads as one shared total; changes preview on running transfers immediately, and Save persists them.

The top tabs follow Downloads → Browser → Settings.

The top tab already names the screen; a screen never repeats its own title as a heading.

Each screen owns one purpose and does not embed another screen's business rules.

## Manual downloads

The Downloads tab shows an Add download button in the top right corner, in the empty state and above the queue. The empty state offers no browser shortcut.

Each queue row is one line of aligned columns: file name, progress, speed, elapsed time, state and actions. The speed column shows the transfer rate over the last second and shows `0 B/s` when a download is not running. A waiting download shows the state `Queue` and offers Pause, not Start; pausing it drops it from the queue and leaves it paused. Queue membership exists only while the program runs. Columns fill the window width; long file names and errors truncate instead of wrapping. Double-clicking a completed row opens its file with the operating system's default program.

The button opens a URL dialog with a URL field, an OK button and a Cancel button. Cancel closes the dialog without proceeding.

OK validates the entered URL and inspects its source metadata: file name, extension and size when the server reports them. Inspection runs in the background and the dialog shows a pending state until it finishes. A URL that fails validation shows an error and keeps the dialog open; metadata that the server does not report stays unknown.

When inspection finishes, the URL dialog closes and the download confirmation dialog opens pre-filled with the inspected link, file name, extension, size and destination folder. The confirmation dialog keeps the behaviour described under [Embedded browser](#embedded-browser): its folder stays read-only and changes only through the native folder picker, and Start, Add and Cancel work as before.

## Embedded browser

- **Starts on Google.** The webview initialises at `https://www.google.com`.
- **Any URL loads.** The embedded webview navigates to any URL the user enters. No allowlist blocks navigation.
- **Loading is visible.** The Browser tab shows a loading spinner while the page loads and hides it when loading finishes.
- **Capture follows page load.** When navigation finishes, the app scans the loaded page for file links and offers them to the download queue.
- **Scanners are modular.** Each file type has its own page scanner behind one shared contract. Images ship first; videos, audio, documents and compressed files plug in without changing existing scanners.
- **Filter by type.** The scan dialog has a filter control with one checkbox per file type plus an All option. All checkboxes stay in sync with the current selection. Only types with an implemented scanner produce results; the remaining types are marked as coming soon.
- **Results live behind one button.** The browser shows a single scan-results button. Clicking it opens a modal that lists every discovered file with its type, its shortened URL and a download button.

Scan results are proposals, never automatic downloads. The user chooses which links to queue.

The Download action opens the download confirmation dialog pre-filled with the selected file: its source URL, its stem and extension, and the current download folder. The folder stays read-only and changes only through the native folder picker. The dialog offers Start, Add and Cancel. Start adds the file and starts it when the queue is not full; otherwise the file stays queued. Add queues the file without starting it. Both close the dialog and the scan dialog; Cancel closes the download dialog without adding anything.

The modal keeps long links out of the way: each URL is shortened in the middle and never wraps, so the list stays readable. The full URL appears in a tooltip and is used verbatim when the user downloads.

## Visual language

- **Semantic colours only.** Screens consume named roles from the theme (`accent`, `success`, `warning`, `danger`, `surface`, `text`). No screen defines a colour, and no palette value appears in widget code.
- **Light and dark palettes.** The theme module provides both and follows the system preference by default. Both themes carry the same roles, so a screen never branches on light or dark.
- **One source for design tokens.** The theme module is the only place that defines colours, sizes, spacing, typography, corner radii and borders. Every screen and widget consumes these named tokens; no literal visual value appears anywhere else.
- **Change once, apply everywhere.** Editing a token updates every screen that uses it. No screen keeps a private copy of a colour, size or spacing value.
- **Theme-owned scales.** Spacing, typography, corners and borders come from named theme scales. Widgets do not hardcode visual values.
- **Modern appearance.** The interface looks current: flat surfaces, restrained depth and a clean type hierarchy. No widget falls back to default egui styling.
- **Aligned components.** Widgets align to the theme grid, share consistent edges and gaps, and line up along common rows and columns. No screen ships with misaligned or drifting controls.
- **Consistent icons.** Every icon has a tooltip built from the catalog.

### Palettes

| Role | Light | Dark | Used for |
|------|-------|------|----------|
| `accent` | `#2563EB` | `#60A5FA` | Primary action, focus ring, selection |
| `success` | `#15803D` | `#4ADE80` | Completed downloads, positive status |
| `warning` | `#B45309` | `#FBBF24` | Paused, degraded state |
| `danger` | `#B91C1C` | `#F87171` | Failed downloads, destructive actions |
| `surface` | `#FFFFFF` | `#1E1E22` | Panels, rows, inputs |
| `text` | `#111827` | `#F3F4F6` | Primary text |

The window background is `#F5F6F8` in light and `#141416` in dark; muted text is `#6B7280` in light and `#A1A1AA` in dark; borders and dividers are `#D1D5DB` in light and `#3F3F46` in dark. These values live in the theme module only.

Theme selection uses the configured `theme` value (`system`, `light` or `dark`), follows the system preference while set to `system`, and switches live without a restart.

## States

Every screen accounts for loading, empty, error, partial and success. Empty and error states offer a next action; loading never leaves a blank region. Success feedback is transient.

## Interaction

- Row selection and activation are separate actions.
- A download never overwrites an existing file; when the name is taken, the queue saves a numbered copy.
- Destructive actions require confirmation; the confirm button names the action.
- Recoverable errors appear as a transient message plus a log entry. Blocking errors use a modal.

## Accessibility

- Text and controls meet contrast requirements in both themes.
- Every interactive element is reachable and usable without a mouse, with a visible focus state.
- Animated progress respects the OS reduced-motion setting.

## Language and formatting

Language and catalog behavior is documented in [Architecture](architecture.md). Formatting lives in one place. Layout tolerates longer strings: no fixed-width labels around button text, no truncation of action names.
