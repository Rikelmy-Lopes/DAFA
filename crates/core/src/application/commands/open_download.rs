//! Command that opens a finished download with an external program.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::{DownloadId, DownloadState};

/// Opens the published file of one completed download.
pub struct OpenDownload {
    id: DownloadId,
}

impl OpenDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for OpenDownload {
    fn id(&self) -> &'static str {
        "download.open"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        let downloads = context.downloads.list_downloads()?;
        let download = downloads
            .iter()
            .find(|download| download.id() == &self.id)
            .ok_or(ApplicationError::DownloadNotFound)?;
        if download.state() != DownloadState::Completed {
            return Err(ApplicationError::DownloadNotCompleted);
        }
        Ok(context.opener.open(download.destination())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{fixture, wait_for_state};
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;

    #[test]
    fn opens_the_file_of_a_completed_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.img", PathBuf::from("a.img"))
            .expect("queued");
        StartDownload::new(id.clone())
            .execute(&test.context())
            .expect("start");
        wait_for_state(&test, &id, DownloadState::Completed);

        OpenDownload::new(id)
            .execute(&test.context())
            .expect("open");

        assert_eq!(test.opener.opened(), vec![PathBuf::from("a.jpg")]);
    }

    #[test]
    fn rejects_opening_a_download_that_has_not_finished() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        let result = OpenDownload::new(id).execute(&test.context());

        assert_eq!(result, Err(ApplicationError::DownloadNotCompleted));
        assert!(test.opener.opened().is_empty());
    }
}
