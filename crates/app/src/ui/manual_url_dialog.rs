//! Dialog that asks for a download URL before its metadata is inspected.
//!
//! Callers own the input text and the pending flag. The dialog renders the
//! field and reports the user's decision; it does not validate or fetch.

use eframe::egui::{self, RichText};

use crate::theme::Theme;

/// Translated text used by the dialog, supplied by the caller.
pub struct ManualUrlLabels {
    /// Window title.
    pub title: String,
    /// URL field label.
    pub url: String,
    /// URL field placeholder.
    pub placeholder: String,
    /// Text shown while the URL is inspected.
    pub inspecting: String,
    /// Confirmation button label.
    pub ok: String,
    /// Dismiss button label.
    pub cancel: String,
}

/// What the user chose in the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualUrlAction {
    /// The dialog is still open.
    None,
    /// The user confirmed the entered URL.
    Ok,
    /// The user closed the dialog without proceeding.
    Cancel,
}

/// Renders the dialog content into the given `Ui` and returns the user's decision.
pub fn show(
    ui: &mut egui::Ui,
    url: &mut String,
    pending: bool,
    labels: &ManualUrlLabels,
    theme: &Theme,
    focus: bool,
) -> ManualUrlAction {
    let mut action = ManualUrlAction::None;
    egui::Frame::new()
        .fill(theme.palette.surface)
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            ui.label(
                RichText::new(&labels.url)
                    .small()
                    .color(theme.palette.muted),
            );
            let response = ui.add_enabled(
                !pending,
                egui::TextEdit::singleline(url)
                    .hint_text(&labels.placeholder)
                    .desired_width(f32::INFINITY),
            );
            if focus {
                response.request_focus();
            }
            if response.lost_focus()
                && ui.input(|input| input.key_pressed(egui::Key::Enter))
                && !pending
            {
                action = ManualUrlAction::Ok;
            }
            if pending {
                ui.add_space(theme.spacing.xs);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(&labels.inspecting).color(theme.palette.muted));
                });
            }
            ui.add_space(theme.spacing.sm);

            ui.horizontal(|ui| {
                if ui.button(&labels.cancel).clicked() {
                    action = ManualUrlAction::Cancel;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!pending, crate::ui::common::primary_button(&labels.ok))
                        .clicked()
                    {
                        action = ManualUrlAction::Ok;
                    }
                });
            });
        });

    action
}
