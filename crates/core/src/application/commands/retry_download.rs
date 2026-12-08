//! Command that returns a failed download to the queue.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Requeues one failed or paused download.
pub struct RetryDownload {
    id: DownloadId,
}

impl RetryDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for RetryDownload {
    fn id(&self) -> &'static str {
        "download.retry"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.retry(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;

    #[test]
    fn rejects_a_download_that_did_not_fail() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        assert!(RetryDownload::new(id).execute(&test.context()).is_err());
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Queued
        );
    }
}
