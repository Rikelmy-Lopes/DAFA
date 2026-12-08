//! Browser screen: address bar, scan results and webview placement.

use dafa_core::shorten_url;
use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::heading;
use crate::viewmodel::ViewModel;

/// Renders the browser controls and returns the rectangle reserved for the webview.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) -> Option<egui::Rect> {
    heading(ui, &view_model.t("browser.title"), theme);
    ui.add_space(theme.spacing.sm);
    ui.label(RichText::new(view_model.t("browser.capture_hint")).color(theme.palette.muted));
    ui.add_space(theme.spacing.sm);

    let go = view_model.t("browser.go");
    let back = view_model.t("browser.back");
    let forward = view_model.t("browser.forward");
    let reload = view_model.t("browser.reload");
    let scan_results = view_model.t("browser.scan_results");
    let url_label = view_model.t("browser.url.label");
    let placeholder = view_model.t("browser.url.placeholder");

    ui.horizontal(|ui| {
        if ui.button(back).clicked() {
            view_model.go_back();
        }
        if ui.button(forward).clicked() {
            view_model.go_forward();
        }
        if ui.button(reload).clicked() {
            view_model.reload();
        }
        ui.add_space(theme.spacing.xs);
        ui.label(url_label);
        let field = egui::TextEdit::singleline(view_model.browser_input_mut())
            .hint_text(placeholder)
            .desired_width(ui.available_width() - 220.0);
        let response = ui.add(field);
        if response.gained_focus() || response.clicked() {
            view_model.focus_parent();
        }
        if ui.button(go).clicked()
            || (response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
        {
            view_model.navigate();
        }
        let count = view_model.scan_results().len();
        if ui.button(format!("{scan_results} ({count})")).clicked() {
            view_model.toggle_scan_modal();
        }
    });

    ui.add_space(theme.spacing.sm);

    if !view_model.current_config().webview_enabled {
        empty_panel(ui, &view_model.t("browser.webview_disabled"), theme);
        return None;
    }

    let rect = ui.available_rect_before_wrap();
    if view_model.webview_failed() {
        empty_panel(ui, &view_model.t("browser.webview_unavailable"), theme);
        return None;
    }
    if view_model.scan_modal_open() {
        paint_backdrop(ui, rect, theme);
        show_scan_modal(ui, view_model, theme);
        return None;
    }
    if rect.height() > theme.spacing.xl {
        ui.allocate_rect(rect, egui::Sense::hover());
    }

    (rect.height() > theme.spacing.xl).then_some(rect)
}

fn paint_backdrop(ui: &mut egui::Ui, rect: egui::Rect, theme: &Theme) {
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(theme.shape.corner),
        theme.palette.surface,
    );
}

fn empty_panel(ui: &mut egui::Ui, message: &str, theme: &Theme) {
    egui::Frame::new()
        .fill(theme.palette.surface)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            ui.label(RichText::new(message).color(theme.palette.muted));
        });
}

fn show_scan_modal(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    if !view_model.scan_modal_open() {
        return;
    }
    let title = view_model.t("browser.scan_modal.title");
    let close = view_model.t("browser.scan_modal.close");
    let download = view_model.t("browser.scan_modal.download");
    let refresh = view_model.t("browser.scan_modal.refresh");
    let filter = view_model.t("scan.filter");
    let empty_title = view_model.t("browser.scan_empty.title");
    let empty_body = view_model.t("browser.scan_empty.body");
    let mut open = true;

    egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .default_width(620.0)
        .show(ui.ctx(), |ui| {
            ui.horizontal(|ui| {
                if ui.button(filter).clicked() {
                    view_model.toggle_scan_filter();
                }
                if ui.button(refresh).clicked() {
                    view_model.rescan_page();
                }
            });
            if view_model.scan_filter_open() {
                show_filter_panel(ui, view_model, theme);
            }
            ui.separator();
            let results = view_model.scan_results().to_vec();
            if results.is_empty() {
                ui.label(RichText::new(empty_title).strong());
                ui.label(RichText::new(empty_body).color(theme.palette.muted));
            } else {
                egui::ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        for link in &results {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(view_model.t(link.file_type.label_key()))
                                        .color(theme.palette.muted)
                                        .small(),
                                );
                                let short = shorten_url(&link.url, 48);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(short).monospace().color(theme.palette.text),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&link.url);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.button(&download).clicked() {
                                            view_model.download_scan_result(link.clone());
                                        }
                                    },
                                );
                            });
                            ui.separator();
                        }
                    });
            }
            if ui.button(close).clicked() {
                view_model.set_scan_modal_open(false);
            }
        });

    if !open {
        view_model.set_scan_modal_open(false);
    }
}

fn show_filter_panel(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    egui::Frame::new()
        .fill(theme.palette.background)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.sm)
        .show(ui, |ui| {
            let mut all = view_model.scan_filter().all_enabled();
            if ui
                .checkbox(&mut all, view_model.t("scan.filter.all"))
                .changed()
            {
                view_model.set_all_file_types(all);
            }
            for file_type in dafa_core::FileType::ALL {
                let mut enabled = view_model.scan_filter().is_enabled(file_type);
                let mut label = view_model.t(file_type.label_key());
                if !file_type.is_available() {
                    label = format!("{label} ({})", view_model.t("scan.type.coming_soon"));
                }
                if ui.checkbox(&mut enabled, label).changed() {
                    view_model.set_file_type_enabled(file_type, enabled);
                }
            }
        });
}
