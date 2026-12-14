//! Bandwidth coordination for downloads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::application::ports::BandwidthLimiter;
use crate::domain::download::DownloadId;

/// Ends bandwidth sharing when the transfer finishes, fails or is cancelled.
pub(super) struct BandwidthGuard {
    limiter: Arc<dyn BandwidthLimiter>,
    download: DownloadId,
}

impl BandwidthGuard {
    pub(super) fn new(limiter: Arc<dyn BandwidthLimiter>, download: DownloadId) -> Self {
        Self { limiter, download }
    }
}

impl Drop for BandwidthGuard {
    fn drop(&mut self) {
        self.limiter.end(&self.download);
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
