//! Command that cancels a download.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Cancels one download.
pub struct CancelDownload {
    id: DownloadId,
}

impl CancelDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for CancelDownload {
    fn id(&self) -> &'static str {
        "download.cancel"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.cancel(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;

    #[test]
    fn cancels_a_queued_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        CancelDownload::new(id)
            .execute(&test.context())
            .expect("execute");

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Cancelled
        );
        assert_eq!(test.storage.discarded.lock().expect("lock").len(), 1);
    }
}
