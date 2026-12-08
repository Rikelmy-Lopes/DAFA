//! Command that starts a queued download.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Starts one queued download.
pub struct StartDownload {
    id: DownloadId,
}

impl StartDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for StartDownload {
    fn id(&self) -> &'static str {
        "download.start"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.start(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;
    use crate::domain::download::DownloadState;
    use std::path::{Path, PathBuf};

    #[test]
    fn completes_a_transfer() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let command = StartDownload::new(id.clone());

        command.execute(&test.context()).expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].state(), DownloadState::Completed);
        assert_eq!(downloads[0].downloaded(), 10);
    }

    #[test]
    fn starts_a_second_download_after_the_first_completes() {
        let test = fixture();
        let first = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let second = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("queued");
        StartDownload::new(first)
            .execute(&test.context())
            .expect("first");

        assert!(StartDownload::new(second).execute(&test.context()).is_ok());
    }

    #[test]
    fn completed_transfer_uses_the_detected_extension() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/image", PathBuf::from("image.img"))
            .expect("queued");

        StartDownload::new(id)
            .execute(&test.context())
            .expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(
            downloads[0].destination(),
            std::path::Path::new("image.jpg")
        );
    }

    #[test]
    fn completed_transfer_keeps_a_confirmed_extension() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/archive", PathBuf::from("archive.rar"))
            .expect("queued");

        StartDownload::new(id)
            .execute(&test.context())
            .expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(
            downloads[0].destination(),
            std::path::Path::new("archive.rar")
        );
    }

    #[test]
    fn extension_correction_avoids_a_tracked_destination() {
        let test = fixture();
        let first = test
            .service
            .queue_download("https://example.test/first", PathBuf::from("file.jpg"))
            .expect("first");
        StartDownload::new(first)
            .execute(&test.context())
            .expect("first");

        let second = test
            .service
            .queue_download("https://example.test/second", PathBuf::from("file.bin"))
            .expect("second");
        StartDownload::new(second)
            .execute(&test.context())
            .expect("second");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].destination(), Path::new("file.jpg"));
        assert_eq!(downloads[1].destination(), Path::new("file-1.jpg"));
    }
}
