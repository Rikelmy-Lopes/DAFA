//! Shared widget helpers built from theme tokens.

use dafa_core::DownloadState;
use eframe::egui::{self, Button, Color32, RichText};

use crate::theme::Theme;

/// Catalog key for a download state.
pub fn state_key(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Queued => "downloads.state.queued",
        DownloadState::Running => "downloads.state.running",
        DownloadState::Paused => "downloads.state.paused",
        DownloadState::Completed => "downloads.state.completed",
        DownloadState::Failed => "downloads.state.failed",
        DownloadState::Cancelled => "downloads.state.cancelled",
    }
}

/// Semantic colour for a download state.
pub fn state_color(state: DownloadState, theme: &Theme) -> Color32 {
    match state {
        DownloadState::Completed => theme.palette.success,
        DownloadState::Paused => theme.palette.warning,
        DownloadState::Failed => theme.palette.danger,
        DownloadState::Running => theme.palette.accent,
        DownloadState::Queued | DownloadState::Cancelled => theme.palette.muted,
    }
}

/// Primary action button.
pub fn primary_button(text: impl Into<String>) -> Button<'static> {
    Button::new(RichText::new(text.into()).strong())
}

/// Draws a section heading.
pub fn heading(ui: &mut egui::Ui, text: &str, theme: &Theme) {
    ui.add(egui::Label::new(
        RichText::new(text).size(theme.typography.title).strong(),
    ));
}

/// Paints a modal backdrop behind a dialog.
pub fn paint_backdrop(ui: &mut egui::Ui, rect: egui::Rect, theme: &Theme) {
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(theme.shape.corner),
        theme.palette.surface,
    );
}
