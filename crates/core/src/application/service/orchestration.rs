//! Transfer orchestration: claiming pending work and running one download.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::application::config::LogLevel;
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::application::ports::TransferRequest;
use crate::domain::download::{DownloadId, DownloadState};

use super::extension::corrected_path;
use super::helpers::{ensure_expected_state, has_capacity};
use super::model::{DownloadService, PendingAction, PendingStart};
use super::transfer::{ActiveTransfer, StartedTransfer, StopIntent, TransferControl, TransferSlot};

/// One pending download that has been taken and reserved for a transfer.
#[derive(Clone)]
struct ClaimedTransfer {
    id: DownloadId,
    action: PendingAction,
    control: Arc<TransferControl>,
    slot: Arc<TransferSlot>,
}

impl DownloadService {
    /// Moves a download into the running state and reserves its transfer slot.
    ///
    /// Returns `None` when no capacity is free, so the caller can queue it instead.
    pub(super) fn begin(
        &self,
        id: &DownloadId,
        action: PendingAction,
    ) -> Result<Option<StartedTransfer>, ApplicationError> {
        let (destination, total) = {
            let state = self.state()?;
            if self.stopping() {
                return Err(ApplicationError::ShuttingDown);
            }
            let download = state
                .downloads
                .get(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            ensure_expected_state(id, download.state(), action)?;
            if !has_capacity(&state) {
                return Ok(None);
            }
            (download.destination().to_path_buf(), download.total())
        };
        // The partial file is the only authoritative source of progress: the
        // saved value is stale when the file was deleted between runs. Read it
        // when the transfer begins, never at startup.
        let present = self.inner.ports.storage.existing_len(&destination)?;
        let present = total.map_or(present, |limit| present.min(limit));
        let slot = self.idle_transfer_slot(id)?;
        let control = Arc::new(TransferControl::new());
        let now = self.now();
        {
            let mut state = self.state()?;
            if !has_capacity(&state) {
                return Ok(None);
            }
            let current = state
                .downloads
                .get(id)
                .ok_or(ApplicationError::DownloadNotFound)?
                .state();
            ensure_expected_state(id, current, action)?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            ensure_expected_state(id, download.state(), action)?;
            download.reset_progress(present)?;
            download.begin_timing(now);
            // Register and activate together so pause cannot observe a running
            // download without a cancellation flag. The state lock is held, so
            // pause cannot interleave between the transition and the controls.
            self.controls()?.insert(id.clone(), control.clone());
            slot.begin();
            match action {
                PendingAction::Start => download.start()?,
                PendingAction::Resume => download.resume()?,
            }
        }
        Ok(Some((control, slot)))
    }

    /// Publishes the start event and runs one transfer to completion.
    pub(super) fn run_started(
        &self,
        id: &DownloadId,
        action: PendingAction,
        control: Arc<TransferControl>,
        slot: Arc<TransferSlot>,
    ) -> Result<(), ApplicationError> {
        self.persist();
        let event = match action {
            PendingAction::Start => {
                self.log_download(LogLevel::Info, id, "started", "download started");
                DomainEvent::DownloadStarted { id: id.clone() }
            }
            PendingAction::Resume => {
                self.log_download(LogLevel::Info, id, "resumed", "download resumed");
                DomainEvent::DownloadResumed { id: id.clone() }
            }
        };
        self.emit(event);
        self.run_transfer(id, control, slot)
    }

    /// Takes the next pending download when capacity allows.
    fn claim_next(&self) -> Result<Option<ClaimedTransfer>, ApplicationError> {
        // Hold the claim lock across the pop and the start reservation. Two
        // pumps must not pop different entries and then race their starts:
        // the later FIFO entry could otherwise reserve the slot first.
        let _claim = self.claim_lock()?;
        loop {
            let next = {
                let mut state = self.state()?;
                if self.stopping() {
                    return Ok(None);
                }
                let Some(front) = state.pending.front().cloned() else {
                    return Ok(None);
                };
                if !has_capacity(&state) {
                    return Ok(None);
                }
                state.pending.pop_front();
                front
            };
            match self.begin(&next.id, next.action) {
                Ok(Some((control, slot))) => {
                    return Ok(Some(ClaimedTransfer {
                        id: next.id,
                        action: next.action,
                        control,
                        slot,
                    }));
                }
                Ok(None) => {
                    // Another transfer took the last slot after the peek.
                    if self.requeue_if_waiting(&next) {
                        return Ok(None);
                    }
                    // The download changed while begin reported no capacity.
                    self.inner.ports.logger.debug(&format!(
                        "dropped a queued start for {} after it left the queue",
                        next.id.as_str()
                    ));
                }
                Err(error) => {
                    // A failed start can mean the entry is obsolete (cancelled,
                    // removed or paused elsewhere) or that it could not start
                    // right now. Only the first may be dropped; otherwise keep
                    // it queued so a later pump or a freed slot can retry.
                    if self.requeue_if_waiting(&next) {
                        self.inner.ports.logger.debug(&format!(
                            "deferred a queued start for {}: {error}",
                            next.id.as_str()
                        ));
                        return Ok(None);
                    }
                    self.inner
                        .ports
                        .logger
                        .warn(&format!("skipped a queued start: {error}"));
                }
            }
        }
    }

    /// Puts a failed claim back at the front when its download is still waiting.
    ///
    /// Returns false when the download is gone or no longer accepts the action,
    /// which means the claim is obsolete and may be discarded.
    fn requeue_if_waiting(&self, next: &PendingStart) -> bool {
        let Ok(mut state) = self.state() else {
            return false;
        };
        if state.pending.iter().any(|pending| pending.id == next.id) {
            // A concurrent request already re-queued this download.
            return true;
        }
        let Some(download) = state.downloads.get(&next.id) else {
            return false;
        };
        if ensure_expected_state(&next.id, download.state(), next.action).is_err() {
            return false;
        }
        state.pending.push_front(next.clone());
        true
    }

    /// Starts every pending download that fits the limit, on its own worker thread.
    ///
    /// The caller keeps control, so a capacity change (for example raising the
    /// concurrency limit) does not block on the transfers it releases.
    pub(super) fn pump(&self) {
        let handles = self.schedule_pending();
        // Dropping the handles detaches the workers. Each one pumps again when its
        // transfer ends, so the remaining waiting downloads are never stranded.
        drop(handles);
    }

    /// Starts pending downloads and waits until the ones it released have finished.
    ///
    /// A start requested by the user keeps its blocking contract: when it returns,
    /// every download it released has reached a final state.
    pub(super) fn pump_and_wait(&self) {
        for handle in self.schedule_pending() {
            if handle.join().is_err() {
                self.inner.ports.logger.error("a download worker panicked");
            }
        }
    }

    /// Claims and starts every pending download that fits the limit.
    fn schedule_pending(&self) -> Vec<JoinHandle<()>> {
        let mut handles = Vec::new();
        while let Ok(Some(claimed)) = self.claim_next() {
            let worker = self.clone();
            let fallback = claimed.clone();
            let spawned = thread::Builder::new()
                .name(format!("download-{}", claimed.id.as_str()))
                .spawn(move || worker.run_claimed(claimed));
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    self.inner
                        .ports
                        .logger
                        .error(&format!("could not spawn a download worker: {error}"));
                    // The download is already reserved as running, so run it here
                    // instead of leaving a slot that never ends.
                    self.run_claimed(fallback);
                }
            }
        }
        handles
    }

    /// Runs one claimed transfer, then releases the next waiting downloads.
    fn run_claimed(&self, claimed: ClaimedTransfer) {
        if let Err(error) =
            self.run_started(&claimed.id, claimed.action, claimed.control, claimed.slot)
        {
            self.inner
                .ports
                .logger
                .error(&format!("could not run a queued download: {error}"));
        }
        self.pump_and_wait();
    }

    fn run_transfer(
        &self,
        id: &DownloadId,
        control: Arc<TransferControl>,
        slot: Arc<TransferSlot>,
    ) -> Result<(), ApplicationError> {
        let _active = ActiveTransfer::new(slot);
        // Read the configuration before locking state. `apply_config` locks the
        // configuration before state, so holding both here would invert the order.
        let segment_count = self
            .inner
            .config
            .read()
            .map_err(|_| ApplicationError::LockPoisoned)?
            .segment_count;
        let request = {
            let state = self.state()?;
            let download = state
                .downloads
                .get(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            TransferRequest {
                url: download.url().to_owned(),
                destination: download.destination().to_path_buf(),
                segment_count,
                download_id: id.clone(),
                bandwidth: Arc::clone(&self.inner.bandwidth),
            }
        };
        let cancellation = control.clone();
        let cancelled = move || cancellation.stopped();
        let result = self.inner.ports.transport.download(
            &request,
            &mut |downloaded, total| {
                if let Err(error) = self.record_progress(id, downloaded, total) {
                    self.inner.ports.logger.warn(&format!(
                        "could not record progress for {}: {error}",
                        id.as_str()
                    ));
                }
            },
            &cancelled,
        );

        let current = self.controls()?.get(id).cloned();
        match current {
            Some(current) if Arc::ptr_eq(&current, &control) => {
                // Keep the control entry until the final state transition, so a
                // pause or cancel that arrives now still finds it.
            }
            Some(_) => {
                // A newer run owns the download (pause then resume): leave the
                // partial file for it.
                return Ok(());
            }
            None => {
                // The registry entry was removed. This run still owns its bytes.
                self.inner.ports.storage.discard(&request.destination)?;
                return Ok(());
            }
        }

        if control.stopped() {
            if control.intent() == StopIntent::Discard {
                self.inner.ports.storage.discard(&request.destination)?;
            }
            self.controls()?.remove(id);
            return Ok(());
        }

        match result {
            Ok(outcome) => {
                let destination =
                    self.publish_extension(&outcome.destination, outcome.extension.as_deref());
                self.finish_completed(
                    id,
                    &destination,
                    &control,
                    outcome.downloaded,
                    outcome.total,
                )
            }
            Err(error) => self.finish_failed(id, &control, error.to_string()),
        }
    }

    /// Renames the published file when the detected type disagrees with its name.
    fn publish_extension(&self, destination: &Path, extension: Option<&str>) -> PathBuf {
        let Some(target) = corrected_path(destination, extension) else {
            return destination.to_path_buf();
        };
        let reserved = match self.tracked_destinations() {
            Ok(reserved) => reserved,
            Err(error) => {
                self.inner
                    .ports
                    .logger
                    .warn(&format!("could not read the download list: {error}"));
                return destination.to_path_buf();
            }
        };
        let target = match self
            .inner
            .ports
            .storage
            .unique_destination(&target, &reserved)
        {
            Ok(target) => target,
            Err(error) => {
                self.inner
                    .ports
                    .logger
                    .warn(&format!("could not choose a file name: {error}"));
                return destination.to_path_buf();
            }
        };
        match self.inner.ports.storage.rename(destination, &target) {
            Ok(published) => published,
            Err(error) => {
                self.inner
                    .ports
                    .logger
                    .warn(&format!("could not apply file extension: {error}"));
                destination.to_path_buf()
            }
        }
    }

    fn finish_completed(
        &self,
        id: &DownloadId,
        destination: &Path,
        control: &TransferControl,
        downloaded: u64,
        total: Option<u64>,
    ) -> Result<(), ApplicationError> {
        let now = self.now();
        let mut abandoned = None;
        let completed = {
            let mut state = self.state()?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            if download.state() != DownloadState::Running || control.stopped() {
                // A pause or cancel won the race after the transport returned.
                if control.intent() == StopIntent::Discard {
                    abandoned = Some(destination.to_path_buf());
                }
                self.controls()?.remove(id);
                false
            } else {
                // Completion progress is authoritative: clamp it instead of
                // rejecting, so published bytes always reach a final state.
                let published = total.map_or(downloaded, |limit| downloaded.min(limit));
                let published = published.max(download.downloaded());
                let _ = download.record_progress(published, total);
                download.stop_timing(now);
                download.set_destination(destination.to_path_buf());
                download.complete()?;
                self.controls()?.remove(id);
                true
            }
        };
        if let Some(destination) = abandoned {
            self.inner.ports.storage.discard(&destination)?;
            return Ok(());
        }
        if !completed {
            return Ok(());
        }
        self.drop_transfer_slot(id)?;
        self.persist();
        self.log_download(LogLevel::Info, id, "completed", "download completed");
        self.emit(DomainEvent::DownloadCompleted { id: id.clone() });
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }

    fn finish_failed(
        &self,
        id: &DownloadId,
        control: &TransferControl,
        message: String,
    ) -> Result<(), ApplicationError> {
        let now = self.now();
        let mut abandoned = None;
        let failed = {
            let mut state = self.state()?;
            let Some(download) = state.downloads.get_mut(id) else {
                self.controls()?.remove(id);
                return Ok(());
            };
            if download.state() != DownloadState::Running || control.stopped() {
                if control.intent() == StopIntent::Discard {
                    abandoned = Some(download.destination().to_path_buf());
                }
                self.controls()?.remove(id);
                false
            } else {
                download.stop_timing(now);
                download.fail(message.clone())?;
                self.controls()?.remove(id);
                true
            }
        };
        if let Some(destination) = abandoned {
            self.inner.ports.storage.discard(&destination)?;
            return Ok(());
        }
        if !failed {
            return Ok(());
        }
        self.persist();
        self.log_download(
            LogLevel::Error,
            id,
            "failed",
            &format!("download failed: {message}"),
        );
        self.emit(DomainEvent::DownloadFailed {
            id: id.clone(),
            message,
        });
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }

    fn record_progress(
        &self,
        id: &DownloadId,
        downloaded: u64,
        total: Option<u64>,
    ) -> Result<(), ApplicationError> {
        let mut state = self.state()?;
        let Some(download) = state.downloads.get_mut(id) else {
            return Ok(());
        };
        if download.state() != DownloadState::Running {
            return Ok(());
        }
        download.record_progress(downloaded, total)?;
        let url = download.url().to_owned();
        drop(state);
        self.emit(DomainEvent::DownloadProgress {
            id: id.clone(),
            downloaded,
            total,
        });
        let total_label = total
            .map(|bytes| bytes.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        self.inner.ports.logger.download(
            LogLevel::Trace,
            id.as_str(),
            &url,
            "progress",
            &format!("download progress: {downloaded} of {total_label} bytes"),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::{
        fixture_with, fixture_with_timeout, wait_for_completion, FailingTransport, Gate,
        GateTransport,
    };
    use crate::application::config::Config;
    use crate::application::ports::{
        DownloadTransport, TransferOutcome, TransferRequest, TransportError,
    };
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// Reports more bytes than the declared total, as a misbehaving server may.
    struct OverreportingTransport;

    impl DownloadTransport for OverreportingTransport {
        fn download(
            &self,
            request: &TransferRequest,
            on_progress: &mut dyn FnMut(u64, Option<u64>),
            _cancelled: &dyn Fn() -> bool,
        ) -> Result<TransferOutcome, TransportError> {
            on_progress(12, Some(10));
            Ok(TransferOutcome {
                downloaded: 12,
                total: Some(10),
                extension: Some("jpg".to_owned()),
                destination: request.destination.clone(),
            })
        }
    }

    #[test]
    fn begin_resets_progress_to_the_partial_file_length() {
        let test = fixture_with(Arc::new(FailingTransport), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.jpg", PathBuf::from("a.jpg"))
            .expect("queued");
        test.storage.set_existing_len(Path::new("a.jpg"), 4);
        {
            let mut state = test.service.state().expect("state");
            let download = state.downloads.get_mut(&id).expect("download");
            download.start().expect("start");
            download.pause().expect("pause");
            download
                .record_progress(9, Some(10))
                .expect("saved progress");
        }

        test.service
            .begin(&id, PendingAction::Resume)
            .expect("begin")
            .expect("reserved");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.downloaded(), 4);
    }

    #[test]
    fn a_start_that_waits_out_the_previous_transfer_stays_queued_and_retries() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with_timeout(
            Arc::new(GateTransport(gate.clone())),
            Config {
                max_concurrent_downloads: 1,
                ..Config::default()
            },
            Duration::from_millis(50),
        );
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        let worker_service = test.service.clone();
        let worker_id = id.clone();
        let worker = thread::spawn(move || worker_service.start(&worker_id));
        gate.wait_entered(1);

        // The paused worker still owns the slot. Resuming must wait for it, not
        // discard the request when the wait expires.
        test.service.pause(&id).expect("pause");
        test.service.resume_async(&id).expect("resume");
        thread::sleep(Duration::from_millis(200));

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].state(), DownloadState::Queued);
        assert!(
            test.service
                .state()
                .expect("state")
                .pending
                .iter()
                .any(|pending| pending.id == id),
            "a start that fails before reserving the download must stay queued"
        );
        assert!(
            test.logger.warnings().is_empty(),
            "unexpected warnings: {:?}",
            test.logger.warnings()
        );

        gate.release();
        worker.join().expect("join").expect("start");
        wait_for_completion(&test, 1);
        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );
    }

    #[test]
    fn overreported_completion_progress_still_completes() {
        let test = fixture_with(Arc::new(OverreportingTransport), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.jpg", PathBuf::from("a.jpg"))
            .expect("queued");

        test.service.start(&id).expect("start");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Completed);
        assert_eq!(download.downloaded(), 10);
    }
}
