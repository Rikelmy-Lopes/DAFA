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
use crate::ui::download_dialog::DialogLabels;
use crate::ui::manual_url_dialog::ManualUrlLabels;
use crate::viewmodel::{Screen, ToastKind, ViewModel};
use crate::webview::BrowserWebView;

mod browser;
mod dialogs;
mod viewport;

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
                (Screen::Downloads, "nav.downloads"),
                (Screen::Browser, "nav.browser"),
                (Screen::Settings, "nav.settings"),
            ] {
                let selected = self.view_model.screen() == screen;
                let clicked = ui
                    .selectable_label(selected, RichText::new(self.view_model.t(key)).strong())
                    .clicked();
                if screen == Screen::Browser && self.view_model.webview_loading() {
                    ui.spinner();
                }
                if clicked {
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
        browser::sync_webview(
            &mut self.view_model,
            &mut self.webview,
            context,
            frame,
            browser_rect,
        );
    }

    fn show_overlays(
        &mut self,
        context: &egui::Context,
        theme: &Theme,
        labels: &DialogLabels,
        manual_labels: &ManualUrlLabels,
    ) {
        dialogs::show_overlays(&mut self.view_model, context, theme, labels, manual_labels);
    }
}

impl eframe::App for DafaApp {
    /// Stops active work and persists state before the window closes.
    fn on_exit(&mut self) {
        if let Err(error) = self.view_model.shutdown() {
            eprintln!("DAFA shutdown was incomplete: {error}");
        }
    }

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
            loading: self.view_model.t("download.dialog.loading"),
            location: self.view_model.t("download.dialog.location"),
            change_folder: self.view_model.t("download.dialog.change_folder"),
            start: self.view_model.t("download.dialog.start"),
            add: self.view_model.t("download.dialog.add"),
            cancel: self.view_model.t("download.dialog.cancel"),
        };
        let manual_labels = ManualUrlLabels {
            title: self.view_model.t("download.url_dialog.title"),
            url: self.view_model.t("download.url_dialog.url"),
            placeholder: self.view_model.t("download.url_dialog.placeholder"),
            inspecting: self.view_model.t("download.url_dialog.inspecting"),
            ok: self.view_model.t("download.url_dialog.ok"),
            cancel: self.view_model.t("download.url_dialog.cancel"),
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
        self.show_overlays(ui.ctx(), &theme, &labels, &manual_labels);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        Theme::for_dark(visuals.dark_mode)
            .palette
            .background
            .to_normalized_gamma_f32()
    }
}
