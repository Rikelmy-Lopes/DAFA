//! Settings screen: preferences with save as the only primary action.

use dafa_core::{
    nearest_speed_preset_index, speed_preset_index, LogLevel, ThemePreference,
    MAX_CONCURRENT_DOWNLOADS,
};
use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::primary_button;
use crate::viewmodel::ViewModel;

/// Catalog keys for the fixed speed-limit steps, lowest first.
const SPEED_LIMIT_KEYS: [&str; 15] = [
    "settings.speed_limit.preset_128_kib",
    "settings.speed_limit.preset_256_kib",
    "settings.speed_limit.preset_512_kib",
    "settings.speed_limit.preset_1_mib",
    "settings.speed_limit.preset_2_mib",
    "settings.speed_limit.preset_3_mib",
    "settings.speed_limit.preset_4_mib",
    "settings.speed_limit.preset_5_mib",
    "settings.speed_limit.preset_10_mib",
    "settings.speed_limit.preset_20_mib",
    "settings.speed_limit.preset_25_mib",
    "settings.speed_limit.preset_50_mib",
    "settings.speed_limit.preset_75_mib",
    "settings.speed_limit.preset_100_mib",
    "settings.speed_limit.preset_unlimited",
];

/// Renders the settings form.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    ui.add_space(theme.spacing.md);

    speed_limit_row(ui, view_model, theme);
    ui.add_space(theme.spacing.lg);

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
            ui.add(
                egui::DragValue::new(&mut draft.max_concurrent_downloads)
                    .range(1..=MAX_CONCURRENT_DOWNLOADS),
            );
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

/// Renders the global speed limit and previews the change in running transfers.
fn speed_limit_row(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    let label = view_model.t("settings.download_speed");
    let hint = view_model.t("settings.download_speed_hint");
    let presets: Vec<String> = SPEED_LIMIT_KEYS
        .iter()
        .map(|key| view_model.t(key))
        .collect();
    let draft = view_model.draft_config();
    let mut index = speed_preset_index(draft.download_speed_limit)
        .unwrap_or_else(|| nearest_speed_preset_index(draft.download_speed_limit))
        as i32;
    let maximum = presets.len() as i32 - 1;

    ui.horizontal(|ui| {
        ui.label(RichText::new(label).strong());
        let previous_width = ui.spacing().slider_width;
        ui.spacing_mut().slider_width = theme.metrics.speed_limit_slider_width;
        let response = ui.add(egui::Slider::new(&mut index, 0..=maximum).show_value(false));
        ui.spacing_mut().slider_width = previous_width;
        if response.changed() {
            view_model.set_draft_speed_limit(index as usize);
        }
        ui.label(RichText::new(presets[index as usize].clone()).strong());
    });
    ui.label(RichText::new(hint).color(theme.palette.muted));
}

fn log_level_label<'a>(level: LogLevel, options: &[(LogLevel, &'a String); 5]) -> &'a str {
    options
        .iter()
        .find(|(candidate, _)| *candidate == level)
        .map(|(_, label)| label.as_str())
        .unwrap_or_default()
}
