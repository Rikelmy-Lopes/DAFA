//! Command that removes a download and its files.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Removes one non-running download.
pub struct RemoveDownload {
    id: DownloadId,
}

impl RemoveDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for RemoveDownload {
    fn id(&self) -> &'static str {
        "download.remove"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.remove(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;
    use std::path::PathBuf;

    #[test]
    fn removes_a_queued_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        RemoveDownload::new(id)
            .execute(&test.context())
            .expect("execute");

        assert!(test.service.list_downloads().expect("list").is_empty());
    }
}
