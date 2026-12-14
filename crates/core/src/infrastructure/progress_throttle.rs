//! Coalesces transfer progress before it reaches the application.

use std::time::{Duration, Instant};

/// Limits how often transfer progress is reported.
///
/// A transport sees progress once per chunk, but the UI cannot show more than
/// one update per interval. Reporting every chunk would make the egui loop
/// repaint far more often than the numbers visibly change.
pub(crate) struct ProgressThrottle {
    interval: Duration,
    last: Option<Instant>,
}

impl ProgressThrottle {
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
        }
    }

    /// Returns true when a report is due, and records `now` as the last report.
    pub(crate) fn ready(&mut self, now: Instant) -> bool {
        let elapsed = self
            .last
            .map(|last| now.duration_since(last))
            .unwrap_or(self.interval);
        if elapsed < self.interval {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Publishes `offset` only when the throttle allows it.
///
/// Callers pass every written slice so a throttled transfer still publishes
/// progress during a long read buffer instead of only when the buffer ends.
pub(crate) fn report_slice_progress(
    throttle: &mut ProgressThrottle,
    now: Instant,
    offset: u64,
    total: Option<u64>,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) {
    if throttle.ready(now) {
        on_progress(offset, total);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_throttle_limits_reports_to_the_interval() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(Duration::from_millis(100));

        assert!(throttle.ready(start));
        assert!(!throttle.ready(start + Duration::from_millis(50)));
        assert!(throttle.ready(start + Duration::from_millis(100)));
    }

    #[test]
    fn slice_progress_is_reported_within_a_long_throttled_read() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(Duration::from_secs(1));
        let mut reports = Vec::new();
        let mut report = |offset: u64, total: Option<u64>| reports.push((offset, total));

        // One 256 KiB buffer, written as sixteen 16 KiB slices over eight
        // seconds. Waiting for the buffer boundary would report nothing at all.
        for slice in 1..=16_u64 {
            let offset = slice * 16 * 1024;
            let now = start + Duration::from_millis(slice * 500);
            report_slice_progress(&mut throttle, now, offset, Some(256 * 1024), &mut report);
        }

        assert_eq!(reports.len(), 8);
        assert_eq!(reports.first(), Some(&(16 * 1024, Some(256 * 1024))));
        assert_eq!(reports.last(), Some(&(15 * 16 * 1024, Some(256 * 1024))));
    }
}
