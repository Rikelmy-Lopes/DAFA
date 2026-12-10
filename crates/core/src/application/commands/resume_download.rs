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
    use crate::application::commands::pause_download::PauseDownload;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{
        fixture, fixture_with, Fixture, Gate, GateTransport,
    };
    use crate::application::config::Config;
    use crate::application::errors::ApplicationError;
    use crate::application::events::DomainEvent;
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Blocks until the service publishes the resumed event for the download.
    ///
    /// The event is emitted after the new cancellation flag is registered, so
    /// waiting on it proves the paused transfer is already stale.
    fn wait_for_resumed(test: &Fixture) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if test
                .drain()
                .iter()
                .any(|event| matches!(event, DomainEvent::DownloadResumed { .. }))
            {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("download was never resumed");
    }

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

    #[test]
    fn rejects_a_resume_when_the_concurrency_limit_is_reached() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(
            Arc::new(GateTransport(gate.clone())),
            Config {
                max_concurrent_downloads: 2,
                ..Config::default()
            },
        );
        let first = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("first");
        let second = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("second");
        let third = test
            .service
            .queue_download("https://example.test/c.bin", PathBuf::from("c.bin"))
            .expect("third");

        let first_context = test.context();
        let first_worker_id = first.clone();
        let first_worker =
            thread::spawn(move || StartDownload::new(first_worker_id).execute(&first_context));
        let second_context = test.context();
        let second_worker =
            thread::spawn(move || StartDownload::new(second).execute(&second_context));
        gate.wait_entered(2);

        PauseDownload::new(first.clone())
            .execute(&test.context())
            .expect("pause");

        let third_context = test.context();
        let third_worker = thread::spawn(move || StartDownload::new(third).execute(&third_context));
        gate.wait_entered(3);

        let result = ResumeDownload::new(first).execute(&test.context());
        assert!(matches!(
            result,
            Err(ApplicationError::ConcurrencyLimitReached)
        ));

        gate.release();
        first_worker.join().expect("join first").expect("first");
        second_worker.join().expect("join second").expect("second");
        third_worker.join().expect("join third").expect("third");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].state(), DownloadState::Paused);
        assert_eq!(downloads[1].state(), DownloadState::Completed);
        assert_eq!(downloads[2].state(), DownloadState::Completed);
    }

    #[test]
    fn keeps_the_partial_file_when_resumed_before_the_paused_transfer_ends() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let destination = PathBuf::from("a.bin");
        let start_context = test.context();
        let start_id = id.clone();
        let start_worker =
            thread::spawn(move || StartDownload::new(start_id).execute(&start_context));
        gate.wait_entered(1);

        PauseDownload::new(id.clone())
            .execute(&test.context())
            .expect("pause");

        let resume_context = test.context();
        let resume_id = id.clone();
        let resume_worker =
            thread::spawn(move || ResumeDownload::new(resume_id).execute(&resume_context));
        // Resume wins the state race before the paused transfer returns.
        wait_for_resumed(&test);

        gate.release();
        start_worker.join().expect("join start").expect("start");
        resume_worker.join().expect("join resume").expect("resume");

        let discarded = test.storage.discarded.lock().expect("lock");
        assert!(!discarded.iter().any(|path| path == &destination));
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );
    }
}
