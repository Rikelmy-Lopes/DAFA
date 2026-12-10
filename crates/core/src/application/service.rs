//! Download use cases: queueing, lifecycle transitions and transfer orchestration.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use url::Url;

use crate::application::config::{Config, ThemePreference};
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::application::ports::{
    Clock, DownloadRepository, DownloadStorage, DownloadTransport, IdGenerator, Logger,
    SourceMetadata, TransferRequest,
};
use crate::application::scan::downloads::type_for_extension;
use crate::domain::download::{Download, DownloadId, DownloadSnapshot, DownloadState};
use crate::domain::errors::DomainError;
use crate::domain::queue::Queue;

/// Ports injected into the download service.
pub struct ServicePorts {
    /// HTTP transport adapter.
    pub transport: Arc<dyn DownloadTransport>,
    /// Partial-file storage adapter.
    pub storage: Arc<dyn DownloadStorage>,
    /// Timestamp source.
    pub clock: Arc<dyn Clock>,
    /// Identifier source.
    pub ids: Arc<dyn IdGenerator>,
    /// Structured logger.
    pub logger: Arc<dyn Logger>,
    /// Persisted download list.
    pub downloads: Arc<dyn DownloadRepository>,
    /// Longest a start or resume waits for the previous transfer to exit.
    pub transfer_wait_timeout: Duration,
}

/// What a waiting download should do once capacity is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingAction {
    /// Start a queued download.
    Start,
    /// Resume a paused download.
    Resume,
}

/// One download waiting for a free transfer slot, in the order it was requested.
#[derive(Debug, Clone)]
struct PendingStart {
    id: DownloadId,
    action: PendingAction,
}

struct ServiceState {
    downloads: BTreeMap<DownloadId, Download>,
    queue: Queue,
    // Downloads the user asked to start or resume while every slot was busy. The
    // order is the request order, so the queue is strictly first in, first out.
    pending: VecDeque<PendingStart>,
}

/// Why a transfer was stopped. Cleanup uses this, never the download's later state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopIntent {
    /// Paused by the user: keep the partial file for a resume.
    Keep,
    /// Cancelled or removed: delete the partial file.
    Discard,
}

/// Cancellation flag and stop reason owned by exactly one transfer run.
struct TransferControl {
    flag: AtomicBool,
    intent: AtomicU8,
}

impl TransferControl {
    fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            intent: AtomicU8::new(StopIntent::Keep as u8),
        }
    }

    /// Records the reason before raising the flag, so the worker never sees a stop without it.
    fn stop(&self, intent: StopIntent) {
        self.intent.store(intent as u8, Ordering::SeqCst);
        self.flag.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    fn intent(&self) -> StopIntent {
        if self.intent.load(Ordering::SeqCst) == StopIntent::Discard as u8 {
            StopIntent::Discard
        } else {
            StopIntent::Keep
        }
    }
}

/// Active-transfer marker and completion signal for one download.
#[derive(Default)]
struct TransferSlot {
    running: Mutex<bool>,
    finished: Condvar,
}

impl TransferSlot {
    /// Marks the slot busy. Call under the state lock so a pause cannot interleave.
    fn begin(&self) {
        *lock_unpoisoned(&self.running) = true;
    }

    fn end(&self) {
        *lock_unpoisoned(&self.running) = false;
        self.finished.notify_all();
    }

    /// Waits until no transfer runs, returning false when the timeout expires.
    fn wait_idle(&self, timeout: Duration) -> bool {
        let start = Instant::now();
        let mut running = lock_unpoisoned(&self.running);
        loop {
            if !*running {
                return true;
            }
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return false;
            }
            let (guard, timed_out) = self
                .finished
                .wait_timeout(running, remaining)
                .unwrap_or_else(|poison| poison.into_inner());
            running = guard;
            if timed_out.timed_out() && *running {
                return false;
            }
        }
    }
}

/// Releases the transfer slot even when the transport panics.
struct ActiveTransfer {
    slot: Arc<TransferSlot>,
}

impl ActiveTransfer {
    fn new(slot: Arc<TransferSlot>) -> Self {
        Self { slot }
    }
}

impl Drop for ActiveTransfer {
    fn drop(&mut self) {
        self.slot.end();
    }
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

type Transfers = BTreeMap<DownloadId, Arc<TransferSlot>>;

/// Transfer handles reserved by a download that is starting or resuming.
type StartedTransfer = (Arc<TransferControl>, Arc<TransferSlot>);

/// One pending download that has been taken and reserved for a transfer.
struct ClaimedTransfer {
    id: DownloadId,
    action: PendingAction,
    control: Arc<TransferControl>,
    slot: Arc<TransferSlot>,
}

struct Inner {
    ports: ServicePorts,
    config: RwLock<Config>,
    state: Mutex<ServiceState>,
    controls: Mutex<BTreeMap<DownloadId, Arc<TransferControl>>>,
    // One transfer may keep writing to the partial file after it is cancelled.
    // The next transfer waits on this slot until the previous one returns.
    transfers: Mutex<Transfers>,
    // Serializes snapshot writes so two downloads cannot replace the file at once.
    persistence: Mutex<()>,
    events: Sender<DomainEvent>,
}

/// Refreshes the saved progress from the partial file left by a previous run.
fn recover_progress(
    storage: &dyn DownloadStorage,
    mut snapshot: DownloadSnapshot,
) -> DownloadSnapshot {
    if !matches!(
        snapshot.state,
        DownloadState::Running | DownloadState::Paused
    ) {
        return snapshot;
    }
    if let Ok(present) = storage.existing_len(&snapshot.destination) {
        snapshot.downloaded = snapshot.downloaded.max(present);
        if let Some(total) = snapshot.total {
            snapshot.downloaded = snapshot.downloaded.min(total);
        }
    }
    snapshot
}

/// Returns downloads in queue order, followed by any that left the queue.
fn ordered_downloads(state: &ServiceState) -> Vec<&Download> {
    let mut result = Vec::with_capacity(state.downloads.len());
    for id in state.queue.order() {
        if let Some(download) = state.downloads.get(id) {
            result.push(download);
        }
    }
    for (id, download) in &state.downloads {
        if !state.queue.contains(id) {
            result.push(download);
        }
    }
    result
}

/// Returns true when another transfer may run without exceeding the limit.
fn has_capacity(state: &ServiceState) -> bool {
    let active = state
        .downloads
        .values()
        .filter(|download| download.state() == DownloadState::Running)
        .count();
    active < state.queue.max_concurrent()
}

/// Returns the lifecycle state a pending action expects before it may run.
fn expected_state(action: PendingAction) -> DownloadState {
    match action {
        PendingAction::Start => DownloadState::Queued,
        PendingAction::Resume => DownloadState::Paused,
    }
}

/// Rejects a pending action whose download is no longer in the expected state.
fn ensure_expected_state(
    id: &DownloadId,
    state: DownloadState,
    action: PendingAction,
) -> Result<(), ApplicationError> {
    if state != expected_state(action) {
        return Err(ApplicationError::Domain(DomainError::InvalidTransition {
            id: id.clone(),
            from: state,
            to: DownloadState::Running,
        }));
    }
    Ok(())
}

/// Application use cases for the download queue.
#[derive(Clone)]
pub struct DownloadService {
    inner: Arc<Inner>,
}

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
        let inner = Inner {
            ports,
            config: RwLock::new(config),
            state: Mutex::new(state),
            controls: Mutex::new(BTreeMap::new()),
            transfers: Mutex::new(BTreeMap::new()),
            persistence: Mutex::new(()),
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

    /// Returns the current time from the injected clock.
    pub fn now(&self) -> SystemTime {
        self.inner.ports.clock.now()
    }

    /// Applies validated configuration to live behaviour.
    pub fn apply_config(&self, config: &Config) -> Result<(), ApplicationError> {
        config.validate()?;
        let mut current = self
            .inner
            .config
            .write()
            .map_err(|_| ApplicationError::LockPoisoned)?;
        *current = config.clone();
        let mut state = self.state()?;
        state
            .queue
            .set_max_concurrent(config.max_concurrent_downloads)?;
        Ok(())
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
        self.inner.ports.logger.info("download queued");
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

    /// Moves a download into the running state and reserves its transfer slot.
    ///
    /// Returns `None` when no capacity is free, so the caller can queue it instead.
    fn begin(
        &self,
        id: &DownloadId,
        action: PendingAction,
    ) -> Result<Option<StartedTransfer>, ApplicationError> {
        {
            let state = self.state()?;
            let download = state
                .downloads
                .get(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            ensure_expected_state(id, download.state(), action)?;
            if !has_capacity(&state) {
                return Ok(None);
            }
        }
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
            match action {
                PendingAction::Start => download.start()?,
                PendingAction::Resume => download.resume()?,
            }
            download.begin_timing(now);
            // Register and activate together so pause cannot observe a running
            // download without a cancellation flag.
            self.controls()?.insert(id.clone(), control.clone());
            slot.begin();
        }
        Ok(Some((control, slot)))
    }

    /// Publishes the start event and runs one transfer to completion.
    fn run_started(
        &self,
        id: &DownloadId,
        action: PendingAction,
        control: Arc<TransferControl>,
        slot: Arc<TransferSlot>,
    ) -> Result<(), ApplicationError> {
        self.persist();
        let event = match action {
            PendingAction::Start => DomainEvent::DownloadStarted { id: id.clone() },
            PendingAction::Resume => DomainEvent::DownloadResumed { id: id.clone() },
        };
        self.emit(event);
        self.run_transfer(id, control, slot)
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

    /// Takes the next pending download when capacity allows.
    fn claim_next(&self) -> Result<Option<ClaimedTransfer>, ApplicationError> {
        loop {
            let next = {
                let mut state = self.state()?;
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
                    if let Ok(mut state) = self.state() {
                        state.pending.push_front(next);
                    }
                    return Ok(None);
                }
                Err(error) => {
                    // The download was cancelled or removed while it waited.
                    self.inner
                        .ports
                        .logger
                        .warn(&format!("skipped a queued start: {error}"));
                }
            }
        }
    }

    /// Runs pending downloads until the limit is reached or the queue is empty.
    fn pump(&self) {
        while let Ok(Some(claimed)) = self.claim_next() {
            if let Err(error) =
                self.run_started(&claimed.id, claimed.action, claimed.control, claimed.slot)
            {
                self.inner
                    .ports
                    .logger
                    .error(&format!("could not run a queued download: {error}"));
            }
        }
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

    fn run_transfer(
        &self,
        id: &DownloadId,
        control: Arc<TransferControl>,
        slot: Arc<TransferSlot>,
    ) -> Result<(), ApplicationError> {
        let _active = ActiveTransfer::new(slot);
        let request = {
            let state = self.state()?;
            let download = state
                .downloads
                .get(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            let segment_count = self
                .inner
                .config
                .read()
                .map_err(|_| ApplicationError::LockPoisoned)?
                .segment_count;
            TransferRequest {
                url: download.url().to_owned(),
                destination: download.destination().to_path_buf(),
                segment_count,
            }
        };
        let cancellation = control.clone();
        let cancelled = move || cancellation.stopped();
        let result = self.inner.ports.transport.download(
            &request,
            &mut |downloaded, total| {
                let _ = self.record_progress(id, downloaded, total);
            },
            &cancelled,
        );

        let current = self.controls()?.get(id).cloned();
        match current {
            Some(current) if Arc::ptr_eq(&current, &control) => {
                self.controls()?.remove(id);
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
            return Ok(());
        }

        match result {
            Ok(outcome) => {
                let destination =
                    self.publish_extension(&request.destination, outcome.extension.as_deref());
                self.finish_completed(id, &destination, outcome.downloaded, outcome.total)
            }
            Err(error) => self.finish_failed(id, error.to_string()),
        }
    }

    /// Renames the published file when the detected type disagrees with its name.
    fn publish_extension(&self, destination: &std::path::Path, extension: Option<&str>) -> PathBuf {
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
        destination: &std::path::Path,
        downloaded: u64,
        total: Option<u64>,
    ) -> Result<(), ApplicationError> {
        let now = self.now();
        {
            let mut state = self.state()?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            if download.state() != DownloadState::Running {
                return Ok(());
            }
            download.record_progress(downloaded, total)?;
            download.stop_timing(now);
            download.set_destination(destination.to_path_buf());
            download.complete()?;
        }
        self.drop_transfer_slot(id)?;
        self.persist();
        self.inner.ports.logger.info("download completed");
        self.emit(DomainEvent::DownloadCompleted { id: id.clone() });
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }

    fn finish_failed(&self, id: &DownloadId, message: String) -> Result<(), ApplicationError> {
        let now = self.now();
        {
            let mut state = self.state()?;
            let Some(download) = state.downloads.get_mut(id) else {
                return Ok(());
            };
            if download.state() != DownloadState::Running {
                return Ok(());
            }
            download.stop_timing(now);
            download.fail(message.clone())?;
        }
        self.persist();
        self.inner.ports.logger.error("download failed");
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
        drop(state);
        self.emit(DomainEvent::DownloadProgress {
            id: id.clone(),
            downloaded,
            total,
        });
        Ok(())
    }

    fn destination(&self, id: &DownloadId) -> Result<PathBuf, ApplicationError> {
        let state = self.state()?;
        state
            .downloads
            .get(id)
            .map(|download| download.destination().to_path_buf())
            .ok_or(ApplicationError::DownloadNotFound)
    }

    /// Returns the destination of every tracked download.
    fn tracked_destinations(&self) -> Result<Vec<PathBuf>, ApplicationError> {
        let state = self.state()?;
        Ok(state
            .downloads
            .values()
            .map(|download| download.destination().to_path_buf())
            .collect())
    }

    /// Writes the current download list. Persistence failures never undo a state change.
    fn persist(&self) {
        let _guard = match self.inner.persistence.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let now = self.now();
        let records = match self.state() {
            Ok(state) => ordered_downloads(&state)
                .into_iter()
                .map(|download| download.snapshot(now))
                .collect::<Vec<_>>(),
            Err(error) => {
                self.inner
                    .ports
                    .logger
                    .warn(&format!("could not snapshot the downloads: {error}"));
                return;
            }
        };
        if let Err(error) = self.inner.ports.downloads.save(&records) {
            self.inner
                .ports
                .logger
                .warn(&format!("could not save the download list: {error}"));
        }
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, ServiceState>, ApplicationError> {
        self.inner
            .state
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    fn controls(
        &self,
    ) -> Result<
        std::sync::MutexGuard<'_, BTreeMap<DownloadId, Arc<TransferControl>>>,
        ApplicationError,
    > {
        self.inner
            .controls
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Returns the active-transfer slot, creating it on first use.
    fn transfer_slot(&self, id: &DownloadId) -> Result<Arc<TransferSlot>, ApplicationError> {
        let mut transfers = self.transfers()?;
        Ok(transfers
            .entry(id.clone())
            .or_insert_with(|| Arc::new(TransferSlot::default()))
            .clone())
    }

    /// Waits for the previous transfer with the configured limit.
    fn idle_transfer_slot(&self, id: &DownloadId) -> Result<Arc<TransferSlot>, ApplicationError> {
        let slot = self.transfer_slot(id)?;
        if !slot.wait_idle(self.inner.ports.transfer_wait_timeout) {
            return Err(ApplicationError::PreviousTransferStillRunning);
        }
        Ok(slot)
    }

    fn transfers(&self) -> Result<std::sync::MutexGuard<'_, Transfers>, ApplicationError> {
        self.inner
            .transfers
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Drops the slot once the download can no longer start again.
    fn drop_transfer_slot(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.transfers()?.remove(id);
        Ok(())
    }

    fn emit(&self, event: DomainEvent) {
        let _ = self.inner.events.send(event);
    }
}

/// Returns true when the theme should use the dark palette.
pub fn prefers_dark(theme: ThemePreference, system_dark: bool) -> bool {
    match theme {
        ThemePreference::System => system_dark,
        ThemePreference::Light => false,
        ThemePreference::Dark => true,
    }
}

/// Returns the destination with a corrected extension, or `None` when it has a known one.
///
/// A known extension is never replaced: the name the user confirmed wins over the
/// detected type, which may be wrong for a generic server response.
fn corrected_path(destination: &std::path::Path, extension: Option<&str>) -> Option<PathBuf> {
    let extension = extension?;
    let Some(current) = destination.extension().and_then(|value| value.to_str()) else {
        return Some(destination.with_extension(extension));
    };
    if type_for_extension(&current.to_ascii_lowercase()).is_some() {
        return None;
    }
    Some(destination.with_extension(extension))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::{fixture, fixture_with, Gate, GateTransport};
    use crate::application::config::Config;
    use crate::domain::download::DownloadId;
    use crate::domain::errors::DomainError;
    use std::thread;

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
    fn system_theme_follows_the_operating_system() {
        assert!(prefers_dark(ThemePreference::System, true));
        assert!(!prefers_dark(ThemePreference::System, false));
    }

    #[test]
    fn explicit_theme_ignores_the_operating_system() {
        assert!(prefers_dark(ThemePreference::Dark, false));
        assert!(!prefers_dark(ThemePreference::Light, true));
    }

    #[test]
    fn theme_preference_is_a_config_field() {
        let config = Config::default();
        assert_eq!(config.theme, ThemePreference::System);
    }

    #[test]
    fn detected_extension_replaces_a_placeholder() {
        let path = PathBuf::from("image.img");

        assert_eq!(
            corrected_path(&path, Some("jpg")),
            Some(PathBuf::from("image.jpg"))
        );
    }

    #[test]
    fn known_extension_is_never_replaced() {
        let path = PathBuf::from("archive.rar");

        assert_eq!(corrected_path(&path, Some("bmp")), None);
    }

    #[test]
    fn known_extension_of_any_case_is_never_replaced() {
        let path = PathBuf::from("archive.RAR");

        assert_eq!(corrected_path(&path, Some("bmp")), None);
    }

    #[test]
    fn matching_extension_is_kept() {
        let path = PathBuf::from("image.JPG");

        assert_eq!(corrected_path(&path, Some("jpg")), None);
    }

    #[test]
    fn missing_extension_is_added() {
        let path = PathBuf::from("image");

        assert_eq!(
            corrected_path(&path, Some("png")),
            Some(PathBuf::from("image.png"))
        );
    }

    #[test]
    fn unknown_type_leaves_the_name_alone() {
        assert_eq!(corrected_path(&PathBuf::from("image.img"), None), None);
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
