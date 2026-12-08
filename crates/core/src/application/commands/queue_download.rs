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
    use crate::domain::download::DownloadState;

    #[test]
    fn queues_a_valid_url() {
        let test = fixture();
        let command = QueueDownload::new("https://example.test/a.bin", PathBuf::from("a.bin"));

        command.execute(&test.context()).expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state(), DownloadState::Queued);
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
}
