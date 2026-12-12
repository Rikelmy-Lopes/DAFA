//! Shared service state, injected ports and lock accessors.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime};

use crate::application::config::{Config, LogLevel};
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::application::ports::{
    BandwidthLimiter, Clock, DownloadRepository, DownloadStorage, DownloadTransport, IdGenerator,
    Logger,
};
use crate::domain::download::{Download, DownloadId};
use crate::domain::queue::Queue;

use super::transfer::{TransferControl, TransferSlot, Transfers};

/// Ports injected into the download service.
pub struct ServicePorts {
    /// HTTP transport adapter.
    pub transport: Arc<dyn DownloadTransport>,
    /// Partial-file storage adapter.
    pub storage: Arc<dyn DownloadStorage>,
    /// Timestamp source.
    pub clock: Arc<dyn Clock>,
    /// Shared bandwidth budget for active transfers.
    pub bandwidth: Arc<dyn BandwidthLimiter>,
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
pub(super) enum PendingAction {
    /// Start a queued download.
    Start,
    /// Resume a paused download.
    Resume,
}

/// One download waiting for a free transfer slot, in the order it was requested.
#[derive(Debug, Clone)]
pub(super) struct PendingStart {
    pub(super) id: DownloadId,
    pub(super) action: PendingAction,
}

pub(super) struct ServiceState {
    pub(super) downloads: BTreeMap<DownloadId, Download>,
    pub(super) queue: Queue,
    // runtime waiting list. `Queue` owns membership and ordering; this list only
    // records which queued members the user asked to start or resume while every
    // transfer slot was busy, and which action to apply. It is strictly first in,
    // first out, and every entry stays a member of `queue` in the `Queued` state.
    pub(super) pending: VecDeque<PendingStart>,
}

pub(super) struct Inner {
    pub(super) ports: ServicePorts,
    pub(super) config: RwLock<Config>,
    pub(super) bandwidth: Arc<dyn BandwidthLimiter>,
    pub(super) state: Mutex<ServiceState>,
    /// Serializes claims so transfers start in pending order.
    pub(super) claims: Mutex<()>,
    pub(super) controls: Mutex<BTreeMap<DownloadId, Arc<TransferControl>>>,
    // Serializes configuration replacements and speed previews so a preview
    // cannot overwrite a newer value read from a stale snapshot.
    pub(super) config_updates: Mutex<()>,
    // Monotonic order of speed-limit requests. The highest request wins, so a
    // late thread that entered the call earlier cannot overwrite a newer one.
    pub(super) speed_requests: AtomicU64,
    pub(super) applied_speed_request: AtomicU64,
    // One transfer may keep writing to the partial file after it is cancelled.
    // The next transfer waits on this slot until the previous one returns.
    pub(super) transfers: Mutex<Transfers>,
    // Serializes snapshot writes so two downloads cannot replace the file at once.
    pub(super) persistence: Mutex<()>,
    // Once set, no new transfer starts; shutdown is draining the active ones.
    pub(super) stopping: AtomicBool,
    pub(super) events: Sender<DomainEvent>,
}

/// Application use cases for the download queue.
#[derive(Clone)]
pub struct DownloadService {
    pub(super) inner: Arc<Inner>,
}

impl DownloadService {
    /// Returns true once shutdown has stopped new work.
    pub(super) fn stopping(&self) -> bool {
        self.inner
            .stopping
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(super) fn state(&self) -> Result<MutexGuard<'_, ServiceState>, ApplicationError> {
        self.inner
            .state
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    pub(super) fn controls(
        &self,
    ) -> Result<MutexGuard<'_, BTreeMap<DownloadId, Arc<TransferControl>>>, ApplicationError> {
        self.inner
            .controls
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Returns the lock that serializes queue claims.
    pub(super) fn claim_lock(&self) -> Result<MutexGuard<'_, ()>, ApplicationError> {
        self.inner
            .claims
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Returns the active-transfer slot, creating it on first use.
    pub(super) fn transfer_slot(
        &self,
        id: &DownloadId,
    ) -> Result<Arc<TransferSlot>, ApplicationError> {
        let mut transfers = self.transfers()?;
        Ok(transfers
            .entry(id.clone())
            .or_insert_with(|| Arc::new(TransferSlot::default()))
            .clone())
    }

    /// Waits for the previous transfer with the configured limit.
    pub(super) fn idle_transfer_slot(
        &self,
        id: &DownloadId,
    ) -> Result<Arc<TransferSlot>, ApplicationError> {
        let slot = self.transfer_slot(id)?;
        if !slot.wait_idle(self.inner.ports.transfer_wait_timeout) {
            return Err(ApplicationError::PreviousTransferStillRunning);
        }
        Ok(slot)
    }

    pub(super) fn transfers(&self) -> Result<MutexGuard<'_, Transfers>, ApplicationError> {
        self.inner
            .transfers
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Drops the slot once the download can no longer start again.
    pub(super) fn drop_transfer_slot(&self, id: &DownloadId) -> Result<(), ApplicationError> {
        self.transfers()?.remove(id);
        Ok(())
    }

    pub(super) fn destination(&self, id: &DownloadId) -> Result<PathBuf, ApplicationError> {
        let state = self.state()?;
        state
            .downloads
            .get(id)
            .map(|download| download.destination().to_path_buf())
            .ok_or(ApplicationError::DownloadNotFound)
    }

    /// Returns the destination of every tracked download.
    pub(super) fn tracked_destinations(&self) -> Result<Vec<PathBuf>, ApplicationError> {
        let state = self.state()?;
        Ok(state
            .downloads
            .values()
            .map(|download| download.destination().to_path_buf())
            .collect())
    }

    /// Returns the current time from the injected clock.
    pub fn now(&self) -> SystemTime {
        self.inner.ports.clock.now()
    }

    /// Records a download lifecycle event with its stable ID and redacted URL.
    pub(super) fn log_download(
        &self,
        level: LogLevel,
        id: &DownloadId,
        event: &str,
        message: &str,
    ) {
        let url = self.download_url(id).unwrap_or_default();
        self.inner
            .ports
            .logger
            .download(level, id.as_str(), &url, event, message);
    }

    fn download_url(&self, id: &DownloadId) -> Option<String> {
        let state = self.state().ok()?;
        state
            .downloads
            .get(id)
            .map(|download| download.url().to_owned())
    }
}
