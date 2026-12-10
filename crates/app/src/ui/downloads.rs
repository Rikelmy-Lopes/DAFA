//! Downloads screen: queue rows, progress and lifecycle actions.

use dafa_core::{
    format_elapsed, format_progress_with_unknown, Download, DownloadId, DownloadState,
};
use eframe::egui::{self, RichText};

use crate::theme::{Columns, Theme};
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
    let has_error = download.last_error().is_some();
    let row_height = row_height(ui, theme, has_error);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), row_height),
        egui::Sense::click(),
    );
    let openable = download.state() == DownloadState::Completed;

    let mut row_ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
    egui::Frame::new()
        .fill(theme.palette.surface)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.md)
        .show(&mut row_ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = theme.spacing.xs;
            show_row_columns(ui, view_model, theme, download, &name);
            if let Some(error) = download.last_error() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{}: {error}", view_model.t("downloads.error")))
                            .color(theme.palette.danger),
                    )
                    .truncate(),
                )
                .on_hover_text(error);
            }
        });

    if openable && response.double_clicked() {
        view_model.request_action(DownloadAction::Open(download.id().clone()));
    }
    ui.add_space(theme.spacing.sm);
}

fn row_height(ui: &egui::Ui, theme: &Theme, has_error: bool) -> f32 {
    let line = ui.spacing().interact_size.y;
    let error = if has_error {
        theme.spacing.xs + ui.text_style_height(&egui::TextStyle::Body)
    } else {
        0.0
    };
    line + error + theme.spacing.md * 2.0 + theme.shape.border * 2.0
}

fn show_row_columns(
    ui: &mut egui::Ui,
    view_model: &mut ViewModel,
    theme: &Theme,
    download: &Download,
    name: &str,
) {
    // The row draws right to left: actions end at the right edge, then state and
    // elapsed, while the progress bar fills every pixel left between them and the name.
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let available = ui.available_width();
        show_actions(ui, view_model, theme, download);
        show_state(ui, view_model, theme, download);
        show_elapsed(ui, view_model, theme, download);
        let columns = &theme.metrics.columns;
        let gap = ui.spacing().item_spacing.x;
        let name_width = name_width(available, columns);
        let progress_width = (ui.available_width() - name_width - gap).max(columns.progress_min);
        show_progress(ui, view_model, download, progress_width);
        column(ui, name_width, |ui| {
            ui.add(egui::Label::new(RichText::new(name).strong()).truncate());
        });
    });
}

/// Clamps the proportional file-name column between the theme bounds.
fn name_width(available: f32, columns: &Columns) -> f32 {
    (available * columns.name_share).clamp(columns.name_min, columns.name_max)
}

/// Allocates one fixed-width column on the row line.
fn column(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    let height = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        add_contents,
    );
}

fn show_progress(ui: &mut egui::Ui, view_model: &ViewModel, download: &Download, width: f32) {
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
            .desired_width(width)
            .text(progress_text),
    );
}

fn show_state(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme, download: &Download) {
    column(ui, theme.metrics.columns.state, |ui| {
        ui.add(
            egui::Label::new(
                RichText::new(view_model.t(state_key(download.state())))
                    .color(state_color(download.state(), theme))
                    .strong(),
            )
            .truncate(),
        );
    });
}

fn show_elapsed(ui: &mut egui::Ui, view_model: &ViewModel, theme: &Theme, download: &Download) {
    column(ui, theme.metrics.columns.elapsed, |ui| {
        if download.state() == DownloadState::Queued {
            return;
        }
        let elapsed = format_elapsed(download.elapsed(view_model.now()));
        ui.add(
            egui::Label::new(
                RichText::new(format!("{} {}", view_model.t("downloads.elapsed"), elapsed))
                    .color(theme.palette.muted),
            )
            .truncate(),
        );
    });
}

/// One button shown in the actions column, listed in visual order.
enum RowButton {
    Command(&'static str, DownloadAction),
    Remove,
}

fn show_actions(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme, download: &Download) {
    let id = download.id().clone();
    let buttons = row_buttons(download.state(), &id);
    // The row layout is right to left, so reversing the visual order keeps the
    // drawn order unchanged while the group ends at the row's right edge.
    for button in buttons.iter().rev() {
        match button {
            RowButton::Command(key, action) => {
                if ui.button(view_model.t(key)).clicked() {
                    view_model.request_action(action.clone());
                }
            }
            RowButton::Remove => show_remove(ui, view_model, theme, &id),
        }
    }
}

fn row_buttons(state: DownloadState, id: &DownloadId) -> Vec<RowButton> {
    match state {
        DownloadState::Queued => vec![
            RowButton::Command("downloads.action.start", DownloadAction::Start(id.clone())),
            RowButton::Command("downloads.action.pause", DownloadAction::Pause(id.clone())),
            RowButton::Command(
                "downloads.action.cancel",
                DownloadAction::Cancel(id.clone()),
            ),
        ],
        DownloadState::Running => vec![
            RowButton::Command("downloads.action.pause", DownloadAction::Pause(id.clone())),
            RowButton::Command(
                "downloads.action.cancel",
                DownloadAction::Cancel(id.clone()),
            ),
        ],
        DownloadState::Paused => vec![
            RowButton::Command(
                "downloads.action.resume",
                DownloadAction::Resume(id.clone()),
            ),
            RowButton::Command(
                "downloads.action.cancel",
                DownloadAction::Cancel(id.clone()),
            ),
            RowButton::Remove,
        ],
        DownloadState::Failed => vec![
            RowButton::Command("downloads.action.retry", DownloadAction::Retry(id.clone())),
            RowButton::Command(
                "downloads.action.cancel",
                DownloadAction::Cancel(id.clone()),
            ),
            RowButton::Remove,
        ],
        DownloadState::Completed | DownloadState::Cancelled => vec![RowButton::Remove],
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_column_clamps_to_theme_bounds() {
        let columns = Theme::for_dark(true).metrics.columns;

        assert_eq!(name_width(0.0, &columns), columns.name_min);
        assert_eq!(name_width(10_000.0, &columns), columns.name_max);
        assert_eq!(
            name_width(400.0, &columns),
            (400.0 * columns.name_share).clamp(columns.name_min, columns.name_max)
        );
    }

    #[test]
    fn queued_row_offers_start() {
        let id = DownloadId::new("queued").expect("valid id");

        let buttons = row_buttons(DownloadState::Queued, &id);

        assert!(buttons.iter().any(|button| matches!(
            button,
            RowButton::Command("downloads.action.start", DownloadAction::Start(found))
                if found == &id
        )));
    }
}
