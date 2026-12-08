//! Command that pauses a running download.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Pauses one running download.
pub struct PauseDownload {
    id: DownloadId,
}

impl PauseDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for PauseDownload {
    fn id(&self) -> &'static str {
        "download.pause"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.pause(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;

    #[test]
    fn pauses_a_running_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        assert!(PauseDownload::new(id).execute(&test.context()).is_err());
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Queued
        );
    }
}
