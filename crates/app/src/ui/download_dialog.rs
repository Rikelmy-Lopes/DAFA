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
    /// URL field label.
    pub url: String,
    /// Copy button label.
    pub copy: String,
    /// File name field label.
    pub file_name: String,
    /// File extension field label.
    pub extension: String,
    /// Size field label.
    pub size: String,
    /// Fallback when the size is unknown.
    pub size_unknown: String,
    /// Text shown while the source metadata is still being resolved.
    pub loading: String,
    /// Destination field label.
    pub location: String,
    /// Folder picker button label.
    pub change_folder: String,
    /// Start download button label.
    pub start: String,
    /// Add to queue without starting button label.
    pub add: String,
    /// Dismiss button label.
    pub cancel: String,
}

/// What the user chose in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAction {
    /// The dialog is still open.
    None,
    /// The user confirmed the shown metadata and wants to start immediately.
    Start,
    /// The user wants to add to queue without starting.
    Add,
    /// The user wants to choose a different destination folder.
    PickFolder,
    /// The user discarded the download.
    Cancel,
}

/// Renders the dialog content into the given `Ui` and returns the user's decision.
pub fn show(
    ui: &mut egui::Ui,
    prompt: &mut DownloadPrompt,
    labels: &DialogLabels,
    theme: &Theme,
    focus: bool,
) -> DialogAction {
    let mut action = DialogAction::None;
    let resolving = prompt.is_resolving();
    egui::Frame::new()
        .fill(theme.palette.surface)
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            field_label(ui, &labels.url, theme);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(&labels.copy).clicked() {
                        ui.ctx().copy_text(prompt.url.clone());
                    }
                    let mut url = prompt.url.clone();
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut url).desired_width(f32::INFINITY),
                    );
                });
            });
            ui.add_space(theme.spacing.xs);

            ui.horizontal(|ui| {
                let extension_width = theme.metrics.dialogs.download_extension_width;
                let name_width = (ui.available_width() - extension_width - theme.spacing.sm)
                    .max(theme.metrics.dialogs.download_name_min_width);
                ui.vertical(|ui| {
                    field_label(ui, &labels.file_name, theme);
                    let mut name = prompt.file_name.clone();
                    // While the probe is in flight the name is not final yet:
                    // it may still gain collision numbering, so edits are off.
                    let name_response = ui.add_enabled(
                        !resolving,
                        egui::TextEdit::singleline(&mut name)
                            .desired_width(name_width)
                            .hint_text(labels.file_name.clone()),
                    );
                    if focus && !resolving {
                        name_response.request_focus();
                    }
                    if name_response.changed() {
                        prompt.set_file_name(&name);
                    }
                });
                ui.add_space(theme.spacing.sm);
                ui.vertical(|ui| {
                    field_label(ui, &labels.extension, theme);
                    let mut extension = prompt.extension.clone();
                    let extension_response = ui.add_enabled(
                        !resolving,
                        egui::TextEdit::singleline(&mut extension).desired_width(extension_width),
                    );
                    if extension_response.changed() {
                        prompt.set_extension(&extension);
                    }
                });
            });
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.size, theme);
            ui.horizontal(|ui| {
                if resolving {
                    ui.spinner();
                    ui.label(RichText::new(&labels.loading).color(theme.palette.muted));
                } else {
                    ui.label(RichText::new(size_text(
                        prompt.size_bytes,
                        &labels.size_unknown,
                    )));
                }
            });
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.location, theme);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(&labels.change_folder).clicked() {
                        action = DialogAction::PickFolder;
                    }
                    let mut location = prompt.directory.display().to_string();
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut location).desired_width(f32::INFINITY),
                    );
                });
            });
            ui.add_space(theme.spacing.sm);

            ui.horizontal(|ui| {
                if ui.button(&labels.cancel).clicked() {
                    action = DialogAction::Cancel;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!resolving, crate::ui::common::primary_button(&labels.start))
                        .clicked()
                    {
                        action = DialogAction::Start;
                    }
                    ui.add_space(theme.spacing.xs);
                    if ui
                        .add_enabled(!resolving, egui::Button::new(&labels.add))
                        .clicked()
                    {
                        action = DialogAction::Add;
                    }
                });
            });
        });

    action
}

fn field_label(ui: &mut egui::Ui, text: &str, theme: &Theme) {
    ui.label(RichText::new(text).small().color(theme.palette.muted));
}

/// Renders a byte count, or the fallback when the size is unknown.
pub fn size_text(size_bytes: Option<u64>, unknown: &str) -> String {
    size_bytes
        .map(dafa_core::format_size)
        .unwrap_or_else(|| unknown.to_owned())
}
