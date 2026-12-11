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
    use crate::application::commands::cancel_download::CancelDownload;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{
        fixture, fixture_with, wait_until, Gate, GateTransport,
    };
    use crate::application::config::Config;
    use crate::application::errors::ApplicationError;
    use crate::domain::download::DownloadState;
    use crate::domain::errors::DomainError;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;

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

    #[test]
    fn rejects_removing_a_running_download() {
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

        let result = RemoveDownload::new(id).execute(&test.context());

        assert!(matches!(
            result,
            Err(ApplicationError::Domain(DomainError::InvalidTransition {
                from: DownloadState::Running,
                to: DownloadState::Cancelled,
                ..
            }))
        ));
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Running
        );
        gate.release();
        worker.join().expect("join").expect("start");
    }

    #[test]
    fn a_stale_transfer_discards_its_partial_file_after_remove() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let destination = PathBuf::from("a.bin");
        let context = test.context();
        let worker_id = id.clone();
        let worker = thread::spawn(move || StartDownload::new(worker_id).execute(&context));
        gate.wait_entered(1);

        CancelDownload::new(id.clone())
            .execute(&test.context())
            .expect("cancel");
        RemoveDownload::new(id)
            .execute(&test.context())
            .expect("remove");
        assert_eq!(test.storage.discarded.lock().expect("lock").len(), 1);

        gate.release();
        worker.join().expect("join").expect("start");
        wait_until(
            || {
                test.storage
                    .discarded
                    .lock()
                    .expect("lock")
                    .iter()
                    .filter(|path| path.as_path() == destination)
                    .count()
                    >= 2
            },
            "remove and the stale transfer to both discard",
        );

        let discarded = test.storage.discarded.lock().expect("lock");
        assert_eq!(
            discarded
                .iter()
                .filter(|path| path.as_path() == destination)
                .count(),
            2,
            "remove and the stale transfer must both discard"
        );
    }
}
