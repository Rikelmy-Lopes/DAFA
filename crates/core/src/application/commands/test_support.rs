//! Test fixtures and fakes for command unit tests.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    mpsc::{self, Receiver},
    Arc, Barrier, Condvar, Mutex,
};
use std::time::{Duration, Instant, SystemTime};

use crate::application::config::Config;
use crate::application::events::DomainEvent;
use crate::application::ports::{
    BandwidthLimiter, Clock, ConfigRepository, DownloadRepository, DownloadRepositoryError,
    DownloadStorage, DownloadTransport, FileOpener, IdGenerator, Logger, OpenError, PartialWriter,
    RandomAccessWriter, StorageError, TransferOutcome, TransferRequest, TransportError,
};
use crate::application::rate_limiter::BandwidthCoordinator;
use crate::application::service::{DownloadService, ServicePorts};
use crate::application::settings::SettingsService;
use crate::domain::download::{DownloadId, DownloadSnapshot, DownloadState};

pub(crate) struct Fixture {
    pub(crate) service: Arc<DownloadService>,
    pub(crate) settings: Arc<SettingsService>,
    pub(crate) receiver: Mutex<Receiver<DomainEvent>>,
    pub(crate) storage: Arc<MemoryStorage>,
    pub(crate) repository: Arc<MemoryDownloadRepository>,
    pub(crate) opener: Arc<RecordingOpener>,
    pub(crate) config: Config,
    pub(crate) transport: Arc<dyn DownloadTransport>,
    pub(crate) logger: Arc<RecordingLogger>,
}

pub(crate) fn fixture() -> Fixture {
    fixture_with(Arc::new(FakeTransport), Config::default())
}

pub(crate) fn fixture_with(transport: Arc<dyn DownloadTransport>, config: Config) -> Fixture {
    fixture_with_timeout(transport, config, Duration::from_secs(5))
}

pub(crate) fn fixture_with_timeout(
    transport: Arc<dyn DownloadTransport>,
    config: Config,
    transfer_wait_timeout: Duration,
) -> Fixture {
    fixture_full(
        transport,
        config,
        transfer_wait_timeout,
        Arc::new(FixedClock),
    )
}

pub(crate) fn fixture_with_clock(
    transport: Arc<dyn DownloadTransport>,
    config: Config,
    clock: Arc<dyn Clock>,
) -> Fixture {
    fixture_full(transport, config, Duration::from_secs(5), clock)
}

fn fixture_full(
    transport: Arc<dyn DownloadTransport>,
    config: Config,
    transfer_wait_timeout: Duration,
    clock: Arc<dyn Clock>,
) -> Fixture {
    let (sender, receiver) = mpsc::channel();
    let storage = Arc::new(MemoryStorage::default());
    let repository = Arc::new(MemoryDownloadRepository::default());
    let logger = Arc::new(RecordingLogger::default());
    let bandwidth: Arc<dyn BandwidthLimiter> = Arc::new(BandwidthCoordinator::new(
        config.download_speed_limit,
        Arc::clone(&clock),
    ));
    let service = Arc::new(
        DownloadService::new(
            ServicePorts {
                transport: transport.clone(),
                storage: storage.clone(),
                clock,
                bandwidth,
                ids: Arc::new(SequentialIds::default()),
                logger: logger.clone(),
                downloads: repository.clone(),
                transfer_wait_timeout,
            },
            config.clone(),
            sender,
        )
        .expect("service"),
    );
    let settings = Arc::new(
        SettingsService::new(Arc::new(MemoryConfig::default()), Arc::new(NoopLogger))
            .expect("settings"),
    );
    Fixture {
        service,
        settings,
        receiver: Mutex::new(receiver),
        storage,
        repository,
        opener: Arc::new(RecordingOpener::default()),
        config,
        transport,
        logger,
    }
}

/// Polls a condition until it holds, failing after a bounded wait.
pub(crate) fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until one download reaches the expected lifecycle state.
pub(crate) fn wait_for_state(test: &Fixture, id: &DownloadId, expected: DownloadState) {
    wait_until(
        || {
            test.service
                .list_downloads()
                .expect("list")
                .iter()
                .find(|download| download.id() == id)
                .is_some_and(|download| download.state() == expected)
        },
        &format!("download {} to become {expected:?}", id.as_str()),
    );
}

/// Waits until the expected number of downloads complete.
pub(crate) fn wait_for_completion(test: &Fixture, count: usize) {
    wait_until(
        || {
            test.service
                .list_downloads()
                .expect("list")
                .iter()
                .filter(|download| download.state() == DownloadState::Completed)
                .count()
                >= count
        },
        &format!("{count} completed downloads"),
    );
}

pub(crate) struct FakeTransport;

impl DownloadTransport for FakeTransport {
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        on_progress(5, Some(10));
        if cancelled() {
            return Err(TransportError::Cancelled);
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

pub(crate) struct GatedTransport {
    pub(crate) entered: Arc<Barrier>,
    pub(crate) release: Arc<Barrier>,
}

impl GatedTransport {
    pub(crate) fn new(entered: Arc<Barrier>, release: Arc<Barrier>) -> Self {
        Self { entered, release }
    }
}

impl DownloadTransport for GatedTransport {
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        self.entered.wait();
        self.release.wait();
        if cancelled() {
            return Err(TransportError::Cancelled);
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

#[derive(Default)]
pub(crate) struct Gate {
    entered: Mutex<usize>,
    arrived: Condvar,
    release: Mutex<bool>,
}

impl Gate {
    pub(crate) fn wait(&self) {
        {
            let mut entered = self.entered.lock().expect("lock");
            *entered += 1;
            self.arrived.notify_all();
        }
        let mut released = self.release.lock().expect("lock");
        while !*released {
            released = self.arrived.wait(released).expect("lock");
        }
    }

    /// Waits until `count` workers reach the gate, failing instead of hanging.
    pub(crate) fn wait_entered(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut entered = self.entered.lock().expect("lock");
        while *entered < count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let seen = *entered;
            assert!(
                !remaining.is_zero(),
                "gate timed out waiting for {count} entrants, saw {seen}"
            );
            let (guard, timed_out) = self.arrived.wait_timeout(entered, remaining).expect("lock");
            entered = guard;
            if timed_out.timed_out() && *entered < count {
                let seen = *entered;
                panic!("gate timed out waiting for {count} entrants, saw {seen}");
            }
        }
    }

    pub(crate) fn release(&self) {
        *self.release.lock().expect("lock") = true;
        self.arrived.notify_all();
    }
}

pub(crate) struct GateTransport(pub(crate) Arc<Gate>);

impl DownloadTransport for GateTransport {
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        self.0.wait();
        if cancelled() {
            return Err(TransportError::Cancelled);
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

/// Records the order in which transfers begin, then blocks on a shared gate.
pub(crate) struct SequenceTransport {
    gate: Arc<Gate>,
    order: Mutex<Vec<String>>,
}

impl SequenceTransport {
    pub(crate) fn new(gate: Arc<Gate>) -> Self {
        Self {
            gate,
            order: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn order(&self) -> Vec<String> {
        self.order.lock().expect("lock").clone()
    }
}

impl DownloadTransport for SequenceTransport {
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        self.order.lock().expect("lock").push(request.url.clone());
        self.gate.wait();
        if cancelled() {
            return Err(TransportError::Cancelled);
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

#[derive(Default)]
pub(crate) struct PanicOnceTransport {
    calls: std::sync::atomic::AtomicUsize,
}

impl DownloadTransport for PanicOnceTransport {
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            panic!("transport panic");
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

pub(crate) struct FailingTransport;

impl DownloadTransport for FailingTransport {
    fn download(
        &self,
        _request: &TransferRequest,
        _on_progress: &mut dyn FnMut(u64, Option<u64>),
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        Err(TransportError::HttpStatus(404))
    }
}

pub(crate) struct MemoryWriter;

impl PartialWriter for MemoryWriter {
    fn append(&mut self, _bytes: &[u8]) -> Result<(), StorageError> {
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<(), StorageError> {
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct MemoryDownloadRepository {
    records: Mutex<Vec<DownloadSnapshot>>,
    warnings: Mutex<Vec<String>>,
}

impl MemoryDownloadRepository {
    /// Makes the next load report a recoverable problem.
    pub(crate) fn warn_on_load(&self, warning: &str) {
        self.warnings.lock().expect("lock").push(warning.to_owned());
    }

    /// Replaces the persisted records, simulating a saved state from a previous run.
    pub(crate) fn seed(&self, records: Vec<DownloadSnapshot>) {
        *self.records.lock().expect("lock") = records;
    }
}

impl DownloadRepository for MemoryDownloadRepository {
    fn load(
        &self,
    ) -> Result<crate::application::ports::LoadReport<Vec<DownloadSnapshot>>, DownloadRepositoryError>
    {
        let records = self.records.lock().expect("lock").clone();
        let warnings = self.warnings.lock().expect("lock").clone();
        Ok(crate::application::ports::LoadReport {
            value: records,
            warnings,
        })
    }

    fn save(&self, downloads: &[DownloadSnapshot]) -> Result<(), DownloadRepositoryError> {
        *self.records.lock().expect("lock") = downloads.to_vec();
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct MemoryStorage {
    pub(crate) discarded: Mutex<Vec<PathBuf>>,
    pub(crate) renamed: Mutex<Vec<(PathBuf, PathBuf)>>,
    files: Mutex<HashSet<PathBuf>>,
    lengths: Mutex<HashMap<PathBuf, u64>>,
    validators: Mutex<HashMap<PathBuf, String>>,
}

impl MemoryStorage {
    /// Records the size of the partial file for a destination.
    pub(crate) fn set_existing_len(&self, destination: &Path, len: u64) {
        self.lengths
            .lock()
            .expect("lock")
            .insert(destination.to_path_buf(), len);
    }
}

struct MemoryRandomAccessWriter;

impl RandomAccessWriter for MemoryRandomAccessWriter {
    fn write_at(&mut self, _offset: u64, _bytes: &[u8]) -> Result<(), StorageError> {
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<(), StorageError> {
        Ok(())
    }
}

impl DownloadStorage for MemoryStorage {
    fn existing_len(&self, destination: &Path) -> Result<u64, StorageError> {
        Ok(*self
            .lengths
            .lock()
            .expect("lock")
            .get(destination)
            .unwrap_or(&0))
    }

    fn random_access_len(&self, _destination: &Path) -> Result<u64, StorageError> {
        Ok(0)
    }

    fn progress_path(&self, destination: &Path) -> Result<PathBuf, StorageError> {
        let file_name = destination
            .file_name()
            .ok_or(StorageError::MissingFileName)?;
        let mut name = file_name.to_os_string();
        name.push(".segments.json");
        Ok(destination.with_file_name(name))
    }

    fn reset(&self, destination: &Path) -> Result<(), StorageError> {
        self.validators.lock().expect("lock").remove(destination);
        Ok(())
    }

    fn open_writer(&self, _destination: &Path) -> Result<Box<dyn PartialWriter>, StorageError> {
        Ok(Box::new(MemoryWriter))
    }

    fn preallocate(
        &self,
        _destination: &Path,
        _size: u64,
    ) -> Result<Box<dyn RandomAccessWriter>, StorageError> {
        Ok(Box::new(MemoryRandomAccessWriter))
    }

    fn resume_validator(&self, destination: &Path) -> Result<Option<String>, StorageError> {
        Ok(self
            .validators
            .lock()
            .expect("lock")
            .get(destination)
            .cloned())
    }

    fn save_resume_validator(
        &self,
        destination: &Path,
        validator: Option<&str>,
    ) -> Result<(), StorageError> {
        match validator {
            Some(value) => {
                self.validators
                    .lock()
                    .expect("lock")
                    .insert(destination.to_path_buf(), value.to_owned());
            }
            None => {
                self.validators.lock().expect("lock").remove(destination);
            }
        }
        Ok(())
    }

    fn finalize(
        &self,
        destination: &Path,
        _layout: crate::application::ports::PartialLayout,
    ) -> Result<PathBuf, StorageError> {
        self.validators.lock().expect("lock").remove(destination);
        let mut files = self.files.lock().expect("lock");
        let target = crate::application::naming::unique_path(destination, |candidate| {
            !files.contains(candidate)
        });
        files.insert(target.clone());
        Ok(target)
    }

    fn unique_destination(
        &self,
        destination: &Path,
        reserved: &[PathBuf],
    ) -> Result<PathBuf, StorageError> {
        let files = self.files.lock().expect("lock");
        Ok(crate::application::naming::unique_path(
            destination,
            |candidate| {
                !files.contains(candidate) && !reserved.iter().any(|taken| taken == candidate)
            },
        ))
    }

    fn discard(&self, destination: &Path) -> Result<(), StorageError> {
        self.discarded
            .lock()
            .expect("lock")
            .push(destination.to_path_buf());
        self.files.lock().expect("lock").remove(destination);
        self.validators.lock().expect("lock").remove(destination);
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<PathBuf, StorageError> {
        self.renamed
            .lock()
            .expect("lock")
            .push((from.to_path_buf(), to.to_path_buf()));
        Ok(to.to_path_buf())
    }
}

pub(crate) struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

/// Blocks the first clock read after a transfer returns, exposing the gap
/// between the transport result and the final state transition.
pub(crate) struct CompletionClock {
    armed: AtomicBool,
    gate: Arc<Gate>,
}

impl CompletionClock {
    pub(crate) fn new(gate: Arc<Gate>) -> Self {
        Self {
            armed: AtomicBool::new(false),
            gate,
        }
    }

    /// Arms the clock so the next `now` call waits on the gate.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }
}

impl Clock for CompletionClock {
    fn now(&self) -> SystemTime {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.gate.wait();
        }
        SystemTime::UNIX_EPOCH
    }
}

/// Completes the transfer, then arms a completion clock before returning.
pub(crate) struct CompletionTransport {
    clock: Arc<CompletionClock>,
}

impl CompletionTransport {
    pub(crate) fn new(clock: Arc<CompletionClock>) -> Self {
        Self { clock }
    }
}

impl DownloadTransport for CompletionTransport {
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        _cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        on_progress(10, Some(10));
        self.clock.arm();
        Ok(TransferOutcome {
            downloaded: 10,
            total: Some(10),
            extension: Some("jpg".to_owned()),
            destination: request.destination.clone(),
        })
    }
}

#[derive(Default)]
pub(crate) struct SequentialIds {
    next: Mutex<u64>,
}

impl IdGenerator for SequentialIds {
    fn next_download_id(&self) -> DownloadId {
        let mut next = self.next.lock().expect("lock");
        *next += 1;
        DownloadId::new(format!("dl-{next}")).expect("valid id")
    }
}

#[derive(Default)]
pub(crate) struct RecordingOpener {
    opened: Mutex<Vec<PathBuf>>,
}

impl RecordingOpener {
    pub(crate) fn opened(&self) -> Vec<PathBuf> {
        self.opened.lock().expect("lock").clone()
    }
}

impl FileOpener for RecordingOpener {
    fn open(&self, path: &Path) -> Result<(), OpenError> {
        self.opened.lock().expect("lock").push(path.to_path_buf());
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct RecordingLogger {
    warnings: Mutex<Vec<String>>,
}

impl RecordingLogger {
    pub(crate) fn warnings(&self) -> Vec<String> {
        self.warnings.lock().expect("lock").clone()
    }
}

impl Logger for RecordingLogger {
    fn info(&self, _message: &str) {}
    fn warn(&self, message: &str) {
        self.warnings.lock().expect("lock").push(message.to_owned());
    }
    fn error(&self, _message: &str) {}
    fn debug(&self, _message: &str) {}
    fn download(
        &self,
        _level: crate::application::config::LogLevel,
        _id: &str,
        _url: &str,
        _event: &str,
        _message: &str,
    ) {
    }
}

pub(crate) struct NoopLogger;

impl Logger for NoopLogger {
    fn info(&self, _message: &str) {}
    fn warn(&self, _message: &str) {}
    fn error(&self, _message: &str) {}
    fn debug(&self, _message: &str) {}
    fn download(
        &self,
        _level: crate::application::config::LogLevel,
        _id: &str,
        _url: &str,
        _event: &str,
        _message: &str,
    ) {
    }
}

#[derive(Default)]
pub(crate) struct MemoryConfig {
    pub(crate) saved: Mutex<Option<Config>>,
}

impl ConfigRepository for MemoryConfig {
    fn load(
        &self,
    ) -> Result<
        crate::application::ports::LoadReport<Config>,
        crate::application::config::ConfigError,
    > {
        Ok(crate::application::ports::LoadReport::clean(
            Config::default(),
        ))
    }

    fn save(&self, config: &Config) -> Result<(), crate::application::config::ConfigError> {
        *self.saved.lock().expect("lock") = Some(config.clone());
        Ok(())
    }
}

impl Fixture {
    pub(crate) fn context(&self) -> crate::application::commands::CommandContext {
        crate::application::commands::CommandContext {
            downloads: self.service.clone(),
            settings: self.settings.clone(),
            opener: self.opener.clone(),
        }
    }

    /// Builds a second service over the same persisted state, simulating a restart.
    pub(crate) fn restarted_service(&self) -> Arc<DownloadService> {
        let (sender, _receiver) = mpsc::channel();
        Arc::new(
            DownloadService::new(
                ServicePorts {
                    transport: self.transport.clone(),
                    storage: self.storage.clone(),
                    clock: Arc::new(FixedClock),
                    bandwidth: Arc::new(BandwidthCoordinator::new(
                        self.config.download_speed_limit,
                        Arc::new(FixedClock),
                    )),
                    ids: Arc::new(SequentialIds::default()),
                    logger: self.logger.clone(),
                    downloads: self.repository.clone(),
                    transfer_wait_timeout: Duration::from_secs(5),
                },
                self.config.clone(),
                sender,
            )
            .expect("service"),
        )
    }

    pub(crate) fn drain(&self) -> Vec<DomainEvent> {
        self.receiver
            .lock()
            .expect("lock")
            .try_iter()
            .collect::<Vec<_>>()
    }

    /// Waits up to `timeout` for the next domain event.
    pub(crate) fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<DomainEvent, std::sync::mpsc::RecvTimeoutError> {
        self.receiver.lock().expect("lock").recv_timeout(timeout)
    }
}
