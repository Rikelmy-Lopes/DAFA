//! Graceful shutdown: stop new work, drain active transfers and persist the list.

use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadState;

use super::model::DownloadService;
use super::transfer::StopIntent;

impl DownloadService {
    /// Stops new work, waits for active transfers and saves the download list.
    ///
    /// Active transfers keep their partial files. Their downloads move to paused,
    /// which is the state a restart restores anyway, so no work is lost.
    pub fn shutdown(&self) -> Result<(), ApplicationError> {
        self.inner.stopping.store(true, Ordering::SeqCst);
        let slots = {
            let mut state = self.state()?;
            state.pending.clear();
            drop(state);
            let controls = self.controls()?;
            for control in controls.values() {
                control.stop(StopIntent::Keep);
            }
            self.transfers()?.values().cloned().collect::<Vec<_>>()
        };
        self.wait_for_idle(&slots);
        self.pause_running();
        self.persist();
        Ok(())
    }

    fn wait_for_idle(&self, slots: &[std::sync::Arc<super::transfer::TransferSlot>]) {
        let start = Instant::now();
        let timeout = self.inner.ports.transfer_wait_timeout;
        for slot in slots {
            let remaining = timeout.saturating_sub(start.elapsed());
            if !slot.wait_idle(remaining) {
                self.inner
                    .ports
                    .logger
                    .warn("a transfer did not stop before shutdown completed");
                return;
            }
        }
    }

    fn pause_running(&self) {
        let now = self.now();
        let Ok(mut state) = self.state() else {
            self.inner
                .ports
                .logger
                .warn("could not pause downloads during shutdown");
            return;
        };
        for download in state.downloads.values_mut() {
            if download.state() != DownloadState::Running {
                continue;
            }
            download.stop_timing(now);
            if let Err(error) = download.pause() {
                self.inner.ports.logger.warn(&format!(
                    "could not pause a download during shutdown: {error}"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use crate::application::commands::test_support::{fixture, fixture_with};
    use crate::application::config::Config;
    use crate::application::errors::ApplicationError;
    use crate::application::ports::{
        DownloadTransport, TransferOutcome, TransferRequest, TransportError,
    };
    use crate::domain::download::DownloadState;

    /// Blocks until the transfer observes the cancellation flag.
    struct PollingTransport {
        entered: Sender<()>,
    }

    impl DownloadTransport for PollingTransport {
        fn download(
            &self,
            _request: &TransferRequest,
            _on_progress: &mut dyn FnMut(u64, Option<u64>),
            cancelled: &dyn Fn() -> bool,
        ) -> Result<TransferOutcome, TransportError> {
            let _ = self.entered.send(());
            for _ in 0..5000 {
                if cancelled() {
                    return Err(TransportError::Cancelled);
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(TransportError::Network(
                "transfer did not observe cancellation".to_owned(),
            ))
        }
    }

    fn entered() -> (Sender<()>, Receiver<()>) {
        mpsc::channel()
    }

    #[test]
    fn shutdown_stops_an_active_transfer_and_pauses_it() {
        let (sender, receiver) = entered();
        let test = fixture_with(
            Arc::new(PollingTransport { entered: sender }),
            Config::default(),
        );
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let service = test.service.clone();
        let worker = thread::spawn(move || service.start(&id));
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("transfer entered");

        test.service.shutdown().expect("shutdown");
        worker.join().expect("join").expect("start");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state(), DownloadState::Paused);
    }

    #[test]
    fn shutdown_rejects_new_starts() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        test.service.shutdown().expect("shutdown");

        assert_eq!(test.service.start(&id), Err(ApplicationError::ShuttingDown));
    }
}
