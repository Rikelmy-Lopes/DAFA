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

fn paint_backdrop(ui: &mut egui::Ui, rect: egui::Rect, theme: &Theme) {
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(theme.shape.corner),
        theme.palette.surface,
    );
}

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
            && !self.view_model.scan_modal_open()
            && !self.view_model.download_dialog_open()
            && !self.view_model.webview_failed();

        let commands = self.view_model.take_browser_commands();
        if let Some(webview) = &self.webview {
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

        if !visible {
            if let Some(webview) = &self.webview {
                let _ = webview.hide();
            }
            if !enabled {
                self.webview = None;
            }
            context.request_repaint();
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

        if let Some(webview) = &self.webview {
            let _ = webview.set_bounds(rect, scale);
            let _ = webview.set_visible(true);
        }
    }
}

impl eframe::App for DafaApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.view_model.poll();
        self.sync_log_level();
        let theme = theme::apply(ui.ctx(), self.view_model.current_config().theme);

        let labels = DialogLabels {
            title: self.view_model.t("download.dialog.title"),
            file_name: self.view_model.t("download.dialog.file_name"),
            url: self.view_model.t("download.dialog.url"),
            size: self.view_model.t("download.dialog.size"),
            size_unknown: self.view_model.t("download.dialog.size_unknown"),
            location: self.view_model.t("download.dialog.location"),
            start: self.view_model.t("download.dialog.start"),
            cancel: self.view_model.t("download.dialog.cancel"),
        };

        self.navigation(ui, &theme);
        ui.separator();

        let mut browser_rect = None;
        egui::CentralPanel::default().show(ui, |ui| match self.view_model.screen() {
            Screen::Browser => {
                if self.view_model.download_dialog_open() {
                    let rect = ui.available_rect_before_wrap();
                    if rect.height() > theme.spacing.xl {
                        paint_backdrop(ui, rect, &theme);
                        if let Some(prompt) = self.view_model.pending_download_mut() {
                            match show(ui.ctx(), prompt, &labels, &theme) {
                                DialogAction::Start(_) => {
                                    self.view_model.start_pending_download();
                                }
                                DialogAction::Cancel => {
                                    self.view_model.cancel_pending_download();
                                }
                                DialogAction::None => {}
                            }
                        }
                    }
                } else {
                    browser_rect = ui::browser::show(ui, &mut self.view_model, &theme);
                }
            }
            Screen::Downloads => {
                ui::downloads::show(ui, &mut self.view_model, &theme);
            }
            Screen::Settings => {
                ui::settings::show(ui, &mut self.view_model, &theme);
            }
        });

        self.sync_webview(ui.ctx(), frame, browser_rect);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        Theme::for_dark(visuals.dark_mode)
            .palette
            .background
            .to_normalized_gamma_f32()
    }
}
