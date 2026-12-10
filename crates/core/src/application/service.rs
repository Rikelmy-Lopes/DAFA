//! Download use cases: queueing, lifecycle transitions and transfer orchestration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use url::Url;

use crate::application::config::{Config, ThemePreference};
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::application::ports::{
    Clock, DownloadStorage, DownloadTransport, IdGenerator, Logger, SourceMetadata, TransferRequest,
};
use crate::application::scan::downloads::type_for_extension;
use crate::domain::download::{Download, DownloadId, DownloadState};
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
}

struct ServiceState {
    downloads: BTreeMap<DownloadId, Download>,
    queue: Queue,
}

type TransferLocks = BTreeMap<DownloadId, Arc<Mutex<()>>>;

struct Inner {
    ports: ServicePorts,
    config: RwLock<Config>,
    state: Mutex<ServiceState>,
    cancellations: Mutex<BTreeMap<DownloadId, Arc<AtomicBool>>>,
    // One transfer may keep writing to the partial file after it is cancelled.
    // This lock makes the next transfer wait until the previous one returns.
    transfer_locks: Mutex<TransferLocks>,
    events: Sender<DomainEvent>,
}

fn ensure_capacity(state: &ServiceState, id: &DownloadId) -> Result<(), ApplicationError> {
    if !state.downloads.contains_key(id) {
        return Err(ApplicationError::DownloadNotFound);
    }
    let active = state
        .downloads
        .values()
        .filter(|download| download.state() == DownloadState::Running)
        .count();
    if active >= state.queue.max_concurrent() {
        return Err(ApplicationError::ConcurrencyLimitReached);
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
        let inner = Inner {
            ports,
            config: RwLock::new(config),
            state: Mutex::new(ServiceState {
                downloads: BTreeMap::new(),
                queue,
            }),
            cancellations: Mutex::new(BTreeMap::new()),
            transfer_locks: Mutex::new(BTreeMap::new()),
            events,
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Returns a snapshot of every download in queue order.
    pub fn list_downloads(&self) -> Result<Vec<Download>, ApplicationError> {
        let state = self.state()?;
        let mut result = Vec::with_capacity(state.downloads.len());
        for id in state.queue.order() {
            if let Some(download) = state.downloads.get(id) {
                result.push(download.clone());
            }
        }
        for (id, download) in &state.downloads {
            if !state.queue.contains(id) {
                result.push(download.clone());
            }
        }
        Ok(result)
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

    /// Starts a queued download and runs its transfer to completion.
    pub fn start(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let flag = Arc::new(AtomicBool::new(false));
        let now = self.now();
        {
            let mut state = self.state()?;
            ensure_capacity(&state, id)?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            download.start()?;
            download.begin_timing(now);
        }
        self.cancellations()?.insert(id.clone(), flag.clone());
        self.emit(DomainEvent::DownloadStarted { id: id.clone() });
        self.run_transfer(id, flag)
    }

    /// Pauses a running download.
    pub fn pause(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let now = self.now();
        {
            // Validate the transition before installing the cancellation flag, so a
            // queued download reports InvalidTransition instead of NotFound.
            let mut state = self.state()?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            if download.state() != DownloadState::Running {
                download.pause()?;
            }
        }
        let flag = self.cancel_flag(id)?;
        flag.store(true, Ordering::SeqCst);
        let mut state = self.state()?;
        let download = state
            .downloads
            .get_mut(id)
            .ok_or(ApplicationError::DownloadNotFound)?;
        download.pause()?;
        download.stop_timing(now);
        self.emit(DomainEvent::DownloadPaused { id: id.clone() });
        Ok(())
    }

    /// Resumes a paused download.
    pub fn resume(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let flag = Arc::new(AtomicBool::new(false));
        let now = self.now();
        {
            let mut state = self.state()?;
            ensure_capacity(&state, id)?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            download.resume()?;
            download.begin_timing(now);
        }
        self.cancellations()?.insert(id.clone(), flag.clone());
        self.emit(DomainEvent::DownloadResumed { id: id.clone() });
        self.run_transfer(id, flag)
    }

    /// Cancels a download and removes partial data once it is safe.
    pub fn cancel(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let now = self.now();
        let was_running = {
            let mut state = self.state()?;
            let download = state
                .downloads
                .get_mut(id)
                .ok_or(ApplicationError::DownloadNotFound)?;
            let running = download.state() == DownloadState::Running;
            download.cancel()?;
            download.stop_timing(now);
            running
        };
        if let Ok(flag) = self.cancel_flag(id) {
            flag.store(true, Ordering::SeqCst);
        }
        self.emit(DomainEvent::DownloadCancelled { id: id.clone() });
        if !was_running {
            let destination = self.destination(id)?;
            self.inner.ports.storage.discard(&destination)?;
        }
        Ok(())
    }

    /// Returns a failed or paused download to the queue.
    pub fn retry(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        let mut state = self.state()?;
        let download = state
            .downloads
            .get_mut(id)
            .ok_or(ApplicationError::DownloadNotFound)?;
        download.requeue()?;
        drop(state);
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
            let destination = download.destination().to_path_buf();
            state.downloads.remove(id);
            state.queue.remove(id)?;
            destination
        };
        if let Ok(flag) = self.cancel_flag(id) {
            flag.store(true, Ordering::SeqCst);
        }
        self.inner.ports.storage.discard(&destination)?;
        self.cancellations()?.remove(id);
        self.transfer_locks()?.remove(id);
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }

    fn run_transfer(&self, id: &DownloadId, flag: Arc<AtomicBool>) -> Result<(), ApplicationError> {
        let transfer_lock = self.transfer_lock(id)?;
        let _transfer = transfer_lock
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)?;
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
        let cancellation = flag.clone();
        let cancelled = move || cancellation.load(Ordering::SeqCst);
        let result = self.inner.ports.transport.download(
            &request,
            &mut |downloaded, total| {
                let _ = self.record_progress(id, downloaded, total);
            },
            &cancelled,
        );

        // A newer transfer may already own this download (pause then resume). Only
        // the transfer whose flag is still registered may clean up or publish; an
        // older one must leave the partial file for its successor.
        let owns_transfer = self.owns_transfer(id, &flag);
        if !owns_transfer {
            return Ok(());
        }
        let was_cancelled = self.cancelled(id, &flag);
        let paused = self
            .state()
            .ok()
            .and_then(|state| state.downloads.get(id).map(|download| download.state()))
            .map(|state| state == DownloadState::Paused)
            .unwrap_or(false);
        self.cancellations()?.remove(id);

        if was_cancelled {
            if !paused {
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

    fn cancelled(&self, id: &DownloadId, flag: &AtomicBool) -> bool {
        if flag.load(Ordering::SeqCst) {
            return true;
        }
        self.state()
            .ok()
            .and_then(|state| {
                state
                    .downloads
                    .get(id)
                    .map(|download| download.state() == DownloadState::Cancelled)
            })
            .unwrap_or(true)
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

    fn state(&self) -> Result<std::sync::MutexGuard<'_, ServiceState>, ApplicationError> {
        self.inner
            .state
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    fn cancellations(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, BTreeMap<DownloadId, Arc<AtomicBool>>>, ApplicationError>
    {
        self.inner
            .cancellations
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    fn cancel_flag(&self, id: &DownloadId) -> Result<Arc<AtomicBool>, ApplicationError> {
        self.cancellations()?
            .get(id)
            .cloned()
            .ok_or(ApplicationError::DownloadNotFound)
    }

    /// Returns the single transfer lock for a download, creating it on first use.
    fn transfer_lock(&self, id: &DownloadId) -> Result<Arc<Mutex<()>>, ApplicationError> {
        let mut locks = self.transfer_locks()?;
        Ok(locks
            .entry(id.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone())
    }

    fn transfer_locks(&self) -> Result<std::sync::MutexGuard<'_, TransferLocks>, ApplicationError> {
        self.inner
            .transfer_locks
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Returns true when `flag` is still the cancellation flag of the active transfer.
    fn owns_transfer(&self, id: &DownloadId, flag: &Arc<AtomicBool>) -> bool {
        self.cancellations()
            .ok()
            .and_then(|flags| flags.get(id).map(|current| Arc::ptr_eq(current, flag)))
            .unwrap_or(false)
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
    use crate::application::config::Config;
    use crate::domain::download::DownloadId;
    use crate::domain::errors::DomainError;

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
