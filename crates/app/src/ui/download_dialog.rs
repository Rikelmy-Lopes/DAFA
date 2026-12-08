//! Reusable download confirmation dialog.
//!
//! Callers build a [`DownloadPrompt`] and render it with [`show`]. The dialog
//! edits the prompt in place and reports the user's decision. It has no
//! knowledge of the browser, the queue or the page scanner.

use eframe::egui::{self, RichText};

use crate::download_prompt::DownloadPrompt;
use crate::theme::Theme;

/// Translated text used by the dialog, supplied by the caller.
pub struct DialogLabels {
    /// Window title.
    pub title: String,
    /// File name field label.
    pub file_name: String,
    /// URL field label.
    pub url: String,
    /// Size field label.
    pub size: String,
    /// Fallback when the size is unknown.
    pub size_unknown: String,
    /// Destination field label.
    pub location: String,
    /// Confirm button label.
    pub start: String,
    /// Dismiss button label.
    pub cancel: String,
}

/// What the user chose in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAction {
    /// The dialog is still open.
    None,
    /// The user confirmed the shown metadata.
    Start(DownloadPrompt),
    /// The user discarded the download.
    Cancel,
}

/// Renders the dialog and returns the user's decision.
pub fn show(
    context: &egui::Context,
    prompt: &mut DownloadPrompt,
    labels: &DialogLabels,
    theme: &Theme,
) -> DialogAction {
    let mut action = DialogAction::None;
    let mut first_response: Option<egui::Response> = None;
    egui::Window::new(&labels.title)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .default_width(560.0)
        .show(context, |ui| {
            field_label(ui, &labels.file_name, theme);
            let mut name = prompt.file_name.clone();
            let name_response = ui.add(
                egui::TextEdit::singleline(&mut name)
                    .desired_width(f32::INFINITY)
                    .hint_text(labels.file_name.clone()),
            );
            let name_changed = name_response.changed();
            if first_response.is_none() {
                first_response = Some(name_response);
            }
            if name_changed {
                prompt.set_file_name(&name);
            }
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.url, theme);
            ui.add(
                egui::Label::new(
                    RichText::new(&prompt.url)
                        .monospace()
                        .color(theme.palette.muted),
                )
                .truncate(),
            )
            .on_hover_text(&prompt.url);
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.size, theme);
            ui.label(RichText::new(size_text(
                prompt.size_bytes,
                &labels.size_unknown,
            )));
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.location, theme);
            let mut location = prompt.destination.display().to_string();
            let loc_response =
                ui.add(egui::TextEdit::singleline(&mut location).desired_width(f32::INFINITY));
            let loc_changed = loc_response.changed();
            if first_response.is_none() {
                first_response = Some(loc_response);
            }
            if loc_changed {
                prompt.set_destination(&location);
            }
            ui.add_space(theme.spacing.sm);

            ui.horizontal(|ui| {
                if ui.button(&labels.cancel).clicked() {
                    action = DialogAction::Cancel;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(crate::ui::common::primary_button(&labels.start))
                        .clicked()
                    {
                        action = DialogAction::Start(prompt.clone());
                    }
                });
            });
        });

    // Request focus on the first text edit after the window is shown
    if let Some(r) = first_response {
        r.request_focus();
    }

    action
}

fn field_label(ui: &mut egui::Ui, text: &str, theme: &Theme) {
    ui.label(RichText::new(text).small().color(theme.palette.muted));
}

/// Renders a byte count, or the fallback when the size is unknown.
pub fn size_text(size_bytes: Option<u64>, unknown: &str) -> String {
    let Some(bytes) = size_bytes else {
        return unknown.to_owned();
    };
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
