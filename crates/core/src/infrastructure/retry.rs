//! Retry logic and rate-limit coordination.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::RETRY_AFTER;
use tokio::time;

/// Maximum worker threads for the HTTP transport runtime.
pub(super) const MAX_WORKER_THREADS: usize = 4;
/// Upper bound on threads parked in the bandwidth limiter.
pub(super) const MAX_BLOCKING_THREADS: usize = 32;
/// Statuses that ask for a slower pace rather than a different strategy.
pub(super) const RETRYABLE_STATUSES: [u16; 2] = [408, 429];

const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Reads `Retry-After` as whole seconds.
///
/// The HTTP-date form is ignored on purpose: the local backoff already covers it
/// and parsing dates would add a dependency for a rare header shape.
pub(super) fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Delay before retry number `attempt` (1-based), doubling and then capped.
pub(super) fn retry_delay(attempt: usize) -> Duration {
    let doublings = attempt.saturating_sub(1).min(4) as u32;
    RETRY_DELAY
        .saturating_mul(1 << doublings)
        .min(MAX_RETRY_DELAY)
}

/// Returns true for request failures worth another attempt.
///
/// A reset, a refused connect or a timeout says nothing about the file, so the
/// segment keeps its bytes and tries again. A builder or decode error is not
/// transient and fails at once.
pub(super) fn is_retryable_request_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_request() || error.is_timeout() || error.is_body()
}

/// Pause that rate limiting imposes on every segment of one transfer.
///
/// One segment seeing `429` must hold back the others too: sixteen segments each
/// retrying on their own would keep the burst that caused the refusal.
pub(super) struct RetryGate {
    until: std::sync::Mutex<Option<Instant>>,
}

impl RetryGate {
    pub(super) fn shared() -> Arc<Self> {
        Arc::new(Self {
            until: std::sync::Mutex::new(None),
        })
    }

    /// Holds every segment back until the wait ends, or returns false when the
    /// transfer was cancelled while waiting.
    pub(super) async fn wait(&self, cancelled: &AtomicBool) -> bool {
        loop {
            let deadline = *self
                .until
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(deadline) = deadline else {
                return true;
            };
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            if cancelled.load(Ordering::SeqCst) {
                return false;
            }
            time::sleep((deadline - now).min(POLL_INTERVAL)).await;
        }
    }

    /// Makes every segment wait at least `wait` from now.
    pub(super) fn back_off(&self, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut until = self
            .until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if until.is_none_or(|current| current < deadline) {
            *until = Some(deadline);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_reads_only_whole_seconds() {
        assert_eq!(
            retry_after(&headers(&[("retry-after", "5")])),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            retry_after(&headers(&[("retry-after", "0")])),
            Some(Duration::ZERO)
        );
        // The HTTP-date form is deliberately ignored.
        assert_eq!(
            retry_after(&headers(&[(
                "retry-after",
                "Wed, 21 Oct 2015 07:28:00 GMT"
            )])),
            None
        );
        assert_eq!(retry_after(&headers(&[])), None);
    }

    #[test]
    fn retry_delay_doubles_and_then_stops_growing() {
        assert_eq!(retry_delay(1), RETRY_DELAY);
        assert_eq!(retry_delay(2), Duration::from_secs(4));
        assert_eq!(retry_delay(3), Duration::from_secs(8));
        assert_eq!(retry_delay(99), MAX_RETRY_DELAY);
    }

    #[test]
    fn a_cooldown_holds_a_segment_until_the_deadline() {
        let runtime = test_runtime();
        let gate = RetryGate::shared();
        gate.back_off(Duration::from_millis(20));
        let started = Instant::now();

        let allowed = runtime.block_on(gate.wait(&AtomicBool::new(false)));

        assert!(allowed);
        assert!(started.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn a_cancelled_segment_leaves_the_cooldown_at_once() {
        let runtime = test_runtime();
        let gate = RetryGate::shared();
        gate.back_off(Duration::from_secs(30));
        let started = Instant::now();

        let allowed = runtime.block_on(gate.wait(&AtomicBool::new(true)));

        assert!(!allowed);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    fn headers(entries: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in entries {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("name"),
                reqwest::header::HeaderValue::from_str(value).expect("value"),
            );
        }
        map
    }
}
