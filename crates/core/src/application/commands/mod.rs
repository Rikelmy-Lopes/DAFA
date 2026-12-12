//! Commands, their dispatcher and the shared execution context.

pub mod apply_download_speed;
pub mod cancel_download;
pub mod open_download;
pub mod pause_download;
pub mod queue_and_start_download;
pub mod queue_download;
pub mod remove_download;
pub mod resume_download;
pub mod retry_and_start_download;
pub mod save_settings;
pub mod start_download;

use std::sync::Arc;

use crate::application::errors::ApplicationError;
use crate::application::ports::FileOpener;
use crate::application::service::DownloadService;
use crate::application::settings::SettingsService;

/// State available to every command.
pub struct CommandContext {
    /// Download use cases.
    pub downloads: Arc<DownloadService>,
    /// Configuration use cases.
    pub settings: Arc<SettingsService>,
    /// Opens finished files with an external program.
    pub opener: Arc<dyn FileOpener>,
}

/// A UI intent with a stable identifier and one use-case call.
pub trait Command: Send + Sync {
    /// Stable identifier used for dispatch, logging and tests.
    fn id(&self) -> &'static str;

    /// Executes the use case and publishes events.
    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError>;
}

#[cfg(test)]
pub(crate) mod test_support;
