//! Command that pauses a running download.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Pauses one running download.
pub struct PauseDownload {
    id: DownloadId,
}

impl PauseDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for PauseDownload {
    fn id(&self) -> &'static str {
        "download.pause"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.pause(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{
        fixture, fixture_with, Gate, GateTransport, GatedTransport,
    };
    use crate::application::config::Config;
    use crate::application::errors::ApplicationError;
    use crate::application::ports::{DownloadTransport, TransferOutcome, TransferRequest};
    use crate::domain::download::DownloadState;
    use crate::domain::errors::DomainError;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc, Barrier, Mutex};
    use std::time::Duration;

    /// Waits for cancellation, reports it, then blocks until the test releases it.
    struct ObservingTransport {
        entered: mpsc::Sender<()>,
        observed: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl DownloadTransport for ObservingTransport {
        fn download(
            &self,
            _request: &TransferRequest,
            _on_progress: &mut dyn FnMut(u64, Option<u64>),
            cancelled: &dyn Fn() -> bool,
        ) -> Result<TransferOutcome, crate::application::ports::TransportError> {
            self.entered.send(()).expect("entered");
            while !cancelled() {
                std::thread::yield_now();
            }
            self.observed.send(()).expect("observe");
            self.release.lock().expect("lock").recv().expect("release");
            Err(crate::application::ports::TransportError::Cancelled)
        }
    }

    #[test]
    fn rejects_a_queued_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        let result = PauseDownload::new(id).execute(&test.context());

        assert!(matches!(
            result,
            Err(ApplicationError::Domain(DomainError::InvalidTransition {
                from: DownloadState::Queued,
                to: DownloadState::Paused,
                ..
            }))
        ));
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Queued
        );
    }

    #[test]
    fn pauses_a_running_download() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let transport = Arc::new(GatedTransport::new(entered.clone(), release.clone()));
        let test = fixture_with(transport, Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let context = test.context();
        let worker_id = id.clone();
        let worker = std::thread::spawn(move || {
            StartDownload::new(worker_id)
                .execute(&context)
                .expect("start");
        });

        entered.wait();
        PauseDownload::new(id)
            .execute(&test.context())
            .expect("pause");
        release.wait();
        worker.join().expect("join");

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Paused
        );
    }

    #[test]
    fn keeps_the_partial_file_when_paused() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let context = test.context();
        let worker_id = id.clone();
        let worker = std::thread::spawn(move || StartDownload::new(worker_id).execute(&context));
        gate.wait_entered(1);
        PauseDownload::new(id.clone())
            .execute(&test.context())
            .expect("pause");
        gate.release();
        worker.join().expect("join").expect("start");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Paused);
        assert!(!test
            .storage
            .discarded
            .lock()
            .expect("lock")
            .iter()
            .any(|path| path.as_path() == download.destination()));
    }

    #[test]
    fn sets_the_paused_state_before_the_worker_observes_the_flag() {
        let (entered, entered_rx) = mpsc::channel();
        let (observed, observed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let transport = Arc::new(ObservingTransport {
            entered,
            observed,
            release: Mutex::new(release_rx),
        });
        let test = fixture_with(transport, Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let start_context = test.context();
        let start_id = id.clone();
        let start_worker =
            std::thread::spawn(move || StartDownload::new(start_id).execute(&start_context));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker entered the transfer");

        let pause_context = test.context();
        let pause_worker =
            std::thread::spawn(move || PauseDownload::new(id).execute(&pause_context));

        observed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker observed the flag");
        let state = test.service.list_downloads().expect("list")[0].state();
        release_tx.send(()).expect("release");
        pause_worker.join().expect("join pause").expect("pause");
        start_worker.join().expect("join start").expect("start");

        assert_eq!(state, DownloadState::Paused);
    }
}
