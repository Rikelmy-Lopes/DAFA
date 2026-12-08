//! Command that resumes a paused download.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Resumes one paused download.
pub struct ResumeDownload {
    id: DownloadId,
}

impl ResumeDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for ResumeDownload {
    fn id(&self) -> &'static str {
        "download.resume"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.resume(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;

    #[test]
    fn rejects_a_download_that_is_not_paused() {
        let test = fixture();
        let id = test
            .service
            .queue_download(
                "https://example.test/a.bin",
                std::path::PathBuf::from("a.bin"),
            )
            .expect("queued");

        assert!(ResumeDownload::new(id).execute(&test.context()).is_err());
    }
}
