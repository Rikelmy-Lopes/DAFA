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
        context.downloads.resume_async(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::pause_download::PauseDownload;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{
        fixture, fixture_with, fixture_with_timeout, wait_for_completion, wait_for_state, Fixture,
        Gate, GateTransport, GatedTransport, PanicOnceTransport,
    };
    use crate::application::config::Config;
    use crate::application::events::DomainEvent;
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::{Duration, Instant};

    /// Blocks until the service publishes the start event for the new run.
    ///
    /// A queued resume starts from the queue, so the event may be
    /// `DownloadStarted`. It is still emitted after the new cancellation flag
    /// is registered, so waiting on it proves the paused transfer is stale.
    fn wait_for_resumed(test: &Fixture) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match test.recv_event_timeout(remaining) {
                Ok(DomainEvent::DownloadResumed { .. } | DomainEvent::DownloadStarted { .. }) => {
                    return;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        panic!("download was never resumed");
    }

    #[test]
    fn rejects_an_added_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download(
                "https://example.test/a.bin",
                std::path::PathBuf::from("a.bin"),
            )
            .expect("added");

        assert!(ResumeDownload::new(id).execute(&test.context()).is_err());
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Added
        );
    }

    #[test]
    fn queues_a_resume_when_the_concurrency_limit_is_reached() {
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

        let result = ResumeDownload::new(first.clone()).execute(&test.context());
        assert!(result.is_ok());
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Queued
        );

        gate.release();
        first_worker.join().expect("join first").expect("first");
        second_worker.join().expect("join second").expect("second");
        third_worker.join().expect("join third").expect("third");
        wait_for_completion(&test, 3);

        // The pending resume runs as soon as one of the active transfers ends.
        let downloads = test.service.list_downloads().expect("list");
        assert!(downloads
            .iter()
            .all(|download| download.state() == DownloadState::Completed));
    }

    #[test]
    fn keeps_the_partial_file_when_the_resume_waits_for_the_pause_to_finish() {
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

        gate.release();
        wait_for_resumed(&test);
        start_worker.join().expect("join start").expect("start");
        resume_worker.join().expect("join resume").expect("resume");
        wait_for_state(&test, &id, DownloadState::Completed);

        let discarded = test.storage.discarded.lock().expect("lock");
        assert!(!discarded.iter().any(|path| path == &destination));
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );
    }

    #[test]
    fn pause_on_the_new_run_succeeds_after_the_old_transfer_ends() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let transport = Arc::new(GatedTransport::new(entered.clone(), release.clone()));
        let test = fixture_with(transport, Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let start_context = test.context();
        let start_id = id.clone();
        let start_worker =
            thread::spawn(move || StartDownload::new(start_id).execute(&start_context));
        entered.wait();

        PauseDownload::new(id.clone())
            .execute(&test.context())
            .expect("first pause");

        let resume_context = test.context();
        let resume_id = id.clone();
        let resume_worker =
            thread::spawn(move || ResumeDownload::new(resume_id).execute(&resume_context));

        // Release the paused transfer. Resume waits for its slot, then starts a
        // second transfer with a fresh cancellation flag.
        release.wait();
        entered.wait();

        PauseDownload::new(id)
            .execute(&test.context())
            .expect("second pause must find the new cancellation flag");

        release.wait();
        start_worker.join().expect("join start").expect("start");
        resume_worker.join().expect("join resume").expect("resume");

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Paused
        );
    }

    #[test]
    fn times_out_when_the_previous_transfer_never_returns() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with_timeout(
            Arc::new(GateTransport(gate.clone())),
            Config::default(),
            Duration::ZERO,
        );
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let start_context = test.context();
        let start_id = id.clone();
        let start_worker =
            thread::spawn(move || StartDownload::new(start_id).execute(&start_context));
        gate.wait_entered(1);
        PauseDownload::new(id.clone())
            .execute(&test.context())
            .expect("pause");

        let result = ResumeDownload::new(id.clone()).execute(&test.context());

        assert!(result.is_ok(), "a fire-and-forget resume reports no error");
        // Let the timed-out claim run before releasing the old transfer. The
        // download must stay queued and start once the slot is free.
        thread::sleep(Duration::from_millis(100));
        assert!(
            !test
                .logger
                .warnings()
                .iter()
                .any(|warning| warning.contains("skipped a queued start")),
            "a start that cannot reserve its slot must stay queued instead of being skipped"
        );
        gate.release();
        start_worker.join().expect("join start").expect("start");
        wait_for_completion(&test, 1);
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );
    }

    #[test]
    fn a_panicking_transfer_does_not_block_the_next_resume() {
        let test = fixture_with(Arc::new(PanicOnceTransport::default()), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let service = test.service.clone();
        let start_id = id.clone();
        let start_worker = thread::spawn(move || service.start(&start_id));
        assert!(start_worker.join().is_err());

        PauseDownload::new(id.clone())
            .execute(&test.context())
            .expect("pause");
        ResumeDownload::new(id.clone())
            .execute(&test.context())
            .expect("resume after panic");
        wait_for_state(&test, &id, DownloadState::Completed);

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );
    }
}
