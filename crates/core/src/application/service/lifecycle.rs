//! Service construction and the queue lifecycle use cases.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;

use url::Url;

use crate::application::config::{Config, LogLevel};
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::domain::download::{Download, DownloadId, DownloadState};
use crate::domain::queue::Queue;

use super::helpers::{ensure_expected_state, ordered_downloads};
use super::model::{
    DownloadService, Inner, PendingAction, PendingStart, ServicePorts, ServiceState,
};
use super::transfer::StopIntent;

impl DownloadService {
    /// Builds the service and validates the initial configuration.
    pub fn new(
        ports: ServicePorts,
        config: Config,
        events: Sender<DomainEvent>,
    ) -> Result<Self, ApplicationError> {
        config.validate()?;
        let queue = Queue::new(config.max_concurrent_downloads)?;
        let mut state = ServiceState {
            downloads: BTreeMap::new(),
            queue,
            pending: VecDeque::new(),
        };
        match ports.downloads.load() {
            Ok(report) => {
                for warning in &report.warnings {
                    ports.logger.warn(warning);
                }
                for record in report.value {
                    match Download::restore(record) {
                        Ok(download) => {
                            // An added download was never queued, so it must not
                            // re-enter the queue on a restart.
                            if download.state() != DownloadState::Added {
                                state.queue.enqueue(download.id().clone());
                            }
                            state.downloads.insert(download.id().clone(), download);
                        }
                        Err(error) => ports
                            .logger
                            .warn(&format!("could not restore a download: {error}")),
                    }
                }
            }
            Err(error) => ports
                .logger
                .warn(&format!("could not load the download list: {error}")),
        }
        let bandwidth = Arc::clone(&ports.bandwidth);
        let inner = Inner {
            ports,
            config: RwLock::new(config),
            bandwidth,
            state: Mutex::new(state),
            claims: Mutex::new(()),
            controls: Mutex::new(BTreeMap::new()),
            config_updates: Mutex::new(()),
            speed_requests: AtomicU64::new(0),
            applied_speed_request: AtomicU64::new(0),
            transfers: Mutex::new(BTreeMap::new()),
            persistence: Mutex::new(()),
            stopping: AtomicBool::new(false),
            events,
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Returns a snapshot of every download in queue order.
    pub fn list_downloads(&self) -> Result<Vec<Download>, ApplicationError> {
        let state = self.state()?;
        Ok(ordered_downloads(&state).into_iter().cloned().collect())
    }

    /// Adds a URL to the download list after validating the scheme.
    ///
    /// The download is registered in the added state and is not a queue member:
    /// the scheduler ignores it until an explicit start or resume moves it out
    /// of the added state.
    pub fn queue_download(
        &self,
        url: &str,
        destination: PathBuf,
    ) -> Result<DownloadId, ApplicationError> {
        let parsed =
            Url::parse(url).map_err(|error| ApplicationError::InvalidUrl(error.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ApplicationError::UnsupportedScheme(
                parsed.scheme().to_owned(),
            ));
        }
        let reserved: Vec<PathBuf> = {
            let state = self.state()?;
            state
                .downloads
                .values()
                .map(|download| download.destination().to_path_buf())
                .collect()
        };
        let destination = self
            .inner
            .ports
            .storage
            .unique_destination(&destination, &reserved)
            .map_err(ApplicationError::Storage)?;
        let id = self.inner.ports.ids.next_download_id();
        let download = Download::new(id.clone(), parsed.to_string(), destination)?;
        let mut state = self.state()?;
        state.downloads.insert(id.clone(), download);
        drop(state);
        self.commit(
            &id,
            LogLevel::Info,
            "added",
            "download added",
            DomainEvent::DownloadQueued { id: id.clone() },
        );
        self.emit(DomainEvent::QueueChanged);
        Ok(id)
    }

    /// Starts a queued download, or queues it when the limit is already in use.
    pub fn start(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.request_start(id, PendingAction::Start)
    }

    /// Requests a start and returns before the transfer runs.
    ///
    /// The command layer uses this so one long transfer never delays other
    /// commands. The detached worker reports failures through the logger and
    /// the download state instead of through the return value.
    pub fn start_async(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.request_start_async(id, PendingAction::Start)
    }

    /// Requests a resume and returns before the transfer runs.
    pub fn resume_async(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.request_start_async(id, PendingAction::Resume)
    }

    /// Validates and queues the action now, then pumps on a worker thread.
    ///
    /// Reserving the transfer does not wait for a previous transfer to exit,
    /// so a long pause, resume or start never delays the command worker.
    fn request_start_async(
        &self,
        id: &DownloadId,
        action: PendingAction,
    ) -> Result<(), ApplicationError> {
        if self.stopping() {
            return Err(ApplicationError::ShuttingDown);
        }
        self.enqueue_pending(id, action)?;
        let worker = self.clone();
        let spawned = thread::Builder::new()
            .name(format!("download-request-{}", id.as_str()))
            .spawn(move || worker.pump());
        if let Err(error) = spawned {
            // The worker could not be created; pump inline so the request is
            // still honoured, even though it may block here.
            tracing::error!(error = %error, "could not spawn a download request worker");
            self.pump();
        }
        Ok(())
    }

    /// Starts a download when a transfer can begin, or queues it for later.
    ///
    /// When the limit is reached the download joins the pending queue instead of
    /// failing, so the user never sees a concurrency error.
    fn request_start(
        &self,
        id: &DownloadId,
        action: PendingAction,
    ) -> Result<(), ApplicationError> {
        if self.stopping() {
            return Err(ApplicationError::ShuttingDown);
        }
        let has_pending = {
            let state = self.state()?;
            !state.pending.is_empty()
        };
        if has_pending {
            self.enqueue_pending(id, action)?;
            self.pump_and_wait();
            return Ok(());
        }
        match self.begin(id, action)? {
            Some((control, slot)) => {
                let result = self.run_started(id, action, control, slot);
                self.pump_and_wait();
                result
            }
            None => {
                self.enqueue_pending(id, action)?;
                Ok(())
            }
        }
    }

    /// Adds a download to the pending queue once, keeping first-in-first-out order.
    ///
    /// A download that waits for capacity becomes `Queued`: an added download
    /// leaves `Added`, and a paused download leaves `Paused`, so the row shows
    /// the runtime queue state instead of the waiting state.
    fn enqueue_pending(
        &self,
        id: &DownloadId,
        action: PendingAction,
    ) -> Result<(), ApplicationError> {
        let mut state = self.state()?;
        let download = state
            .downloads
            .get_mut(id)
            .ok_or(ApplicationError::DownloadNotFound)?;
        match action {
            PendingAction::Start => {
                ensure_expected_state(id, download.state(), PendingAction::Start)?;
            }
            PendingAction::Resume => {
                ensure_expected_state(id, download.state(), PendingAction::Resume)?;
            }
        }
        if matches!(
            download.state(),
            DownloadState::Added | DownloadState::Paused
        ) {
            download.queue()?;
        }
        if !state.pending.iter().any(|pending| &pending.id == id) {
            state.pending.push_back(PendingStart {
                id: id.clone(),
                action: PendingAction::Start,
            });
        }
        drop(state);
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }

    /// Pauses a running download or parks a queued one.
    pub fn pause(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let now = self.now();
        {
            let mut state = self.state()?;
            // Pausing a queued download drops it from the waiting list, so it is
            // never started automatically while it sits paused.
            state.pending.retain(|pending| &pending.id != id);
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            if download.state() == DownloadState::Running {
                let control = self
                    .controls()?
                    .get(id)
                    .cloned()
                    .ok_or(ApplicationError::DownloadNotFound)?;
                // Stop intent, flag and state change happen under one state lock.
                // The worker sees Keep before it can observe the running state ending.
                control.stop(StopIntent::Keep);
            }
            download.pause()?;
            download.stop_timing(now);
        }
        self.commit(
            id,
            LogLevel::Info,
            "paused",
            "download paused",
            DomainEvent::DownloadPaused { id: id.clone() },
        );
        Ok(())
    }

    /// Resumes a paused download, or queues it when the limit is already in use.
    pub fn resume(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.request_start(id, PendingAction::Resume)
    }

    /// Cancels a download and removes partial data once it is safe.
    ///
    /// Cancelling a download that is already completed or cancelled is a no-op:
    /// it has no transfer to stop and no partial data to discard.
    pub fn cancel(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let now = self.now();
        let (was_running, had_control) = {
            let mut state = self.state()?;
            state.pending.retain(|pending| &pending.id != id);
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            if matches!(
                download.state(),
                DownloadState::Completed | DownloadState::Cancelled
            ) {
                return Ok(());
            }
            let running = download.state() == DownloadState::Running;
            let control = self.controls()?.get(id).cloned();
            if let Some(control) = &control {
                control.stop(StopIntent::Discard);
            }
            download.cancel()?;
            download.stop_timing(now);
            (running, control.is_some())
        };
        self.drop_transfer_slot(id)?;
        self.commit(
            id,
            LogLevel::Info,
            "cancelled",
            "download cancelled",
            DomainEvent::DownloadCancelled { id: id.clone() },
        );
        if !was_running && !had_control {
            let destination = self.destination(id)?;
            self.inner.ports.storage.discard(&destination)?;
        }
        Ok(())
    }

    /// Returns a failed or paused download to the queue.
    pub fn retry(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let mut state = self.state()?;
        state.pending.retain(|pending| &pending.id != id);
        let download = state
            .downloads
            .get_mut(id)
            .ok_or(ApplicationError::DownloadNotFound)?;
        download.requeue()?;
        drop(state);
        self.commit_event(DomainEvent::QueueChanged);
        Ok(())
    }

    /// Removes a non-running download and its files.
    pub fn remove(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let destination = {
            let mut state = self.state()?;
            let download = state
                .downloads
                .get(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            if !download.can_remove() {
                return Err(ApplicationError::Domain(
                    crate::domain::errors::DomainError::InvalidTransition {
                        id: id.clone(),
                        from: download.state(),
                        to: DownloadState::Cancelled,
                    },
                ));
            }
            if let Some(control) = self.controls()?.get(id).cloned() {
                control.stop(StopIntent::Discard);
            }
            let destination = download.destination().to_path_buf();
            state.pending.retain(|pending| &pending.id != id);
            state.downloads.remove(id);
            if state.queue.contains(id) {
                state.queue.remove(id)?;
            }
            destination
        };
        self.finish_removal(id, &destination)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::{
        fixture, fixture_with, wait_for_completion, wait_until, Fixture, Gate, GateTransport,
    };
    use crate::domain::errors::DomainError;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn added_download_restarts_as_added_and_stays_out_of_the_queue() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("added");

        let restarted = test.restarted_service();
        let downloads = restarted.list_downloads().expect("list");

        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].id(), &id);
        assert_eq!(downloads[0].state(), DownloadState::Added);
    }

    #[test]
    fn paused_download_restarts_as_paused() {
        let test = fixture();
        test.repository
            .seed(vec![crate::domain::download::DownloadSnapshot {
                id: DownloadId::new("dl-1").expect("valid id"),
                url: "https://example.test/a.bin".to_owned(),
                destination: PathBuf::from("a.bin"),
                state: DownloadState::Paused,
                downloaded: 0,
                total: None,
                last_error: None,
                elapsed: Duration::ZERO,
            }]);

        let restarted = test.restarted_service();
        let downloads = restarted.list_downloads().expect("list");

        assert_eq!(downloads[0].state(), DownloadState::Paused);
    }

    #[test]
    fn cancelled_download_survives_a_restart() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        test.service.cancel(&id).expect("cancel");

        let restarted = test.restarted_service();
        let downloads = restarted.list_downloads().expect("list");

        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state(), DownloadState::Cancelled);
    }

    #[test]
    fn paused_download_survives_a_restart() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let service = test.service.clone();
        let worker_id = id.clone();
        let worker = thread::spawn(move || service.start(&worker_id));
        gate.wait_entered(1);
        test.service.pause(&id).expect("pause");
        gate.release();
        worker.join().expect("join").expect("start");

        let restarted = test.restarted_service();
        let downloads = restarted.list_downloads().expect("list");

        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].id(), &id);
        assert_eq!(downloads[0].state(), DownloadState::Paused);
    }

    #[test]
    fn restart_keeps_saved_progress_until_the_user_resumes() {
        let test = fixture();
        test.repository
            .seed(vec![crate::domain::download::DownloadSnapshot {
                id: DownloadId::new("dl-1").expect("valid id"),
                url: "https://example.test/a.bin".to_owned(),
                destination: PathBuf::from("a.bin"),
                state: DownloadState::Paused,
                downloaded: 6,
                total: Some(10),
                last_error: None,
                elapsed: Duration::ZERO,
            }]);

        let restarted = test.restarted_service();
        let downloads = restarted.list_downloads().expect("list");

        assert_eq!(downloads[0].downloaded(), 6);
    }

    #[test]
    fn resume_resets_progress_from_the_partial_file() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let destination = PathBuf::from("a.bin");
        test.storage.set_existing_len(&destination, 4);
        test.repository
            .seed(vec![crate::domain::download::DownloadSnapshot {
                id: DownloadId::new("dl-1").expect("valid id"),
                url: "https://example.test/a.bin".to_owned(),
                destination,
                state: DownloadState::Paused,
                downloaded: 9,
                total: Some(10),
                last_error: None,
                elapsed: Duration::ZERO,
            }]);
        let restarted = test.restarted_service();
        let id = DownloadId::new("dl-1").expect("valid id");

        let service = restarted.clone();
        let worker_id = id.clone();
        let worker = thread::spawn(move || service.resume(&worker_id));
        gate.wait_entered(1);

        let downloads = restarted.list_downloads().expect("list");
        assert_eq!(downloads[0].downloaded(), 4);

        gate.release();
        worker.join().expect("join").expect("resume");
        let download = &restarted.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Completed);
    }

    #[test]
    fn async_resume_resets_progress_from_the_deleted_partial_file() {
        let test = fixture();
        test.repository
            .seed(vec![crate::domain::download::DownloadSnapshot {
                id: DownloadId::new("dl-1").expect("valid id"),
                url: "https://example.test/a.bin".to_owned(),
                destination: PathBuf::from("a.bin"),
                state: DownloadState::Paused,
                downloaded: 9,
                total: Some(10),
                last_error: None,
                elapsed: Duration::ZERO,
            }]);
        let restarted = test.restarted_service();
        let id = DownloadId::new("dl-1").expect("valid id");

        restarted.resume_async(&id).expect("resume");
        wait_until(
            || {
                restarted
                    .list_downloads()
                    .expect("list")
                    .first()
                    .is_some_and(|download| download.state() == DownloadState::Completed)
            },
            "the resume to complete",
        );

        assert!(
            test.logger.warnings().is_empty(),
            "unexpected warnings: {:?}",
            test.logger.warnings()
        );
    }

    #[test]
    fn run_transfer_does_not_hold_the_state_lock_while_reading_config() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        let config = test.service.inner.config.write().expect("config write");
        let service = test.service.clone();
        let worker_id = id.clone();
        let worker = thread::spawn(move || service.start(&worker_id));
        // Let the worker reach the configuration read. It must wait there
        // without holding the state lock.
        thread::sleep(Duration::from_millis(200));

        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = test.service.clone();
        let reader_thread = thread::spawn(move || {
            let _ = sender.send(reader.list_downloads().is_ok());
        });
        let observed = receiver.recv_timeout(Duration::from_secs(2));

        drop(config);
        worker.join().expect("join").expect("start");
        reader_thread.join().expect("join");

        assert!(
            observed.expect("download list must stay readable while configuration is locked"),
            "state lock must not wait for the configuration lock"
        );
    }

    /// Builds a fixture whose single transfer slot can be held at the transport gate.
    fn single_slot_gate() -> (Fixture, Arc<Gate>) {
        let gate = Arc::new(Gate::default());
        let config = Config {
            max_concurrent_downloads: 1,
            ..Config::default()
        };
        (
            fixture_with(Arc::new(GateTransport(gate.clone())), config),
            gate,
        )
    }

    #[test]
    fn start_async_returns_while_the_transfer_is_still_running() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        // The gate keeps the transfer from finishing. If this call waited for
        // the transfer it would hang and the test would time out.
        test.service.start_async(&id).expect("request start");
        gate.wait_entered(1);

        let running = &test.service.list_downloads().expect("list")[0];
        assert_eq!(running.state(), DownloadState::Running);

        gate.release();
        wait_for_completion(&test, 1);
    }

    #[test]
    fn start_added_while_full_queues_it_and_runs_later() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(
            Arc::new(GateTransport(gate.clone())),
            Config {
                max_concurrent_downloads: 1,
                ..Config::default()
            },
        );
        let running = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("running");
        let waiting = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("waiting");

        let worker_service = test.service.clone();
        let worker = thread::spawn(move || worker_service.start(&running));
        gate.wait_entered(1);

        test.service.start_async(&waiting).expect("start waiting");

        let downloads = test.service.list_downloads().expect("list");
        let waiting_download = downloads
            .iter()
            .find(|download| download.id() == &waiting)
            .expect("waiting download");
        assert_eq!(waiting_download.state(), DownloadState::Queued);
        assert!(
            test.service
                .state()
                .expect("state")
                .pending
                .iter()
                .any(|pending| pending.id == waiting),
            "the wait must be tracked as pending"
        );

        gate.release();
        worker.join().expect("join").expect("start running");
        wait_for_completion(&test, 2);

        let downloads = test.service.list_downloads().expect("list");
        let waiting_download = downloads
            .iter()
            .find(|download| download.id() == &waiting)
            .expect("waiting download");
        assert_eq!(waiting_download.state(), DownloadState::Completed);
    }

    #[test]
    fn pending_entries_keep_request_order_and_stay_queued() {
        let (test, gate) = single_slot_gate();
        let first = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let second = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("queued");
        let third = test
            .service
            .queue_download("https://example.test/c.bin", PathBuf::from("c.bin"))
            .expect("queued");

        let service = test.service.clone();
        let running = first.clone();
        let worker = thread::spawn(move || service.start(&running));
        gate.wait_entered(1);

        test.service.start(&second).expect("start second");
        test.service.start(&third).expect("start third");

        {
            let state = test.service.state().expect("state");
            let pending: Vec<_> = state.pending.iter().map(|entry| entry.id.clone()).collect();
            assert_eq!(pending, vec![second.clone(), third.clone()]);
            for entry in &state.pending {
                let download = state.downloads.get(&entry.id).expect("tracked download");
                assert_eq!(download.state(), DownloadState::Queued);
            }
        }

        gate.release();
        worker.join().expect("join").expect("start first");
    }

    #[test]
    fn pausing_removes_a_download_from_the_pending_list() {
        let (test, gate) = single_slot_gate();
        let first = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let second = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("queued");

        let service = test.service.clone();
        let running = first.clone();
        let worker = thread::spawn(move || service.start(&running));
        gate.wait_entered(1);

        test.service.start(&second).expect("start second");
        test.service.pause(&second).expect("pause second");

        {
            let state = test.service.state().expect("state");
            assert!(
                state.pending.is_empty(),
                "a paused download must leave the waiting list"
            );
            let paused = state.downloads.get(&second).expect("tracked download");
            assert_eq!(paused.state(), DownloadState::Paused);
        }

        gate.release();
        worker.join().expect("join").expect("start first");
    }

    #[test]
    fn load_warnings_are_logged() {
        let test = fixture();
        test.repository.warn_on_load("skipped download record 0");

        let _restarted = test.restarted_service();

        assert_eq!(
            test.logger.warnings(),
            vec!["skipped download record 0".to_owned()]
        );
    }

    #[test]
    fn missing_download_is_reported() {
        let id = DownloadId::new("missing").expect("valid id");
        assert!(id.as_str() == "missing");
        let error = ApplicationError::DownloadNotFound;
        assert_eq!(error.to_string(), "download not found");
        let domain = DomainError::NotQueued;
        assert_eq!(domain.to_string(), "download is not part of the queue");
    }

    #[test]
    fn cancel_stops_a_running_download_and_discards_its_partial_file() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        let service = test.service.clone();
        let worker_id = id.clone();
        let worker = thread::spawn(move || service.start(&worker_id));
        gate.wait_entered(1);

        test.service.cancel(&id).expect("cancel");
        gate.release();
        worker.join().expect("join").expect("start");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Cancelled);
        assert!(
            test.storage
                .discarded
                .lock()
                .expect("lock")
                .iter()
                .any(|path| path.as_path() == download.destination()),
            "cancelling must stop the transfer and discard the partial file"
        );
    }

    #[test]
    fn cancel_removes_a_queued_download() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        test.service.cancel(&id).expect("cancel");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Cancelled);
        assert_eq!(test.storage.discarded.lock().expect("lock").len(), 1);
    }

    #[test]
    fn cancel_on_a_completed_download_is_a_no_op() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        test.service.start(&id).expect("start");

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Completed
        );

        test.service
            .cancel(&id)
            .expect("cancel a completed download");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Completed);
        assert!(
            test.storage.discarded.lock().expect("lock").is_empty(),
            "cancelling a completed download must not delete the file"
        );
    }

    #[test]
    fn cancel_on_a_cancelled_download_is_a_no_op() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        test.service.cancel(&id).expect("cancel");
        let discarded = test.storage.discarded.lock().expect("lock").len();

        test.service.cancel(&id).expect("cancel again");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Cancelled);
        assert_eq!(
            test.storage.discarded.lock().expect("lock").len(),
            discarded,
            "cancelling an already cancelled download must not discard again"
        );
    }
}
