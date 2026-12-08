//! Embedded wry browser and its page-scan bridge.

use std::cell::Cell;
use std::sync::mpsc::Sender;

use dafa_core::{is_download_url, DiscoveredFile, FileType};
use eframe::egui;
use serde::Deserialize;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{PageLoadEvent, Rect, WebView, WebViewBuilder};

use crate::scanners;
use crate::viewmodel::BrowserMessage;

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
    visible: Cell<bool>,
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
        let bounds = bounds(rect, scale);
        let builder = WebViewBuilder::new()
            .with_url(initial_url)
            .with_bounds(bounds)
            .with_focused(false)
            .with_initialization_script(scanners::initialization_script())
            .with_ipc_handler(move |request| {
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
                    let _ = navigation_messages.send(BrowserMessage::DownloadRequested(url));
                    return false;
                }
                true
            })
            .with_download_started_handler(move |url, _destination| {
                let _ = download_messages.send(BrowserMessage::DownloadRequested(url));
                false
            })
            .with_on_page_load_handler(move |event, url| {
                if matches!(event, PageLoadEvent::Finished) {
                    let _ = messages.send(BrowserMessage::Loaded(url));
                }
            });
        let view = builder
            .build_as_child(frame)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            view,
            last_bounds: Cell::new(Some(bounds)),
            visible: Cell::new(true),
        })
    }

    /// Repositions the webview only when the rectangle changed.
    pub fn set_bounds(&self, rect: egui::Rect, scale: f32) -> Result<(), String> {
        let bounds = bounds(rect, scale);
        if self.last_bounds.get() == Some(bounds) {
            return Ok(());
        }
        self.view
            .set_bounds(bounds)
            .map_err(|error| error.to_string())?;
        self.last_bounds.set(Some(bounds));
        Ok(())
    }

    /// Shows or hides the native child window only on state changes.
    pub fn set_visible(&self, visible: bool) -> Result<(), String> {
        if self.visible.get() == visible {
            return Ok(());
        }
        self.view
            .set_visible(visible)
            .map_err(|error| error.to_string())?;
        self.visible.set(visible);
        Ok(())
    }

    /// Hides the native child window so the egui surface shows through.
    pub fn hide(&self) -> Result<(), String> {
        self.set_visible(false)?;
        self.last_bounds.set(None);
        Ok(())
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
