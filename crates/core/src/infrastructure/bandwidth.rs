//! Bandwidth coordination for downloads.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::application::ports::BandwidthLimiter;
use crate::domain::download::DownloadId;

/// Holds a download's registration in the bandwidth limiter.
///
/// A parallel transfer has several workers on one download, so clones share a
/// single reference count. The download stays registered until the last clone
/// drops, which stops an early-finishing segment from releasing the others.
pub(super) struct BandwidthGuard {
    inner: Arc<Lease>,
}

struct Lease {
    limiter: Arc<dyn BandwidthLimiter>,
    download: DownloadId,
    holders: AtomicUsize,
}

impl BandwidthGuard {
    pub(super) fn new(limiter: Arc<dyn BandwidthLimiter>, download: DownloadId) -> Self {
        limiter.begin(&download);
        Self {
            inner: Arc::new(Lease {
                limiter,
                download,
                holders: AtomicUsize::new(1),
            }),
        }
    }
}

impl Clone for BandwidthGuard {
    fn clone(&self) -> Self {
        self.inner.holders.fetch_add(1, Ordering::AcqRel);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for BandwidthGuard {
    fn drop(&mut self) {
        if self.inner.holders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.limiter.end(&self.inner.download);
        }
    }
}

/// Waits for `bytes` of bandwidth without parking a runtime worker.
///
/// The limiter blocks its caller, so it runs on the blocking pool while a limit
/// is set. With no limit it acquires without locking and needs no offload.
pub(super) async fn acquire_bandwidth(
    limiter: Arc<dyn BandwidthLimiter>,
    download: DownloadId,
    bytes: u64,
    cancelled: Arc<AtomicBool>,
) -> Result<bool, crate::application::ports::TransportError> {
    if limiter.share(&download) == 0 {
        return Ok(!cancelled.load(Ordering::SeqCst));
    }
    tokio::task::spawn_blocking(move || {
        limiter.acquire(&download, bytes, &|| cancelled.load(Ordering::SeqCst))
    })
    .await
    .map_err(|error| {
        crate::application::ports::TransportError::Network(format!(
            "bandwidth limiter stopped: {error}"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::BandwidthLimiter;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    #[test]
    fn unlimited_bandwidth_skips_the_limiter() {
        let runtime = test_runtime();
        let calls = Arc::new(Mutex::new(0));
        let limiter = Arc::new(FixedShareLimiter {
            share: 0,
            grant: false,
            calls: Arc::clone(&calls),
        });

        let granted = runtime
            .block_on(acquire_bandwidth(
                limiter,
                DownloadId::from_generated("limiter-test"),
                1024,
                Arc::new(AtomicBool::new(false)),
            ))
            .expect("acquire");

        assert!(granted);
        assert_eq!(*calls.lock().expect("calls"), 0);
    }

    #[test]
    fn limited_bandwidth_waits_off_the_worker_and_reports_a_denial() {
        let runtime = test_runtime();
        let calls = Arc::new(Mutex::new(0));
        let limiter = Arc::new(FixedShareLimiter {
            share: 4096,
            grant: false,
            calls: Arc::clone(&calls),
        });

        let granted = runtime
            .block_on(acquire_bandwidth(
                limiter,
                DownloadId::from_generated("limiter-test"),
                1024,
                Arc::new(AtomicBool::new(false)),
            ))
            .expect("acquire");

        assert!(!granted);
        assert_eq!(*calls.lock().expect("calls"), 1);
    }

    #[test]
    fn limited_bandwidth_reports_a_grant() {
        let runtime = test_runtime();
        let calls = Arc::new(Mutex::new(0));
        let limiter = Arc::new(FixedShareLimiter {
            share: 4096,
            grant: true,
            calls: Arc::clone(&calls),
        });

        let granted = runtime
            .block_on(acquire_bandwidth(
                limiter,
                DownloadId::from_generated("limiter-test"),
                1024,
                Arc::new(AtomicBool::new(false)),
            ))
            .expect("acquire");

        assert!(granted);
        assert_eq!(*calls.lock().expect("calls"), 1);
    }

    #[test]
    fn a_guard_clone_keeps_the_download_registered() {
        let (limiter, counters) = CountingLimiter::with_counters();
        let download = DownloadId::from_generated("lease-test");
        let guard = BandwidthGuard::new(limiter, download.clone());
        let first = guard.clone();
        let second = guard.clone();

        assert_eq!(counters.begins.load(Ordering::SeqCst), 1);
        assert_eq!(counters.active.load(Ordering::SeqCst), 1);

        drop(first);
        assert_eq!(
            counters.active.load(Ordering::SeqCst),
            1,
            "one worker still holds the lease"
        );
        drop(second);
        assert_eq!(
            counters.active.load(Ordering::SeqCst),
            1,
            "the coordinator still holds the lease"
        );

        drop(guard);
        assert_eq!(counters.ends.load(Ordering::SeqCst), 1);
        assert_eq!(counters.active.load(Ordering::SeqCst), 0);
    }

    /// Counters shared by the counting limiter.
    #[derive(Default)]
    struct Counters {
        begins: AtomicUsize,
        ends: AtomicUsize,
        active: AtomicUsize,
    }

    /// Limiter that counts registrations and still allows every request.
    #[derive(Default)]
    struct CountingLimiter {
        counters: Arc<Counters>,
    }

    impl CountingLimiter {
        fn with_counters() -> (Arc<dyn BandwidthLimiter>, Arc<Counters>) {
            let counters = Arc::new(Counters::default());
            let limiter: Arc<dyn BandwidthLimiter> = Arc::new(Self {
                counters: Arc::clone(&counters),
            });
            (limiter, counters)
        }
    }

    impl BandwidthLimiter for CountingLimiter {
        fn begin(&self, _: &DownloadId) {
            self.counters.begins.fetch_add(1, Ordering::SeqCst);
            self.counters.active.fetch_add(1, Ordering::SeqCst);
        }
        fn end(&self, _: &DownloadId) {
            self.counters.ends.fetch_add(1, Ordering::SeqCst);
            self.counters.active.fetch_sub(1, Ordering::SeqCst);
        }
        fn share(&self, _: &DownloadId) -> u64 {
            0
        }
        fn acquire(&self, _: &DownloadId, _: u64, _: &dyn Fn() -> bool) -> bool {
            true
        }
        fn set_limit(&self, _: u64) {}
    }

    /// Limiter that reports a fixed share and records how often it was asked.
    struct FixedShareLimiter {
        share: u64,
        grant: bool,
        calls: Arc<Mutex<u32>>,
    }

    impl BandwidthLimiter for FixedShareLimiter {
        fn begin(&self, _: &DownloadId) {}
        fn end(&self, _: &DownloadId) {}
        fn share(&self, _: &DownloadId) -> u64 {
            self.share
        }
        fn acquire(&self, _: &DownloadId, _: u64, _: &dyn Fn() -> bool) -> bool {
            *self.calls.lock().expect("calls") += 1;
            self.grant
        }
        fn set_limit(&self, _: u64) {}
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }
}
