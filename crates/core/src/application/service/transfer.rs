//! Transfer synchronization: stop intents, cancellation flags and active slots.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::domain::download::DownloadId;

/// Why a transfer was stopped. Cleanup uses this, never the download's later state.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StopIntent {
    /// Paused by the user: keep the partial file for a resume.
    Keep,
    /// Cancelled or removed: delete the partial file.
    Discard,
}

/// Cancellation flag and stop reason owned by exactly one transfer run.
pub(super) struct TransferControl {
    flag: AtomicBool,
    intent: AtomicU8,
}

impl TransferControl {
    pub(super) fn new() -> Self {
        Self {
            flag: AtomicBool::new(false),
            intent: AtomicU8::new(StopIntent::Keep as u8),
        }
    }

    /// Records the reason before raising the flag, so the worker never sees a stop without it.
    pub(super) fn stop(&self, intent: StopIntent) {
        self.intent.store(intent as u8, Ordering::SeqCst);
        self.flag.store(true, Ordering::SeqCst);
    }

    pub(super) fn stopped(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub(super) fn intent(&self) -> StopIntent {
        if self.intent.load(Ordering::SeqCst) == StopIntent::Discard as u8 {
            StopIntent::Discard
        } else {
            StopIntent::Keep
        }
    }
}

/// Active-transfer marker and completion signal for one download.
#[derive(Default)]
pub(super) struct TransferSlot {
    running: Mutex<bool>,
    finished: Condvar,
}

impl TransferSlot {
    /// Marks the slot busy. Call under the state lock so a pause cannot interleave.
    pub(super) fn begin(&self) {
        *lock_unpoisoned(&self.running) = true;
    }

    fn end(&self) {
        *lock_unpoisoned(&self.running) = false;
        self.finished.notify_all();
    }

    /// Waits until no transfer runs, returning false when the timeout expires.
    pub(super) fn wait_idle(&self, timeout: Duration) -> bool {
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
pub(super) struct ActiveTransfer {
    slot: Arc<TransferSlot>,
}

impl ActiveTransfer {
    pub(super) fn new(slot: Arc<TransferSlot>) -> Self {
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

/// Transfer slots keyed by download.
pub(super) type Transfers = BTreeMap<DownloadId, Arc<TransferSlot>>;

/// Transfer handles reserved by a download that is starting or resuming.
pub(super) type StartedTransfer = (Arc<TransferControl>, Arc<TransferSlot>);
