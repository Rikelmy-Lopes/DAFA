//! Public library surface for the headless core.
//!
//! The application crate uses these re-exports and never reaches into
//! `infrastructure` directly.

pub mod application;
pub mod domain;
mod infrastructure;

pub use application::commands::apply_download_speed::ApplyDownloadSpeed;
pub use application::commands::cancel_download::CancelDownload;
pub use application::commands::open_download::OpenDownload;
pub use application::commands::pause_download::PauseDownload;
pub use application::commands::queue_and_start_download::QueueAndStartDownload;
pub use application::commands::queue_download::QueueDownload;
pub use application::commands::remove_download::RemoveDownload;
pub use application::commands::resume_download::ResumeDownload;
pub use application::commands::retry_and_start_download::RetryAndStartDownload;
pub use application::commands::save_settings::SaveSettings;
pub use application::commands::start_download::StartDownload;
pub use application::commands::{Command, CommandContext};
pub use application::config::{Config, ConfigError, LogLevel, ThemePreference};
pub use application::dispatcher::CommandDispatcher;
pub use application::errors::ApplicationError;
pub use application::events::DomainEvent;
pub use application::formatting::{
    format_elapsed, format_progress, format_progress_with_unknown, format_size, format_speed,
};
pub use application::naming::{
    compose_file_name, destination_in, sanitize_extension, sanitize_file_name, split_file_name,
};
pub use application::ports::{
    BandwidthLimiter, Clock, ConfigRepository, DownloadRepository, DownloadRepositoryError,
    DownloadStorage, DownloadTransport, FileOpener, IdGenerator, LoadReport, Logger, OpenError,
    PartialLayout, SourceMetadata, StorageError, TransferOutcome, TransferRequest,
    TranslationProvider, TransportError,
};
pub use application::rate_limiter::{
    nearest_speed_preset_index, speed_preset_index, BandwidthCoordinator, SPEED_PRESETS,
};
pub use application::scan::{
    download_type, is_download_url, is_image_url, normalize_url, propose_files, shorten_url,
    suggest_file_name, DiscoveredFile, FileLink, FileScanner, FileType, ScanFilter,
};
pub use application::service::{prefers_dark, DownloadService, ServicePorts};
pub use application::settings::SettingsService;
pub use domain::download::{Download, DownloadId, DownloadSnapshot, DownloadState};
pub use domain::errors::DomainError;
pub use domain::queue::MAX_CONCURRENT_DOWNLOADS;
pub use infrastructure::catalog::{Catalog, CatalogError};
pub use infrastructure::config_repository::JsonConfigRepository;
pub use infrastructure::download_repository::JsonDownloadRepository;
pub use infrastructure::logger::{init_logging, redact_url, LogError, LogGuard, TracingLogger};
pub use infrastructure::parallel_transport::ParallelHttpTransport;
pub use infrastructure::paths::{AppPaths, PathsError};
pub use infrastructure::storage::FsStorage;
pub use infrastructure::system::{SystemClock, UuidIdGenerator};
pub use infrastructure::system_opener::SystemFileOpener;
pub use infrastructure::transport::HttpTransport;
