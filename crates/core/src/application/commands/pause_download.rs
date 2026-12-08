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
    use crate::domain::download::DownloadState;
    use crate::domain::errors::DomainError;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};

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
}
