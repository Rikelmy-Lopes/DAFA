//! Settings screen: preferences with save as the only primary action.

use dafa_core::{LogLevel, ThemePreference};
use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::{heading, primary_button};
use crate::viewmodel::ViewModel;

/// Renders the settings form.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    heading(ui, &view_model.t("settings.title"), theme);
    ui.add_space(theme.spacing.md);

    let language = view_model.t("settings.language");
    let english = view_model.t("settings.language.english");
    let theme_label = view_model.t("settings.theme");
    let system = view_model.t("settings.theme.system");
    let light = view_model.t("settings.theme.light");
    let dark = view_model.t("settings.theme.dark");
    let max_concurrent = view_model.t("settings.max_concurrent");
    let segments = view_model.t("settings.segments");
    let webview = view_model.t("settings.webview");
    let log_label = view_model.t("settings.log_level");
    let log_error = view_model.t("settings.log_level.error");
    let log_warn = view_model.t("settings.log_level.warn");
    let log_info = view_model.t("settings.log_level.info");
    let log_debug = view_model.t("settings.log_level.debug");
    let log_trace = view_model.t("settings.log_level.trace");
    let save = view_model.t("settings.save");

    let draft = view_model.draft_config_mut();

    egui::Grid::new("settings.form")
        .num_columns(2)
        .spacing([theme.spacing.lg, theme.spacing.md])
        .show(ui, |ui| {
            ui.label(language);
            egui::ComboBox::from_id_salt("settings.locale")
                .selected_text(&english)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut draft.locale, "en".to_owned(), english);
                });
            ui.end_row();

            ui.label(theme_label);
            ui.horizontal(|ui| {
                ui.radio_value(&mut draft.theme, ThemePreference::System, system);
                ui.radio_value(&mut draft.theme, ThemePreference::Light, light);
                ui.radio_value(&mut draft.theme, ThemePreference::Dark, dark);
            });
            ui.end_row();

            ui.label(max_concurrent);
            ui.add(egui::DragValue::new(&mut draft.max_concurrent_downloads).range(1..=32));
            ui.end_row();

            ui.label(segments);
            ui.add(egui::DragValue::new(&mut draft.segment_count).range(1..=32));
            ui.end_row();

            ui.label(webview);
            ui.checkbox(&mut draft.webview_enabled, "");
            ui.end_row();

            ui.label(log_label);
            egui::ComboBox::from_id_salt("settings.log_level")
                .selected_text(log_level_label(
                    draft.log_level,
                    &[
                        (LogLevel::Error, &log_error),
                        (LogLevel::Warn, &log_warn),
                        (LogLevel::Info, &log_info),
                        (LogLevel::Debug, &log_debug),
                        (LogLevel::Trace, &log_trace),
                    ],
                ))
                .show_ui(ui, |ui| {
                    for (level, label) in [
                        (LogLevel::Error, &log_error),
                        (LogLevel::Warn, &log_warn),
                        (LogLevel::Info, &log_info),
                        (LogLevel::Debug, &log_debug),
                        (LogLevel::Trace, &log_trace),
                    ] {
                        ui.selectable_value(&mut draft.log_level, level, label);
                    }
                });
            ui.end_row();
        });

    ui.add_space(theme.spacing.lg);
    ui.horizontal(|ui| {
        if ui.add(primary_button(save)).clicked() {
            view_model.save_settings();
        }
        if ui.button(view_model.t("dialog.cancel")).clicked() {
            view_model.reset_draft();
        }
    });

    ui.add_space(theme.spacing.md);
    ui.label(RichText::new(view_model.t("settings.webview_hint")).color(theme.palette.muted));
}

fn log_level_label<'a>(level: LogLevel, options: &[(LogLevel, &'a String); 5]) -> &'a str {
    options
        .iter()
        .find(|(candidate, _)| *candidate == level)
        .map(|(_, label)| label.as_str())
        .unwrap_or_default()
}
