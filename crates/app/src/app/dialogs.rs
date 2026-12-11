//! Native dialog windows and their actions.

use eframe::egui;

use crate::app::viewport::dialog_viewport;
use crate::theme::Theme;
use crate::ui::download_dialog::{self, DialogAction, DialogLabels};
use crate::ui::manual_url_dialog::{self, ManualUrlAction, ManualUrlLabels};
use crate::viewmodel::ViewModel;

/// Shows every open dialog in its own native window, above the webview.
pub fn show_overlays(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &DialogLabels,
    manual_labels: &ManualUrlLabels,
) {
    if view_model.manual_dialog_open() {
        show_manual_dialog(view_model, context, theme, manual_labels);
    }
    if view_model.screen() == crate::viewmodel::Screen::Browser && view_model.scan_modal_open() {
        show_scan_dialog(view_model, context, theme, labels);
        return;
    }
    if view_model.download_dialog_open() {
        show_download_dialog(view_model, context, theme, labels);
    }
}

fn show_manual_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &ManualUrlLabels,
) {
    let focus = view_model.take_manual_dialog_focus();
    let pending = view_model.manual_lookup_pending();
    let mut action = ManualUrlAction::None;
    let mut close_requested = false;
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("manual-url-dialog"),
        dialog_viewport(context, &labels.title, theme.metrics.dialogs.manual_url)
            .with_resizable(false),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                action = manual_url_dialog::show(
                    ui,
                    view_model.manual_url_mut(),
                    pending,
                    labels,
                    theme,
                    focus,
                );
            });
        },
    );

    let action = if close_requested {
        ManualUrlAction::Cancel
    } else {
        action
    };
    match action {
        ManualUrlAction::Ok => view_model.submit_manual_url(),
        ManualUrlAction::Cancel => view_model.cancel_manual_dialog(),
        ManualUrlAction::None => {}
    }
}

fn show_scan_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &DialogLabels,
) {
    let title = view_model.t("browser.scan_modal.title");
    let mut close_requested = false;
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("scan-dialog"),
        dialog_viewport(context, &title, theme.metrics.dialogs.scan).with_resizable(true),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                crate::ui::browser::show_scan_modal(ui, view_model, theme);
                // The download dialog is a child of this native window so it
                // stays above the scan dialog while the scan list stays open.
                if view_model.download_dialog_open() {
                    show_download_dialog(view_model, ui.ctx(), theme, labels);
                }
            });
        },
    );

    if close_requested {
        view_model.set_scan_modal_open(false);
    }
}

fn show_download_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &DialogLabels,
) {
    // Keyboard focus is requested again every frame while resolving, so the
    // name field receives it once the final (numbered) name appears.
    let focus = view_model.take_dialog_focus() || view_model.download_dialog_resolving();
    let Some(prompt) = view_model.pending_download_mut() else {
        return;
    };
    let mut action = DialogAction::None;
    let mut close_requested = false;
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("download-dialog"),
        dialog_viewport(context, &labels.title, theme.metrics.dialogs.download)
            .with_resizable(false),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                action = download_dialog::show(ui, prompt, labels, theme, focus);
            });
        },
    );

    let action = if close_requested {
        DialogAction::Cancel
    } else {
        action
    };
    match action {
        DialogAction::Start => view_model.start_pending_download(),
        DialogAction::Add => view_model.add_pending_download(),
        DialogAction::PickFolder => {
            // Drop out of always-on-top before the picker appears, not only on
            // the next frame.
            context.send_viewport_cmd_to(
                egui::ViewportId::from_hash_of("download-dialog"),
                egui::ViewportCommand::WindowLevel(egui::WindowLevel::Normal),
            );
            view_model.choose_pending_folder();
        }
        DialogAction::Cancel => view_model.cancel_pending_download(),
        DialogAction::None => {}
    }
}
