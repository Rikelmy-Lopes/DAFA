//! Command that adds a URL to the download queue.

use std::path::PathBuf;

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;

/// Adds one URL to the queue.
pub struct QueueDownload {
    url: String,
    destination: PathBuf,
}

impl QueueDownload {
    /// Creates the command with a validated destination chosen by the caller.
    pub fn new(url: impl Into<String>, destination: PathBuf) -> Self {
        Self {
            url: url.into(),
            destination,
        }
    }
}

impl Command for QueueDownload {
    fn id(&self) -> &'static str {
        "download.queue"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context
            .downloads
            .queue_download(&self.url, self.destination.clone())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;
    use crate::application::events::DomainEvent;
    use crate::application::ports::{DownloadStorage, PartialLayout};
    use crate::domain::download::DownloadState;
    use std::path::Path;

    #[test]
    fn adds_a_valid_url_without_starting_it() {
        let test = fixture();
        let command = QueueDownload::new("https://example.test/a.bin", PathBuf::from("a.bin"));

        command.execute(&test.context()).expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state(), DownloadState::Added);
        assert!(matches!(
            test.drain().as_slice(),
            [
                DomainEvent::DownloadQueued { .. },
                DomainEvent::QueueChanged
            ]
        ));
    }

    #[test]
    fn rejects_unsupported_scheme() {
        let test = fixture();
        let command = QueueDownload::new("ftp://example.test/a.bin", PathBuf::from("a.bin"));

        assert!(matches!(
            command.execute(&test.context()),
            Err(ApplicationError::UnsupportedScheme(_))
        ));
    }

    #[test]
    fn has_a_stable_id() {
        let command = QueueDownload::new("https://example.test", PathBuf::from("a"));
        assert_eq!(command.id(), "download.queue");
    }

    #[test]
    fn numbers_the_destination_when_the_file_exists() {
        let test = fixture();
        let destination = PathBuf::from("cat.png");
        test.storage
            .finalize(&destination, PartialLayout::Append)
            .expect("finalize");

        let command = QueueDownload::new("https://example.test/cat.png", destination);

        command.execute(&test.context()).expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].destination(), Path::new("cat-1.png"));
    }

    #[test]
    fn numbers_a_second_download_with_the_same_destination() {
        let test = fixture();
        QueueDownload::new("https://example.test/one.bin", PathBuf::from("file.bin"))
            .execute(&test.context())
            .expect("first");
        QueueDownload::new("https://example.test/two.bin", PathBuf::from("file.bin"))
            .execute(&test.context())
            .expect("second");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].destination(), Path::new("file.bin"));
        assert_eq!(downloads[1].destination(), Path::new("file-1.bin"));
    }

    #[test]
    fn preview_skips_tracked_downloads() {
        let test = fixture();
        QueueDownload::new("https://example.test/one.bin", PathBuf::from("file.bin"))
            .execute(&test.context())
            .expect("first");

        let available = test
            .service
            .available_destination(Path::new("file.bin"))
            .expect("available");

        assert_eq!(available, PathBuf::from("file-1.bin"));
    }
}
