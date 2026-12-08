# UI Design

Interface principles for the egui front end. Every screen in the app crate follows this document. When a screen needs to break a rule, record the reason in a comment on that screen.

## Principles

1. **The browser is part of the window.** Browse, capture and queue without losing context.
2. **One primary action per screen.** Competing click targets are a bug.
3. **Progress is always visible.** Queue state is reachable from every screen.
4. **Fast feedback.** Any network action shows a pending state before the result arrives.

## Screens

- **Browser** — navigation controls, URL input and link capture for the download queue.
- **Downloads** — the queue, each download's state and the actions available on it.
- **Settings** — user preferences, with save as the only primary action.

Each screen owns one purpose and does not embed another screen's business rules.

## Embedded browser

- **Any URL loads.** The embedded webview navigates to any URL the user enters. No allowlist blocks navigation.
- **Capture follows page load.** When navigation finishes, the app scans the loaded page for file links and offers them to the download queue.
- **Images first.** The scan detects image files only. Wider file types arrive later as a documented extension, not as behaviour the browser screen assumes.

Scan results are proposals, never automatic downloads. The user chooses which links to queue.

## Visual language

- **Semantic colours only.** Screens consume named roles from the theme (`accent`, `success`, `warning`, `danger`, `surface`, `text`). No screen defines a colour, and no palette value appears in widget code.
- **Light and dark palettes.** The theme module provides both and follows the system preference by default.
- **Theme-owned scales.** Spacing, typography, corners and borders come from named theme scales. Widgets do not hardcode visual values.
- **Consistent icons.** Every icon has a tooltip built from the catalog.

## States

Every screen accounts for loading, empty, error, partial and success. Empty and error states offer a next action; loading never leaves a blank region. Success feedback is transient.

## Interaction

- Row selection and activation are separate actions.
- Destructive actions require confirmation; the confirm button names the action.
- Recoverable errors appear as a transient message plus a log entry. Blocking errors use a modal.

## Accessibility

- Text and controls meet contrast requirements in both themes.
- Every interactive element is reachable and usable without a mouse, with a visible focus state.
- Animated progress respects the OS reduced-motion setting.

## Language and formatting

Language and catalog behavior is documented in [Architecture](architecture.md). Formatting lives in one place. Layout tolerates longer strings: no fixed-width labels around button text, no truncation of action names.
