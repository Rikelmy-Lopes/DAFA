//! Command that returns a failed download to the queue and starts it again.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Requeues one failed download and starts the transfer again.
pub struct RetryAndStartDownload {
    id: DownloadId,
}

impl RetryAndStartDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for RetryAndStartDownload {
    fn id(&self) -> &'static str {
        "download.retry_and_start"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.retry(&self.id)?;
        context.downloads.start_async(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{fixture, fixture_with, wait_for_state};
    use crate::application::config::Config;
    use crate::application::ports::{
        DownloadTransport, TransferOutcome, TransferRequest, TransportError,
    };
    use crate::domain::download::DownloadState;

    /// Fails the first transfer and completes every later one.
    #[derive(Default)]
    struct FailOnceTransport {
        calls: AtomicUsize,
    }

    impl DownloadTransport for FailOnceTransport {
        fn download(
            &self,
            request: &TransferRequest,
            on_progress: &mut dyn FnMut(u64, Option<u64>),
            _cancelled: &dyn Fn() -> bool,
        ) -> Result<TransferOutcome, TransportError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(TransportError::HttpStatus(404));
            }
            on_progress(10, Some(10));
            Ok(TransferOutcome {
                downloaded: 10,
                total: Some(10),
                extension: Some("jpg".to_owned()),
                destination: request.destination.clone(),
            })
        }
    }

    #[test]
    fn restarts_a_failed_download() {
        let test = fixture_with(Arc::new(FailOnceTransport::default()), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        StartDownload::new(id.clone())
            .execute(&test.context())
            .expect("first start");
        wait_for_state(&test, &id, DownloadState::Failed);

        RetryAndStartDownload::new(id.clone())
            .execute(&test.context())
            .expect("retry");
        wait_for_state(&test, &id, DownloadState::Completed);

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );
    }

    #[test]
    fn rejects_a_download_that_did_not_fail() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        assert!(RetryAndStartDownload::new(id)
            .execute(&test.context())
            .is_err());
    }

    #[test]
    fn has_a_stable_id() {
        let id = DownloadId::new("dl-1").expect("valid id");

        assert_eq!(
            RetryAndStartDownload::new(id).id(),
            "download.retry_and_start"
        );
    }
}
