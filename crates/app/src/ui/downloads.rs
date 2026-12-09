//! Downloads screen: queue rows, progress and lifecycle actions.

use dafa_core::{format_elapsed, format_progress_with_unknown, Download, DownloadState};
use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::{primary_button, state_color, state_key};
use crate::viewmodel::{file_name, DownloadAction, ViewModel};

/// Renders the download queue.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    show_toolbar(ui, view_model);
    if view_model.downloads().is_empty() {
        show_empty(ui, view_model, theme);
        return;
    }

    let downloads = view_model.downloads().to_vec();
    egui::ScrollArea::vertical().show(ui, |ui| {
        for download in &downloads {
            show_row(ui, view_model, theme, download);
        }
    });

    show_confirmation(ui, view_model, theme);
}

fn show_toolbar(ui: &mut egui::Ui, view_model: &mut ViewModel) {
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(primary_button(view_model.t("downloads.add")))
                .clicked()
            {
                view_model.open_manual_dialog();
            }
        });
    });
    ui.add_space(ui.spacing().item_spacing.y);
}

fn show_empty(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme) {
    ui.add_space(theme.spacing.xl);
    ui.label(
        RichText::new(view_model.t("downloads.empty.title"))
            .size(theme.typography.heading)
            .strong(),
    );
    ui.label(RichText::new(view_model.t("downloads.empty.body")).color(theme.palette.muted));
}

fn show_row(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme, download: &Download) {
    let name = file_name(download.destination());
    egui::Frame::new()
        .fill(theme.palette.surface)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.md)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(name).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(view_model.t(state_key(download.state())))
                            .color(state_color(download.state(), theme))
                            .strong(),
                    );
                });
            });
            ui.add_space(theme.spacing.xs);
            let total = download.total();
            let downloaded = download.downloaded();
            let fraction = match total {
                Some(total) if total > 0 => downloaded as f32 / total as f32,
                _ => 0.0,
            };
            let progress_text = format_progress_with_unknown(
                downloaded,
                total,
                &view_model.t("downloads.progress.unknown"),
            );
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width(ui.available_width())
                    .text(progress_text),
            );
            show_elapsed(ui, view_model, theme, download);
            if let Some(error) = download.last_error() {
                ui.add_space(theme.spacing.xs);
                ui.label(
                    RichText::new(format!("{}: {error}", view_model.t("downloads.error")))
                        .color(theme.palette.danger),
                );
            }
            ui.add_space(theme.spacing.sm);
            show_actions(ui, view_model, theme, download);
        });
    ui.add_space(theme.spacing.sm);
}

fn show_elapsed(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme, download: &Download) {
    if download.state() == DownloadState::Queued {
        return;
    }
    let elapsed = format_elapsed(download.elapsed(view_model.now()));
    ui.label(
        RichText::new(format!("{} {}", view_model.t("downloads.elapsed"), elapsed))
            .color(theme.palette.muted),
    );
}

fn show_actions(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme, download: &Download) {
    let id = download.id().clone();
    ui.horizontal(|ui| match download.state() {
        DownloadState::Queued => {
            if ui.button(view_model.t("downloads.action.start")).clicked() {
                view_model.request_action(DownloadAction::Start(id.clone()));
            }
            if ui.button(view_model.t("downloads.action.cancel")).clicked() {
                view_model.request_action(DownloadAction::Cancel(id.clone()));
            }
        }
        DownloadState::Running => {
            if ui.button(view_model.t("downloads.action.pause")).clicked() {
                view_model.request_action(DownloadAction::Pause(id.clone()));
            }
            if ui.button(view_model.t("downloads.action.cancel")).clicked() {
                view_model.request_action(DownloadAction::Cancel(id.clone()));
            }
        }
        DownloadState::Paused => {
            if ui.button(view_model.t("downloads.action.resume")).clicked() {
                view_model.request_action(DownloadAction::Resume(id.clone()));
            }
            if ui.button(view_model.t("downloads.action.cancel")).clicked() {
                view_model.request_action(DownloadAction::Cancel(id.clone()));
            }
            show_remove(ui, view_model, theme, &id);
        }
        DownloadState::Failed => {
            if ui.button(view_model.t("downloads.action.retry")).clicked() {
                view_model.request_action(DownloadAction::Retry(id.clone()));
            }
            if ui.button(view_model.t("downloads.action.cancel")).clicked() {
                view_model.request_action(DownloadAction::Cancel(id.clone()));
            }
            show_remove(ui, view_model, theme, &id);
        }
        DownloadState::Completed | DownloadState::Cancelled => {
            show_remove(ui, view_model, theme, &id);
        }
    });
}

fn show_remove(
    ui: &mut egui::Ui,
    view_model: &mut ViewModel,
    theme: &Theme,
    id: &dafa_core::DownloadId,
) {
    let label = view_model.t("downloads.action.remove");
    if ui
        .add(egui::Button::new(RichText::new(label).color(theme.palette.danger)).frame(false))
        .clicked()
    {
        view_model.request_action(DownloadAction::Remove(id.clone()));
    }
}

fn show_confirmation(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    let Some(action) = view_model.confirmation().cloned() else {
        return;
    };
    let Some((title_key, body_key, confirm_key)) = action.confirmation() else {
        return;
    };
    let title = view_model.t(title_key);
    let body = view_model.t(body_key);
    let confirm = view_model.t(confirm_key);
    let cancel = view_model.t("dialog.cancel");
    let mut open = true;

    egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .show(ui.ctx(), |ui| {
            ui.label(body);
            ui.add_space(theme.spacing.md);
            ui.horizontal(|ui| {
                if ui
                    .add(egui::Button::new(
                        RichText::new(&confirm).color(theme.palette.danger),
                    ))
                    .clicked()
                {
                    view_model.confirm_action();
                }
                if ui.button(cancel).clicked() {
                    view_model.dismiss_confirmation();
                }
            });
        });

    if !open {
        view_model.dismiss_confirmation();
    }
}
