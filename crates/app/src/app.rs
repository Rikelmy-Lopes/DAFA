//! eframe application shell and webview orchestration.

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use dafa_core::{
    Catalog, CommandDispatcher, DomainEvent, DownloadService, LogGuard, LogLevel, SettingsService,
    TranslationProvider,
};
use eframe::egui::{self, RichText};

use crate::theme::{self, Theme};
use crate::ui;
use crate::ui::download_dialog::{show, DialogAction, DialogLabels};
use crate::viewmodel::{BrowserCommand, Screen, ToastKind, ViewModel};
use crate::webview::BrowserWebView;

/// Root application state owned by the UI thread.
pub struct DafaApp {
    view_model: ViewModel,
    webview: Option<BrowserWebView>,
    log_guard: LogGuard,
    log_level: LogLevel,
}

/// Dependencies assembled by the composition root.
pub struct AppDependencies {
    pub service: Arc<DownloadService>,
    pub dispatcher: Arc<CommandDispatcher>,
    pub catalog: Arc<Catalog>,
    pub settings: Arc<SettingsService>,
    pub downloads_dir: PathBuf,
    pub events: Receiver<DomainEvent>,
    pub log_guard: LogGuard,
}

impl DafaApp {
    /// Builds the application from the composition root.
    pub fn new(context: &eframe::CreationContext<'_>, dependencies: AppDependencies) -> Self {
        let config = dependencies.settings.current().unwrap_or_default();
        let log_level = config.log_level;
        let translator: Arc<dyn TranslationProvider> = dependencies.catalog;
        let view_model = ViewModel::new(
            context.egui_ctx.clone(),
            dependencies.service,
            dependencies.dispatcher,
            translator,
            config,
            dependencies.downloads_dir,
            dependencies.events,
        );
        Self {
            view_model,
            webview: None,
            log_guard: dependencies.log_guard,
            log_level,
        }
    }

    fn navigation(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        ui.horizontal(|ui| {
            for (screen, key) in [
                (Screen::Browser, "nav.browser"),
                (Screen::Downloads, "nav.downloads"),
                (Screen::Settings, "nav.settings"),
            ] {
                let selected = self.view_model.screen() == screen;
                if ui
                    .selectable_label(selected, RichText::new(self.view_model.t(key)).strong())
                    .clicked()
                {
                    self.view_model.set_screen(screen);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(toast) = self.view_model.toast() {
                    let color = match toast.kind {
                        ToastKind::Success => theme.palette.success,
                        ToastKind::Error => theme.palette.danger,
                    };
                    ui.label(
                        RichText::new(self.view_model.t(&toast.key))
                            .color(color)
                            .strong(),
                    );
                }
                let active = self
                    .view_model
                    .downloads()
                    .iter()
                    .filter(|download| {
                        matches!(download.state(), dafa_core::DownloadState::Running)
                    })
                    .count();
                ui.label(
                    RichText::new(format!(
                        "{}: {active}",
                        self.view_model.t("downloads.queue_summary")
                    ))
                    .color(theme.palette.muted),
                );
            });
        });
    }

    fn sync_log_level(&mut self) {
        let level = self.view_model.current_config().log_level;
        if level != self.log_level && self.log_guard.set_level(level).is_ok() {
            self.log_level = level;
        }
    }

    fn sync_webview(
        &mut self,
        context: &egui::Context,
        frame: &mut eframe::Frame,
        browser_rect: Option<egui::Rect>,
    ) {
        let enabled = self.view_model.current_config().webview_enabled;

        let visible = enabled
            && self.view_model.screen() == Screen::Browser
            && browser_rect.is_some()
            && !self.view_model.webview_failed();

        if !visible {
            let commands = self.view_model.take_browser_commands();
            self.apply_browser_commands(commands);
            if let Some(webview) = &self.webview {
                if webview.hide().unwrap_or(false) {
                    context.request_repaint();
                }
            }
            if !enabled {
                self.webview = None;
            }
            return;
        }

        let Some(rect) = browser_rect else {
            return;
        };
        let scale = context.pixels_per_point();
        if self.webview.is_none() {
            let initial = if self.view_model.current_url().is_empty() {
                "about:blank"
            } else {
                self.view_model.current_url()
            };
            match BrowserWebView::create(
                frame,
                rect,
                scale,
                initial,
                self.view_model.browser_sender(),
            ) {
                Ok(webview) => self.webview = Some(webview),
                Err(_) => {
                    self.view_model.report_webview_failure();
                    return;
                }
            }
        }

        let commands = self.view_model.take_browser_commands();
        self.apply_browser_commands(commands);
        if let Some(webview) = &self.webview {
            if webview.show(rect, scale).unwrap_or(false) {
                context.request_repaint();
            }
        }
    }

    fn apply_browser_commands(&mut self, commands: Vec<BrowserCommand>) {
        let Some(webview) = &self.webview else {
            return;
        };
        for command in commands {
            let result = match command {
                BrowserCommand::Navigate(url) => webview.navigate(&url),
                BrowserCommand::Back => webview.back(),
                BrowserCommand::Forward => webview.forward(),
                BrowserCommand::Reload => webview.reload(),
                BrowserCommand::Rescan(types) => webview.rescan(&types),
                BrowserCommand::FocusParent => {
                    webview.focus_parent();
                    Ok(())
                }
            };
            if result.is_err() {
                self.view_model.report_navigation_failure();
            }
        }
    }

    /// Renders dialogs in their own native windows, above the child webview.
    fn show_overlays(&mut self, context: &egui::Context, theme: &Theme, labels: &DialogLabels) {
        if self.view_model.screen() != Screen::Browser {
            return;
        }
        if self.view_model.scan_modal_open() {
            self.show_scan_dialog(context, theme, labels);
        } else if self.view_model.download_dialog_open() {
            show_download_dialog(context, &mut self.view_model, theme, labels);
        }
    }

    fn show_scan_dialog(&mut self, context: &egui::Context, theme: &Theme, labels: &DialogLabels) {
        let title = self.view_model.t("browser.scan_modal.title");
        // The download dialog needs the native folder picker to open in front,
        // so the scan window stops being always-on-top while that dialog is up.
        let always_on_top = !self.view_model.download_dialog_open();
        let mut close_requested = false;
        context.show_viewport_immediate(
            egui::ViewportId::from_hash_of("scan-dialog"),
            dialog_viewport(context, &title, egui::vec2(680.0, 520.0), always_on_top)
                .with_resizable(true),
            |ui, _class| {
                close_requested = ui.input(|input| input.viewport().close_requested());
                egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                    ui::browser::show_scan_modal(ui, &mut self.view_model, theme);
                    // The download dialog is a child of this native window so it
                    // stays above the scan dialog while the scan list stays open.
                    if self.view_model.download_dialog_open() {
                        show_download_dialog(ui.ctx(), &mut self.view_model, theme, labels);
                    }
                });
            },
        );

        if close_requested {
            self.view_model.set_scan_modal_open(false);
        }
    }
}

fn show_download_dialog(
    context: &egui::Context,
    view_model: &mut ViewModel,
    theme: &Theme,
    labels: &DialogLabels,
) {
    let focus = view_model.take_dialog_focus();
    // The folder picker is a native window without a parent, so the download
    // dialog must drop out of always-on-top while the picker is open.
    let always_on_top = !view_model.folder_picker_open();
    let Some(prompt) = view_model.pending_download_mut() else {
        return;
    };
    let mut action = DialogAction::None;
    let mut close_requested = false;
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("download-dialog"),
        dialog_viewport(
            context,
            &labels.title,
            egui::vec2(560.0, 380.0),
            always_on_top,
        )
        .with_resizable(false),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                action = show(ui, prompt, labels, theme, focus);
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

/// Builds a dialog window centred on the main window and above the webview.
///
/// A native child webview always paints above the egui surface, so a dialog
/// drawn in the main window would be covered by it. A separate native window
/// is composed above the child and needs no webview hiding. `always_on_top`
/// keeps the window above the main window; the download dialog disables it so
/// the native folder picker can open in front, and so does the scan dialog
/// while it hosts a download dialog.
///
/// The position is anchored to the main window, never the scan dialog, so
/// moving the scan dialog leaves the download dialog in place.
fn dialog_viewport(
    context: &egui::Context,
    title: &str,
    size: egui::Vec2,
    always_on_top: bool,
) -> egui::ViewportBuilder {
    let window_level = if always_on_top {
        egui::WindowLevel::AlwaysOnTop
    } else {
        egui::WindowLevel::Normal
    };
    let builder = egui::ViewportBuilder::default()
        .with_title(title.to_owned())
        .with_inner_size(size)
        .with_window_level(window_level);
    let anchor = context.input(|input| {
        input
            .raw
            .viewports
            .get(&egui::ViewportId::ROOT)
            .and_then(|viewport| viewport.outer_rect)
            .or_else(|| input.viewport().outer_rect)
    });
    match anchor {
        Some(parent) => builder.with_position(parent.center() - size * 0.5),
        None => builder,
    }
}

impl eframe::App for DafaApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.view_model.poll();
        self.sync_log_level();
        let theme = theme::apply(ui.ctx(), self.view_model.current_config().theme);

        let labels = DialogLabels {
            title: self.view_model.t("download.dialog.title"),
            url: self.view_model.t("download.dialog.url"),
            copy: self.view_model.t("download.dialog.copy"),
            file_name: self.view_model.t("download.dialog.file_name"),
            extension: self.view_model.t("download.dialog.extension"),
            size: self.view_model.t("download.dialog.size"),
            size_unknown: self.view_model.t("download.dialog.size_unknown"),
            location: self.view_model.t("download.dialog.location"),
            change_folder: self.view_model.t("download.dialog.change_folder"),
            start: self.view_model.t("download.dialog.start"),
            cancel: self.view_model.t("download.dialog.cancel"),
        };

        self.navigation(ui, &theme);
        ui.separator();

        let mut browser_rect = None;
        egui::CentralPanel::default().show(ui, |ui| match self.view_model.screen() {
            Screen::Browser => {
                browser_rect = ui::browser::show(ui, &mut self.view_model, &theme);
            }
            Screen::Downloads => {
                ui::downloads::show(ui, &mut self.view_model, &theme);
            }
            Screen::Settings => {
                ui::settings::show(ui, &mut self.view_model, &theme);
            }
        });

        self.sync_webview(ui.ctx(), frame, browser_rect);
        self.show_overlays(ui.ctx(), &theme, &labels);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        Theme::for_dark(visuals.dark_mode)
            .palette
            .background
            .to_normalized_gamma_f32()
    }
}
