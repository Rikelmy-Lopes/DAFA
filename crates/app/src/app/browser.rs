//! Native webview synchronization and browser commands.

use eframe::egui;

use crate::viewmodel::{BrowserCommand, ViewModel};
use crate::webview::BrowserWebView;

/// Creates, shows, moves or hides the webview and applies pending browser commands.
pub fn sync_webview(
    view_model: &mut ViewModel,
    webview: &mut Option<BrowserWebView>,
    context: &egui::Context,
    frame: &mut eframe::Frame,
    browser_rect: Option<egui::Rect>,
) {
    let enabled = view_model.current_config().webview_enabled;

    let visible = enabled
        && view_model.screen() == crate::viewmodel::Screen::Browser
        && browser_rect.is_some()
        && !view_model.webview_failed();

    if !visible {
        let commands = view_model.take_browser_commands();
        apply_browser_commands(webview, commands, view_model);
        if let Some(webview) = webview {
            if webview.hide().unwrap_or(false) {
                context.request_repaint();
            }
        }
        if !enabled {
            *webview = None;
        }
        return;
    }

    let Some(rect) = browser_rect else {
        return;
    };
    let scale = context.pixels_per_point();
    if webview.is_none() {
        let initial = if view_model.current_url().is_empty() {
            "https://www.google.com"
        } else {
            view_model.current_url()
        };
        match BrowserWebView::create(frame, rect, scale, initial, view_model.browser_sender()) {
            Ok(created) => *webview = Some(created),
            Err(e) => {
                tracing::error!(error = %e, "Failed to create webview");
                view_model.report_webview_failure();
                return;
            }
        }
    }

    let commands = view_model.take_browser_commands();
    apply_browser_commands(webview, commands, view_model);
    if let Some(webview) = webview {
        match webview.show(rect, scale) {
            Ok(repaint) => {
                if repaint {
                    context.request_repaint();
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "Failed to show webview");
            }
        }
    }
}

/// Applies queued browser intents to the native webview.
pub fn apply_browser_commands(
    webview: &mut Option<BrowserWebView>,
    commands: Vec<BrowserCommand>,
    view_model: &mut ViewModel,
) {
    let Some(webview) = webview else {
        return;
    };
    for command in commands {
        let result = match command {
            BrowserCommand::Navigate(url) => webview.navigate(&url),
            BrowserCommand::Back => webview.back(),
            BrowserCommand::Forward => webview.forward(),
            BrowserCommand::Reload => webview.reload(),
            BrowserCommand::Rescan(types) => webview.rescan(&types),
            BrowserCommand::FocusParent => {
                webview.focus_parent();
                Ok(())
            }
        };
        if result.is_err() {
            view_model.report_navigation_failure();
        }
    }
}
