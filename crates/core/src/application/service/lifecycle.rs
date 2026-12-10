//! Service construction and the queue lifecycle use cases.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};

use url::Url;

use crate::application::config::{Config, LogLevel};
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::application::ports::{BandwidthLimiter, SourceMetadata};
use crate::application::rate_limiter::BandwidthCoordinator;
use crate::domain::download::{Download, DownloadId, DownloadState};
use crate::domain::queue::Queue;

use super::helpers::{ensure_expected_state, ordered_downloads, recover_progress};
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
            Ok(records) => {
                for record in records {
                    let record = recover_progress(ports.storage.as_ref(), record);
                    match Download::restore(record) {
                        Ok(download) => {
                            state.queue.enqueue(download.id().clone());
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
        let bandwidth: Arc<dyn BandwidthLimiter> = Arc::new(BandwidthCoordinator::new(
            config.download_speed_limit,
            Arc::clone(&ports.clock),
        ));
        let inner = Inner {
            ports,
            config: RwLock::new(config),
            bandwidth,
            state: Mutex::new(state),
            controls: Mutex::new(BTreeMap::new()),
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

    /// Returns the current configuration snapshot.
    pub fn config(&self) -> Result<Config, ApplicationError> {
        self.inner
            .config
            .read()
            .map(|config| config.clone())
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Applies validated configuration to live behaviour.
    pub fn apply_config(&self, config: &Config) -> Result<(), ApplicationError> {
        config.validate()?;
        {
            let mut current = self
                .inner
                .config
                .write()
                .map_err(|_| ApplicationError::LockPoisoned)?;
            *current = config.clone();
        }
        // Release the configuration lock before taking state. A transfer reads
        // the configuration before locking state, so the two locks never nest.
        self.inner.bandwidth.set_limit(config.download_speed_limit);
        let mut state = self.state()?;
        state
            .queue
            .set_max_concurrent(config.max_concurrent_downloads)?;
        Ok(())
    }

    /// Applies a global download speed cap to running transfers without
    /// persisting it. The settings UI previews a slider change with this and
    /// keeps it only when the user saves.
    pub fn apply_speed_limit(&self, bytes_per_second: u64) -> Result<(), ApplicationError> {
        let mut config = self.config()?.clone();
        config.download_speed_limit = bytes_per_second;
        self.apply_config(&config)
    }

    /// Adds a URL to the queue after validating the scheme.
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
        let mut state = self.state()?;
        let reserved: Vec<PathBuf> = state
            .downloads
            .values()
            .map(|download| download.destination().to_path_buf())
            .collect();
        let destination = self
            .inner
            .ports
            .storage
            .unique_destination(&destination, &reserved)
            .map_err(ApplicationError::Storage)?;
        let id = self.inner.ports.ids.next_download_id();
        let download = Download::new(id.clone(), parsed.to_string(), destination)?;
        state.downloads.insert(id.clone(), download);
        state.queue.enqueue(id.clone());
        drop(state);
        self.persist();
        self.log_download(LogLevel::Info, &id, "queued", "download queued");
        self.emit(DomainEvent::DownloadQueued { id: id.clone() });
        self.emit(DomainEvent::QueueChanged);
        Ok(id)
    }

    /// Returns a destination that does not collide with a tracked download.
    ///
    /// The queue also checks the filesystem before enqueueing. This query does
    /// not touch the disk, so callers use it for previews.
    pub fn available_destination(&self, destination: &Path) -> Result<PathBuf, ApplicationError> {
        let reserved = self.tracked_destinations()?;
        Ok(crate::application::naming::unique_path(
            destination,
            |candidate| !reserved.iter().any(|taken| taken == candidate),
        ))
    }

    /// Inspects the source headers and returns metadata without downloading the body.
    pub fn probe_metadata(&self, url: &str) -> Result<SourceMetadata, ApplicationError> {
        let parsed =
            Url::parse(url).map_err(|error| ApplicationError::InvalidUrl(error.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ApplicationError::UnsupportedScheme(
                parsed.scheme().to_owned(),
            ));
        }
        Ok(self.inner.ports.transport.probe_metadata(parsed.as_str())?)
    }

    /// Starts a queued download, or queues it when the limit is already in use.
    pub fn start(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.request_start(id, PendingAction::Start)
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
            self.pump();
            return Ok(());
        }
        match self.begin(id, action)? {
            Some((control, slot)) => {
                let result = self.run_started(id, action, control, slot);
                self.pump();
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
    /// A paused download that waits for capacity becomes queued, so the row shows
    /// the runtime queue state instead of paused.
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
                download.queue()?;
            }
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
        self.persist();
        self.log_download(LogLevel::Info, id, "paused", "download paused");
        self.emit(DomainEvent::DownloadPaused { id: id.clone() });
        Ok(())
    }

    /// Resumes a paused download, or queues it when the limit is already in use.
    pub fn resume(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.request_start(id, PendingAction::Resume)
    }

    /// Cancels a download and removes partial data once it is safe.
    pub fn cancel(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let now = self.now();
        let (was_running, had_control) = {
            let mut state = self.state()?;
            state.pending.retain(|pending| &pending.id != id);
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            let running = download.state() == DownloadState::Running;
            if !matches!(
                download.state(),
                DownloadState::Queued
                    | DownloadState::Running
                    | DownloadState::Paused
                    | DownloadState::Failed
            ) {
                download.cancel()?;
            }
            let control = self.controls()?.get(id).cloned();
            if let Some(control) = &control {
                control.stop(StopIntent::Discard);
            }
            download.cancel()?;
            download.stop_timing(now);
            (running, control.is_some())
        };
        self.drop_transfer_slot(id)?;
        self.persist();
        self.log_download(LogLevel::Info, id, "cancelled", "download cancelled");
        self.emit(DomainEvent::DownloadCancelled { id: id.clone() });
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
        self.persist();
        self.emit(DomainEvent::QueueChanged);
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
            state.queue.remove(id)?;
            destination
        };
        self.persist();
        self.inner.ports.storage.discard(&destination)?;
        self.controls()?.remove(id);
        self.drop_transfer_slot(id)?;
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::{
        fixture, fixture_with, Fixture, Gate, GateTransport,
    };
    use crate::domain::errors::DomainError;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn queued_download_restarts_as_paused() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        let restarted = test.restarted_service();
        let downloads = restarted.list_downloads().expect("list");

        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].id(), &id);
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
    fn apply_config_releases_the_config_lock_before_locking_state() {
        let test = fixture();
        let state = test.service.state().expect("state");

        let service = test.service.clone();
        let writer = thread::spawn(move || service.apply_config(&Config::default()));
        // Let the writer reach the state lock while it still may or may not hold
        // the configuration lock. The invariant is that it never holds both.
        thread::sleep(Duration::from_millis(200));

        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = test.service.clone();
        let reader_thread = thread::spawn(move || {
            let _ = sender.send(reader.config().is_ok());
        });
        let observed = receiver.recv_timeout(Duration::from_secs(2));

        drop(state);
        writer.join().expect("join").expect("apply");
        reader_thread.join().expect("join");

        assert!(
            observed.expect("configuration must stay readable while state is locked"),
            "configuration read must not wait for the state lock"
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
                assert!(
                    state.queue.contains(&entry.id),
                    "a pending entry must stay a member of the queue"
                );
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
    fn missing_download_is_reported() {
        let id = DownloadId::new("missing").expect("valid id");
        assert!(id.as_str() == "missing");
        let error = ApplicationError::DownloadNotFound;
        assert_eq!(error.to_string(), "download not found");
        let domain = DomainError::NotQueued;
        assert_eq!(domain.to_string(), "download is not part of the queue");
    }
}
