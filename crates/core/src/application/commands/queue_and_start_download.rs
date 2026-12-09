//! Command that adds a URL to the queue and starts it when capacity allows.

use std::path::PathBuf;

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;

/// Adds one URL to the queue and starts it immediately when the queue is not full.
pub struct QueueAndStartDownload {
    url: String,
    destination: PathBuf,
}

impl QueueAndStartDownload {
    /// Creates the command with a validated destination chosen by the caller.
    pub fn new(url: impl Into<String>, destination: PathBuf) -> Self {
        Self {
            url: url.into(),
            destination,
        }
    }
}

impl Command for QueueAndStartDownload {
    fn id(&self) -> &'static str {
        "download.queue_and_start"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        let id = context
            .downloads
            .queue_download(&self.url, self.destination.clone())?;
        match context.downloads.start(&id) {
            Ok(()) => Ok(()),
            // The download stays queued when the concurrency limit is reached.
            Err(ApplicationError::ConcurrencyLimitReached) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;
    use crate::application::commands::test_support::{fixture, fixture_with, Gate, GateTransport};
    use crate::application::config::Config;
    use crate::domain::download::DownloadState;

    #[test]
    fn queues_and_starts_a_valid_url() {
        let test = fixture();

        QueueAndStartDownload::new("https://example.test/a.bin", PathBuf::from("a.bin"))
            .execute(&test.context())
            .expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state(), DownloadState::Completed);
    }

    #[test]
    fn leaves_the_download_queued_when_the_limit_is_reached() {
        let gate = Arc::new(Gate::default());
        let config = Config {
            max_concurrent_downloads: 1,
            ..Config::default()
        };
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), config);
        let first =
            QueueAndStartDownload::new("https://example.test/one.bin", PathBuf::from("one.bin"));
        let worker = {
            let context = test.context();
            thread::spawn(move || first.execute(&context))
        };
        gate.wait_entered(1);

        QueueAndStartDownload::new("https://example.test/two.bin", PathBuf::from("two.bin"))
            .execute(&test.context())
            .expect("second");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[1].state(), DownloadState::Queued);

        gate.release();
        worker.join().expect("join").expect("first");
    }

    #[test]
    fn rejects_unsupported_scheme() {
        let test = fixture();

        assert!(matches!(
            QueueAndStartDownload::new("ftp://example.test/a.bin", PathBuf::from("a.bin"))
                .execute(&test.context()),
            Err(ApplicationError::UnsupportedScheme(_))
        ));
    }

    #[test]
    fn has_a_stable_id() {
        let command = QueueAndStartDownload::new("https://example.test", PathBuf::from("a"));
        assert_eq!(command.id(), "download.queue_and_start");
    }
}
