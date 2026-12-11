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
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{
        fixture, fixture_with, fixture_with_clock, wait_until, CompletionClock,
        CompletionTransport, Gate, GateTransport,
    };
    use crate::application::config::Config;
    use crate::domain::download::DownloadState;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn cancels_a_running_download_and_discards_the_partial_file() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let context = test.context();
        let worker_id = id.clone();
        let worker = thread::spawn(move || StartDownload::new(worker_id).execute(&context));
        gate.wait_entered(1);
        CancelDownload::new(id)
            .execute(&test.context())
            .expect("cancel");
        gate.release();
        worker.join().expect("join").expect("start");
        let destination = PathBuf::from("a.bin");
        wait_until(
            || {
                test.storage
                    .discarded
                    .lock()
                    .expect("lock")
                    .iter()
                    .any(|path| path == &destination)
            },
            "the cancelled transfer to discard its partial file",
        );

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Cancelled);
        assert!(test
            .storage
            .discarded
            .lock()
            .expect("lock")
            .iter()
            .any(|path| path.as_path() == download.destination()));
    }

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

    #[test]
    fn cancelling_during_completion_discards_the_published_file() {
        let release = Arc::new(Gate::default());
        let clock = Arc::new(CompletionClock::new(release.clone()));
        let transport = Arc::new(CompletionTransport::new(clock.clone()));
        let test = fixture_with_clock(transport, Config::default(), clock);
        let id = test
            .service
            .queue_download("https://example.test/a.jpg", PathBuf::from("a.jpg"))
            .expect("queued");
        let context = test.context();
        let worker_id = id.clone();
        let worker = thread::spawn(move || StartDownload::new(worker_id).execute(&context));
        release.wait_entered(1);

        CancelDownload::new(id.clone())
            .execute(&test.context())
            .expect("cancel");
        release.release();
        worker.join().expect("join").expect("start");
        wait_until(
            || {
                test.storage
                    .discarded
                    .lock()
                    .expect("lock")
                    .iter()
                    .any(|path| path.as_path() == Path::new("a.jpg"))
            },
            "the cancelled completion to discard the published file",
        );

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Cancelled);
        assert!(
            test.storage
                .discarded
                .lock()
                .expect("lock")
                .iter()
                .any(|path| path.as_path() == download.destination()),
            "cancelling must discard the published file"
        );
    }
}
