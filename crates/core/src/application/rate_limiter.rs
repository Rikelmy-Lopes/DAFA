//! Preset speed limits and the shared bandwidth budget for active transfers.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use crate::application::ports::BandwidthLimiter;
use crate::application::ports::Clock;
use crate::domain::download::DownloadId;

/// Preset download speed limits in bytes per second, lowest first.
///
/// The last entry is `0`, which means unlimited. The settings slider maps one
/// position per entry, so a stored value is always one of these presets.
pub const SPEED_PRESETS: [u64; 15] = [
    128 * 1024,
    256 * 1024,
    512 * 1024,
    1024 * 1024,
    2 * 1024 * 1024,
    3 * 1024 * 1024,
    4 * 1024 * 1024,
    5 * 1024 * 1024,
    10 * 1024 * 1024,
    20 * 1024 * 1024,
    25 * 1024 * 1024,
    50 * 1024 * 1024,
    75 * 1024 * 1024,
    100 * 1024 * 1024,
    0,
];

/// Returns the preset position matching a byte rate, or `None` when it is not
/// one of the fixed steps.
pub fn speed_preset_index(bytes_per_second: u64) -> Option<usize> {
    SPEED_PRESETS
        .iter()
        .position(|&preset| preset == bytes_per_second)
}

/// Returns the nearest preset position for a byte rate that is not a preset.
/// Zero means unlimited and is never treated as a small positive rate.
pub fn nearest_speed_preset_index(bytes_per_second: u64) -> usize {
    if bytes_per_second == 0 {
        return SPEED_PRESETS.len() - 1;
    }
    SPEED_PRESETS[..SPEED_PRESETS.len() - 1]
        .iter()
        .enumerate()
        .min_by_key(|(_, preset)| preset.abs_diff(bytes_per_second))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// Token bucket that caps the combined bandwidth of every active transfer.
///
/// A transfer registers with [`BandwidthLimiter::begin`] and withdraws with
/// [`BandwidthLimiter::end`]. While it runs it receives an equal share of the
/// global cap; the share is recomputed on every registration change, so a
/// download starting, pausing, finishing or cancelling immediately rebalances
/// the remaining ones. Queued and paused transfers are not registered, so they
/// hold no bandwidth.
///
/// A per-download cap can be layered on top of the global cap for future
/// per-transfer limits. It never raises the global cap.
pub struct BandwidthCoordinator {
    state: Mutex<State>,
    available: Condvar,
    // Lock-free fast path for the unlimited case, where no accounting is needed.
    limited: AtomicBool,
}

#[derive(Clone)]
struct Bucket {
    tokens: u64,
    rate: u64,
}

struct State {
    limit: u64,
    active: HashSet<DownloadId>,
    overrides: HashMap<DownloadId, u64>,
    global: Bucket,
    per_download: HashMap<DownloadId, Bucket>,
    last_refill: SystemTime,
    clock: Arc<dyn Clock>,
}

impl BandwidthCoordinator {
    /// Creates a coordinator for a global cap, where zero means unlimited.
    pub fn new(limit: u64, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now();
        Self {
            state: Mutex::new(State {
                limit,
                active: HashSet::new(),
                overrides: HashMap::new(),
                global: Bucket {
                    tokens: 0,
                    rate: limit,
                },
                per_download: HashMap::new(),
                last_refill: now,
                clock,
            }),
            available: Condvar::new(),
            limited: AtomicBool::new(limit > 0),
        }
    }

    /// Sets a per-download cap, or clears it when `limit` is `None` or zero.
    ///
    /// The global cap still applies on top of this value.
    pub fn set_download_limit(&self, download: &DownloadId, limit: Option<u64>) {
        let mut state = self.lock();
        match limit.filter(|value| *value > 0) {
            Some(limit) => {
                state.overrides.insert(download.clone(), limit);
            }
            None => {
                state.overrides.remove(download);
            }
        }
        self.refresh_limited(&state);
        self.refill(&mut state);
        self.available.notify_all();
    }
}

impl BandwidthLimiter for BandwidthCoordinator {
    fn begin(&self, download: &DownloadId) {
        let mut state = self.lock();
        state.active.insert(download.clone());
        state
            .per_download
            .entry(download.clone())
            .or_insert(Bucket { tokens: 0, rate: 0 });
        self.refill(&mut state);
        self.available.notify_all();
    }

    fn end(&self, download: &DownloadId) {
        let mut state = self.lock();
        state.active.remove(download);
        state.per_download.remove(download);
        self.refill(&mut state);
        self.available.notify_all();
    }

    fn share(&self, download: &DownloadId) -> u64 {
        if !self.limited.load(Ordering::Relaxed) {
            return 0;
        }
        let state = self.lock();
        if state.active.contains(download) {
            effective_rate(&state, download)
        } else {
            0
        }
    }

    fn acquire(&self, download: &DownloadId, bytes: u64, cancelled: &dyn Fn() -> bool) -> bool {
        if !self.limited.load(Ordering::Relaxed) {
            return !cancelled();
        }
        let mut state = self.lock();
        // Register on demand so a caller cannot consume bandwidth uncounted.
        let registered = !state.active.contains(download);
        if registered {
            state.active.insert(download.clone());
            state
                .per_download
                .entry(download.clone())
                .or_insert(Bucket { tokens: 0, rate: 0 });
        }
        loop {
            if cancelled() {
                if registered {
                    state.active.remove(download);
                    state.per_download.remove(download);
                }
                return false;
            }
            self.refill(&mut state);
            let rate = effective_rate(&state, download);
            if rate == 0 {
                return true;
            }
            // The caller sized `bytes` from a share that may have shrunk since.
            // A bucket never holds more than its current rate, so a larger
            // request would wait forever. Grant at most what can ever refill.
            let bytes = clamp_to_rate(state.limit, rate, bytes);
            let global_ok = state.limit == 0 || state.global.tokens >= bytes;
            let own_ok = state
                .per_download
                .get(download)
                .is_some_and(|bucket| bucket.tokens >= bytes);
            if global_ok && own_ok {
                if state.limit > 0 {
                    state.global.tokens -= bytes;
                }
                if let Some(bucket) = state.per_download.get_mut(download) {
                    bucket.tokens -= bytes;
                }
                self.available.notify_all();
                return true;
            }
            let wait = self.wait_duration(&state, download, bytes);
            state = self
                .available
                .wait_timeout(state, wait)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }

    fn set_limit(&self, bytes_per_second: u64) {
        let mut state = self.lock();
        state.limit = bytes_per_second;
        self.refresh_limited(&state);
        self.refill(&mut state);
        self.available.notify_all();
    }
}

impl BandwidthCoordinator {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Keeps the lock-free fast path in sync with the configured caps.
    fn refresh_limited(&self, state: &State) {
        let limited = state.limit > 0 || !state.overrides.is_empty();
        self.limited.store(limited, Ordering::Relaxed);
    }

    /// Adds elapsed time to every bucket, rescaling shares when the active
    /// count or the global cap changed since the previous refill.
    fn refill(&self, state: &mut State) {
        let now = state.clock.now();
        let elapsed = now
            .duration_since(state.last_refill)
            .unwrap_or(Duration::ZERO);
        state.last_refill = now;

        if state.limit == 0 && state.overrides.is_empty() {
            state.global.tokens = u64::MAX;
            return;
        }

        if state.limit == 0 {
            state.global.tokens = u64::MAX;
        } else {
            let refreshed = state.global.tokens as f64 + elapsed.as_secs_f64() * state.limit as f64;
            state.global.tokens = refreshed.min(state.limit as f64) as u64;
        }

        let active_count = state.active.len().max(1);
        let active: Vec<DownloadId> = state.active.iter().cloned().collect();
        for download in active {
            let rate = effective_rate_with_active(state, &download, active_count);
            let bucket = state
                .per_download
                .entry(download)
                .or_insert(Bucket { tokens: 0, rate: 0 });
            if rate == 0 {
                bucket.tokens = 0;
                bucket.rate = 0;
                continue;
            }
            let scaled = if bucket.rate == 0 {
                0.0
            } else {
                bucket.tokens as f64 * rate as f64 / bucket.rate as f64
            };
            bucket.tokens = (scaled + elapsed.as_secs_f64() * rate as f64).min(rate as f64) as u64;
            bucket.rate = rate;
        }
    }

    /// Waits briefly enough to notice cancellation, then re-checks the buckets.
    fn wait_duration(&self, state: &State, download: &DownloadId, bytes: u64) -> Duration {
        let mut seconds = 0.0_f64;
        if state.limit > 0 {
            let deficit = bytes.saturating_sub(state.global.tokens) as f64;
            seconds = seconds.max(deficit / state.limit as f64);
        }
        if let Some(bucket) = state.per_download.get(download) {
            let deficit = bytes.saturating_sub(bucket.tokens) as f64;
            seconds = seconds.max(deficit / bucket.rate.max(1) as f64);
        }
        if !seconds.is_finite() {
            seconds = 1.0;
        }
        Duration::from_millis((seconds.clamp(0.001, 0.25) * 1000.0) as u64)
    }
}

/// Returns the rate one download may use, or zero when it is unlimited.
fn effective_rate(state: &State, download: &DownloadId) -> u64 {
    effective_rate_with_active(state, download, state.active.len().max(1))
}

/// Caps a request at the largest amount the buckets can ever refill.
fn clamp_to_rate(limit: u64, rate: u64, bytes: u64) -> u64 {
    let global = if limit == 0 { u64::MAX } else { limit };
    bytes.min(rate).min(global)
}

fn effective_rate_with_active(state: &State, download: &DownloadId, active_count: usize) -> u64 {
    if let Some(limit) = state
        .overrides
        .get(download)
        .copied()
        .filter(|value| *value > 0)
    {
        return limit;
    }
    if state.limit == 0 {
        return 0;
    }
    // A cap smaller than the active count still needs at least one byte per
    // second; the presets and the concurrency limit keep this far from reality.
    (state.limit / active_count.max(1) as u64).max(1)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    struct ManualClock {
        now: Mutex<SystemTime>,
    }

    impl ManualClock {
        fn new() -> Self {
            Self {
                now: Mutex::new(SystemTime::UNIX_EPOCH),
            }
        }

        fn advance(&self, duration: Duration) {
            *self.now.lock().expect("clock lock") += duration;
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> SystemTime {
            *self.now.lock().expect("clock lock")
        }
    }

    fn id(name: &str) -> DownloadId {
        DownloadId::new(name).expect("valid id")
    }

    fn coordinator(limit: u64, clock: Arc<ManualClock>) -> Arc<BandwidthCoordinator> {
        Arc::new(BandwidthCoordinator::new(limit, clock))
    }

    fn global_tokens(coordinator: &BandwidthCoordinator) -> u64 {
        coordinator.state.lock().expect("state lock").global.tokens
    }

    fn download_tokens(coordinator: &BandwidthCoordinator, download: &DownloadId) -> u64 {
        coordinator
            .state
            .lock()
            .expect("state lock")
            .per_download
            .get(download)
            .map_or(0, |bucket| bucket.tokens)
    }

    /// Refills the buckets without consuming bandwidth.
    fn tick(coordinator: &BandwidthCoordinator, download: &DownloadId) {
        assert!(coordinator.acquire(download, 0, &never_cancelled()));
    }

    fn never_cancelled() -> impl Fn() -> bool {
        || false
    }

    fn immediately_cancelled() -> impl Fn() -> bool {
        || true
    }

    #[test]
    fn presets_end_with_unlimited_and_stay_ascending() {
        assert_eq!(SPEED_PRESETS.len(), 15);
        assert_eq!(SPEED_PRESETS[14], 0);
        assert_eq!(SPEED_PRESETS[13], 100 * 1024 * 1024);
        for pair in SPEED_PRESETS[..14].windows(2) {
            assert!(pair[0] < pair[1]);
        }
        for (index, preset) in SPEED_PRESETS.iter().enumerate() {
            assert_eq!(speed_preset_index(*preset), Some(index));
        }
    }

    #[test]
    fn nearest_preset_handles_unknown_values() {
        assert_eq!(nearest_speed_preset_index(12345), 0);
        assert_eq!(nearest_speed_preset_index(3 * 1024 * 1024 + 1), 5);
        assert_eq!(nearest_speed_preset_index(200 * 1024 * 1024), 13);
        assert_eq!(nearest_speed_preset_index(0), 14);
    }

    #[test]
    fn unlimited_transfers_pass_without_waiting() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(0, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));

        assert!(coordinator.acquire(&id("dl-1"), 64 * 1024, &never_cancelled()));
        assert!(coordinator.acquire(&id("dl-2"), 64 * 1024, &never_cancelled()));
    }

    #[test]
    fn a_single_download_receives_the_whole_cap() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(global_tokens(&coordinator), 1000);
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 1000);
        assert!(coordinator.acquire(&id("dl-1"), 1000, &never_cancelled()));
        assert_eq!(global_tokens(&coordinator), 0);
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 0);
    }

    #[test]
    fn concurrent_downloads_split_the_cap() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 500);
        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 500);
        assert!(!coordinator.acquire(&id("dl-1"), 501, &immediately_cancelled()));
        assert!(coordinator.acquire(&id("dl-1"), 500, &never_cancelled()));
        assert_eq!(global_tokens(&coordinator), 500);
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 0);
        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 500);
    }

    #[test]
    fn ending_a_download_raises_the_remaining_share() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-2"));
        assert!(!coordinator.acquire(&id("dl-2"), 1000, &immediately_cancelled()));

        coordinator.end(&id("dl-1"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-2"));

        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 1000);
        assert!(coordinator.acquire(&id("dl-2"), 1000, &never_cancelled()));
        assert_eq!(global_tokens(&coordinator), 0);
    }

    #[test]
    fn ending_a_download_immediately_raises_the_remaining_share() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 500);
        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 500);

        coordinator.end(&id("dl-1"));

        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 1000);
        assert!(coordinator.acquire(&id("dl-2"), 1000, &never_cancelled()));
        assert_eq!(global_tokens(&coordinator), 0);
    }

    #[test]
    fn an_inactive_download_has_no_share() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(coordinator.share(&id("dl-2")), 0);
        assert_eq!(coordinator.share(&id("dl-1")), 1000);
    }

    #[test]
    fn a_slice_sized_before_a_new_share_is_clamped_to_the_current_rate() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(128 * 1024, Arc::clone(&clock));
        for index in 1..=9 {
            coordinator.begin(&id(&format!("dl-{index}")));
        }
        let download = id("dl-1");
        let slice = coordinator.share(&download);
        assert!(slice > 0);

        // A tenth transfer lowers the share below the already chosen slice.
        coordinator.begin(&id("dl-10"));
        clock.advance(Duration::from_secs(2));

        let (sender, receiver) = mpsc::channel();
        let worker = Arc::clone(&coordinator);
        let handle = thread::spawn(move || {
            let granted = worker.acquire(&download, slice, &never_cancelled());
            sender.send(granted).ok();
        });

        assert!(matches!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true)
        ));
        handle.join().expect("acquire thread");
    }

    #[test]
    fn switching_from_unlimited_to_limited_starts_accounting() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(0, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        assert!(coordinator.acquire(&id("dl-1"), 64 * 1024, &never_cancelled()));

        coordinator.set_limit(1000);
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 1000);
        assert!(!coordinator.acquire(&id("dl-1"), 1001, &immediately_cancelled()));
    }

    #[test]
    fn a_cancelled_first_acquire_does_not_register() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));

        assert!(!coordinator.acquire(&id("dl-1"), 100, &immediately_cancelled()));
        assert_eq!(coordinator.share(&id("dl-1")), 0);
    }

    #[test]
    fn a_cancelled_call_does_not_consume_tokens() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 1000);

        assert!(!coordinator.acquire(&id("dl-1"), 100, &immediately_cancelled()));

        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 1000);
        assert_eq!(global_tokens(&coordinator), 1000);
    }

    #[test]
    fn a_per_download_cap_is_layered_over_the_share() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));
        coordinator.set_download_limit(&id("dl-1"), Some(300));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 300);
        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 500);
        assert!(!coordinator.acquire(&id("dl-1"), 301, &immediately_cancelled()));
        assert!(coordinator.acquire(&id("dl-1"), 300, &never_cancelled()));
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 0);
    }

    #[test]
    fn changing_the_limit_rebalances_active_downloads() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 500);

        coordinator.set_limit(2000);
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(global_tokens(&coordinator), 2000);
        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 1000);
        assert!(coordinator.acquire(&id("dl-1"), 1000, &never_cancelled()));
        assert_eq!(global_tokens(&coordinator), 1000);
    }

    #[test]
    fn clearing_a_per_download_cap_returns_to_the_share() {
        let clock = Arc::new(ManualClock::new());
        let coordinator = coordinator(1000, Arc::clone(&clock));
        coordinator.begin(&id("dl-1"));
        coordinator.begin(&id("dl-2"));
        coordinator.set_download_limit(&id("dl-1"), Some(300));
        clock.advance(Duration::from_secs(1));
        coordinator.set_download_limit(&id("dl-1"), None);
        clock.advance(Duration::from_secs(1));
        tick(&coordinator, &id("dl-1"));

        assert_eq!(download_tokens(&coordinator, &id("dl-1")), 500);
        assert_eq!(download_tokens(&coordinator, &id("dl-2")), 500);
    }
}
