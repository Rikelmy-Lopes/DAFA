//! Desktop entry point and composition root.

mod app;
mod download_prompt;
mod folder_picker;
mod scanners;
mod speed;
mod theme;
mod ui;
mod viewmodel;
mod webview;

use std::error::Error;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use dafa_core::{
    init_logging, AppPaths, BandwidthCoordinator, BandwidthLimiter, Catalog, CommandContext,
    CommandDispatcher, ConfigRepository, DownloadRepository, DownloadService, DownloadStorage,
    DownloadTransport, FsStorage, IdGenerator, JsonConfigRepository, JsonDownloadRepository,
    Logger, ParallelHttpTransport, ServicePorts, SettingsService, SystemClock, SystemFileOpener,
    TracingLogger, TranslationProvider, UuidIdGenerator,
};
use eframe::egui;

use crate::app::{AppDependencies, DafaApp};

fn main() {
    if let Err(error) = run() {
        eprintln!("DAFA failed to start: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let paths = AppPaths::discover()?;
    let repository = Arc::new(JsonConfigRepository::new(paths.config_dir().to_path_buf()));
    let (config, config_warnings) = match repository.load() {
        Ok(report) => (report.value, report.warnings),
        Err(error) => {
            eprintln!("DAFA configuration unavailable, using defaults: {error}");
            (dafa_core::Config::default(), Vec::new())
        }
    };
    let log_guard = match init_logging(&paths, config.log_level) {
        Ok(guard) => guard,
        Err(error) => {
            eprintln!("DAFA logging unavailable: {error}");
            return Err(Box::new(error));
        }
    };
    let logger: Arc<dyn Logger> = Arc::new(TracingLogger);
    for warning in &config_warnings {
        logger.warn(warning);
    }
    let catalog = Arc::new(Catalog::embedded()?);
    let settings = Arc::new(SettingsService::new(repository, logger.clone())?);
    let downloads: Arc<dyn DownloadRepository> =
        Arc::new(JsonDownloadRepository::new(paths.state_dir().to_path_buf()));

    let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
    let transport: Arc<dyn DownloadTransport> =
        Arc::new(ParallelHttpTransport::new(storage.clone())?);
    let clock: Arc<dyn dafa_core::Clock> = Arc::new(SystemClock);
    let ids: Arc<dyn IdGenerator> = Arc::new(UuidIdGenerator);
    let (event_sender, event_receiver) = mpsc::channel();

    let current = settings.current()?;
    let title_locale = current.locale.clone();
    let bandwidth: Arc<dyn BandwidthLimiter> = Arc::new(BandwidthCoordinator::new(
        current.download_speed_limit,
        Arc::clone(&clock),
    ));
    let service = Arc::new(DownloadService::new(
        ServicePorts {
            transport,
            storage,
            clock,
            bandwidth,
            ids,
            logger,
            downloads,
            transfer_wait_timeout: Duration::from_secs(5),
        },
        current,
        event_sender,
    )?);
    let context = Arc::new(CommandContext {
        downloads: service.clone(),
        settings: settings.clone(),
        opener: Arc::new(SystemFileOpener),
    });
    let dispatcher = Arc::new(CommandDispatcher::new(context));
    let downloads_dir: PathBuf = paths.downloads_dir().to_path_buf();
    let title = catalog.translate(&title_locale, "app.title");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "DAFA",
        options,
        Box::new(move |creation| {
            let app = DafaApp::new(
                creation,
                AppDependencies {
                    service,
                    dispatcher,
                    catalog,
                    settings,
                    downloads_dir,
                    events: event_receiver,
                    log_guard,
                },
            );
            Ok(Box::new(app))
        }),
    )?;
    Ok(())
}
