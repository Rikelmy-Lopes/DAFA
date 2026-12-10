//! Embedded wry browser and its page-scan bridge.

use std::cell::Cell;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use dafa_core::{is_download_url, redact_url, DiscoveredFile, FileType};
use eframe::egui;
use serde::Deserialize;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{PageLoadEvent, Rect, WebView, WebViewBuilder};

use crate::scanners;
use crate::viewmodel::BrowserMessage;

/// Horizontal offset that keeps a collapsed webview outside the parent client area.
const HIDDEN_X: i32 = -100_000;

#[derive(Debug, Deserialize)]
struct ScannedItem {
    #[serde(rename = "type")]
    file_type: String,
    url: String,
}

#[derive(Debug, Deserialize)]
struct DownloadRequest {
    url: String,
}

/// One native child webview owned by the UI thread.
pub struct BrowserWebView {
    view: WebView,
    last_bounds: Cell<Option<Rect>>,
    on_screen: Cell<bool>,
}

impl BrowserWebView {
    /// Creates the child webview over the given egui rectangle.
    pub fn create(
        frame: &eframe::Frame,
        rect: egui::Rect,
        scale: f32,
        initial_url: &str,
        messages: Sender<BrowserMessage>,
    ) -> Result<Self, String> {
        let ipc_messages = messages.clone();
        let navigation_messages = messages.clone();
        let download_messages = messages.clone();
        // URL of the page the application last reported as loaded. IPC from any
        // other page is dropped, so a page cannot inject scans or downloads.
        let loaded_url = Arc::new(Mutex::new(None::<String>));
        let ipc_loaded_url = loaded_url.clone();
        let page_loaded_url = loaded_url.clone();
        let bounds = bounds(rect, scale);
        let builder = WebViewBuilder::new()
            .with_url(initial_url)
            .with_bounds(bounds)
            .with_focused(false)
            .with_initialization_script(scanners::initialization_script())
            .with_ipc_handler(move |request| {
                let sender = request.uri().to_string();
                let loaded = ipc_loaded_url
                    .lock()
                    .map(|url| url.clone())
                    .unwrap_or_else(|poison| poison.into_inner().clone());
                if !is_from_loaded_page(&sender, loaded.as_deref()) {
                    tracing::warn!(
                        sender = %redact_url(&sender),
                        "dropped ipc from an unexpected page"
                    );
                    return;
                }
                let body = request.body();
                if let Ok(items) = serde_json::from_str::<Vec<ScannedItem>>(body) {
                    let discovered = items
                        .into_iter()
                        .filter_map(|item| {
                            let file_type = FileType::from_key(&item.file_type)?;
                            Some(DiscoveredFile {
                                file_type,
                                url: item.url,
                            })
                        })
                        .collect();
                    let _ = ipc_messages.send(BrowserMessage::Scan(discovered));
                } else if let Ok(download) = serde_json::from_str::<DownloadRequest>(body) {
                    let _ = ipc_messages.send(BrowserMessage::DownloadRequested(download.url));
                }
            })
            .with_navigation_handler(move |url| {
                if is_download_url(&url) {
                    tracing::debug!(url = %redact_url(&url), "webview navigation requested a download");
                    let _ = navigation_messages.send(BrowserMessage::DownloadRequested(url));
                    return false;
                }
                true
            })
            .with_download_started_handler(move |url, _destination| {
                tracing::debug!(url = %redact_url(&url), "webview download started");
                let _ = download_messages.send(BrowserMessage::DownloadRequested(url));
                false
            })
            .with_on_page_load_handler(move |event, url| {
                tracing::debug!(
                    event = load_event_name(&event),
                    url = %redact_url(&url),
                    "webview page load"
                );
                if let Some(sender_url) = recorded_sender_url(&event, &url) {
                    page_loaded_url
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .replace(sender_url);
                }
                if matches!(event, PageLoadEvent::Started) {
                    let _ = messages.send(BrowserMessage::LoadStarted);
                } else if matches!(event, PageLoadEvent::Finished) {
                    let _ = messages.send(BrowserMessage::Loaded(url));
                }
            });
        let view = builder
            .build_as_child(frame)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            view,
            last_bounds: Cell::new(Some(bounds)),
            on_screen: Cell::new(true),
        })
    }

    /// Moves the webview onto the given rectangle. Returns true when it was hidden.
    ///
    /// The webview is never toggled invisible: WebView2 paints a black surface
    /// when it is hidden, which then covers the egui overlay.
    pub fn show(&self, rect: egui::Rect, scale: f32) -> Result<bool, String> {
        let was_hidden = !self.on_screen.get();
        let bounds = bounds(rect, scale);
        if was_hidden || self.last_bounds.get() != Some(bounds) {
            self.view
                .set_bounds(bounds)
                .map_err(|error| error.to_string())?;
            self.last_bounds.set(Some(bounds));
        }
        self.on_screen.set(true);
        Ok(was_hidden)
    }

    /// Parks the webview outside the parent client area. Returns true when moved.
    pub fn hide(&self) -> Result<bool, String> {
        if !self.on_screen.get() {
            return Ok(false);
        }
        let current = self
            .last_bounds
            .get()
            .or_else(|| self.view.bounds().ok())
            .unwrap_or_default();
        self.on_screen.set(false);
        self.last_bounds.set(None);
        self.view
            .set_bounds(offscreen_bounds(current))
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Re-runs the page scan on demand, for pages that lazy-load files.
    pub fn rescan(&self, types: &[String]) -> Result<(), String> {
        let list = types
            .iter()
            .map(|file_type| format!("\"{file_type}\""))
            .collect::<Vec<_>>()
            .join(",");
        self.view
            .evaluate_script(&format!(
                "window.__dafaScan && window.__dafaScan([{list}]);"
            ))
            .map_err(|error| error.to_string())
    }

    /// Returns keyboard focus to the egui parent window.
    pub fn focus_parent(&self) {
        let _ = self.view.focus_parent();
    }

    /// Loads an address.
    pub fn navigate(&self, url: &str) -> Result<(), String> {
        self.view.load_url(url).map_err(|error| error.to_string())
    }

    /// Navigates back in history.
    pub fn back(&self) -> Result<(), String> {
        self.view
            .evaluate_script("history.back();")
            .map_err(|error| error.to_string())
    }

    /// Navigates forward in history.
    pub fn forward(&self) -> Result<(), String> {
        self.view
            .evaluate_script("history.forward();")
            .map_err(|error| error.to_string())
    }

    /// Reloads the current page.
    pub fn reload(&self) -> Result<(), String> {
        self.view
            .evaluate_script("location.reload();")
            .map_err(|error| error.to_string())
    }
}

/// Returns a stable log label for a page-load event.
fn load_event_name(event: &PageLoadEvent) -> &'static str {
    match event {
        PageLoadEvent::Started => "started",
        PageLoadEvent::Finished => "finished",
    }
}

/// Returns the sender URL that IPC must match after a page-load event.
///
/// The navigation URL is recorded when the load starts, not only when it
/// finishes. The page's `load` event can post its automatic scan before the
/// `Finished` callback runs, so waiting for `Finished` would drop that scan for
/// the first load and for every later navigation.
fn recorded_sender_url(event: &PageLoadEvent, url: &str) -> Option<String> {
    match event {
        PageLoadEvent::Started | PageLoadEvent::Finished => Some(url.to_owned()),
    }
}

/// Returns true when the IPC sender is the page the application last loaded.
///
/// The fragment is ignored: an anchor jump keeps the same document.
fn is_from_loaded_page(sender: &str, loaded: Option<&str>) -> bool {
    loaded.is_some_and(|loaded| without_fragment(loaded) == without_fragment(sender))
}

fn without_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn bounds(rect: egui::Rect, scale: f32) -> Rect {
    let x = (rect.min.x * scale).round() as i32;
    let y = (rect.min.y * scale).round() as i32;
    let width = (rect.width() * scale).round().max(1.0) as u32;
    let height = (rect.height() * scale).round().max(1.0) as u32;
    Rect {
        position: PhysicalPosition::new(x, y).into(),
        size: PhysicalSize::new(width, height).into(),
    }
}

/// Keeps the original size so the page does not reflow, but parks it off-screen.
fn offscreen_bounds(bounds: Rect) -> Rect {
    Rect {
        position: PhysicalPosition::new(HIDDEN_X, 0).into(),
        size: bounds.size,
    }
}

#[cfg(test)]
mod tests {
    use wry::dpi::{PhysicalSize, Position, Size};

    use super::*;

    fn physical_rect(width: u32, height: u32) -> Rect {
        Rect {
            position: PhysicalPosition::new(40, 60).into(),
            size: PhysicalSize::new(width, height).into(),
        }
    }

    #[test]
    fn page_load_events_have_stable_log_labels() {
        assert_eq!(load_event_name(&PageLoadEvent::Started), "started");
        assert_eq!(load_event_name(&PageLoadEvent::Finished), "finished");
    }

    #[test]
    fn offscreen_bounds_move_the_window_outside_the_client_area() {
        let hidden = offscreen_bounds(physical_rect(640, 480));

        match hidden.position {
            Position::Physical(position) => assert!(position.x < 0),
            Position::Logical(_) => panic!("expected physical position"),
        }
    }

    #[test]
    fn offscreen_bounds_keep_the_size_to_avoid_a_page_reflow() {
        let bounds = physical_rect(640, 480);
        let hidden = offscreen_bounds(bounds);

        assert_eq!(hidden.size, Size::Physical(PhysicalSize::new(640, 480)));
        assert_eq!(bounds.size, hidden.size);
    }

    #[test]
    fn ipc_from_the_loaded_page_is_accepted() {
        assert!(is_from_loaded_page(
            "https://example.test/page",
            Some("https://example.test/page")
        ));
    }

    #[test]
    fn ipc_from_a_different_page_is_dropped() {
        assert!(!is_from_loaded_page(
            "https://evil.test/page",
            Some("https://example.test/page")
        ));
    }

    #[test]
    fn ipc_before_any_page_load_is_dropped() {
        assert!(!is_from_loaded_page("https://example.test/page", None));
    }

    #[test]
    fn scan_posted_during_load_is_accepted() {
        let recorded = recorded_sender_url(&PageLoadEvent::Started, "https://example.test/page");

        assert!(is_from_loaded_page(
            "https://example.test/page",
            recorded.as_deref()
        ));
    }

    #[test]
    fn finished_load_records_the_final_url() {
        let recorded = recorded_sender_url(&PageLoadEvent::Finished, "https://example.test/page");

        assert_eq!(recorded.as_deref(), Some("https://example.test/page"));
    }

    #[test]
    fn ipc_from_the_same_page_with_a_fragment_is_accepted() {
        assert!(is_from_loaded_page(
            "https://example.test/page#section",
            Some("https://example.test/page")
        ));
    }

    #[test]
    fn ipc_from_another_path_is_dropped() {
        assert!(!is_from_loaded_page(
            "https://example.test/other",
            Some("https://example.test/page")
        ));
    }
}
