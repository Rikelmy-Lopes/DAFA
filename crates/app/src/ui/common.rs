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

/// Toolbar glyphs drawn with the painter instead of a font.
#[derive(Debug, Clone, Copy)]
pub enum ToolbarIcon {
    Back,
    Forward,
    Reload,
}

/// Square toolbar button with a drawn glyph and a catalog tooltip.
pub fn toolbar_button(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    tooltip: &str,
    theme: &Theme,
) -> egui::Response {
    let side = theme.typography.title;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let corner = egui::CornerRadius::same(theme.shape.corner);
    ui.painter().rect(
        rect,
        corner,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let stroke = egui::Stroke::new(
        theme.shape.border * theme.metrics.glyphs.stroke_scale,
        visuals.fg_stroke.color,
    );
    match icon {
        ToolbarIcon::Back => paint_chevron(ui.painter(), rect.center(), theme, stroke, -1.0),
        ToolbarIcon::Forward => paint_chevron(ui.painter(), rect.center(), theme, stroke, 1.0),
        ToolbarIcon::Reload => paint_reload(ui.painter(), rect.center(), theme, stroke),
    }
    response.on_hover_text(tooltip)
}

fn paint_chevron(
    painter: &egui::Painter,
    center: egui::Pos2,
    theme: &Theme,
    stroke: egui::Stroke,
    direction: f32,
) {
    let glyphs = &theme.metrics.glyphs;
    let reach = glyphs.reach;
    let tip = center + egui::vec2(reach * direction, 0.0);
    let wing = egui::vec2(
        -reach * glyphs.chevron_wing_x * direction,
        reach * glyphs.chevron_wing_y,
    );
    painter.line_segment([tip, center + wing], stroke);
    painter.line_segment([tip, center + egui::vec2(wing.x, -wing.y)], stroke);
}

fn paint_reload(painter: &egui::Painter, center: egui::Pos2, theme: &Theme, stroke: egui::Stroke) {
    let glyphs = &theme.metrics.glyphs;
    let reach = glyphs.reach;
    let radius = reach * glyphs.reload_radius;
    painter.circle_stroke(center, radius, stroke);
    let angle = glyphs.reload_angle;
    let point = center + egui::vec2(radius * angle.cos(), radius * angle.sin());
    let tangent = egui::vec2(-angle.sin(), angle.cos());
    let normal = egui::vec2(-tangent.y, tangent.x);
    let head = reach * glyphs.reload_head;
    let tip = point + tangent * head;
    painter.line_segment([tip, point + normal * head], stroke);
    painter.line_segment([tip, point - normal * head], stroke);
}
