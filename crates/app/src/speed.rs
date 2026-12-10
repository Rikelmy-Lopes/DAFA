//! One-second transfer-rate samples for download rows.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use dafa_core::{Download, DownloadId, DownloadState};

/// Interval between rate samples.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

/// Tracks the transfer rate of running downloads over one-second windows.
#[derive(Debug, Default)]
pub(crate) struct SpeedTracker {
    samples: HashMap<DownloadId, (u64, SystemTime)>,
    rates: HashMap<DownloadId, f64>,
}

impl SpeedTracker {
    /// Creates a tracker seeded with the current running downloads.
    pub(crate) fn new(downloads: &[Download], now: SystemTime) -> Self {
        let mut tracker = Self::default();
        tracker.update(downloads, now);
        tracker
    }

    /// Recomputes rates from the latest progress snapshot.
    ///
    /// A sample is kept until one second has passed, so the rate covers a full
    /// second even when progress events arrive more often.
    pub(crate) fn update(&mut self, downloads: &[Download], now: SystemTime) {
        let mut alive = HashSet::new();
        for download in downloads {
            if download.state() != DownloadState::Running {
                self.samples.remove(download.id());
                self.rates.remove(download.id());
                continue;
            }
            alive.insert(download.id().clone());
            let downloaded = download.downloaded();
            let Some((last_downloaded, last_at)) = self.samples.get(download.id()).copied() else {
                self.samples
                    .insert(download.id().clone(), (downloaded, now));
                self.rates.insert(download.id().clone(), 0.0);
                continue;
            };
            let elapsed = now.duration_since(last_at).unwrap_or(Duration::ZERO);
            if elapsed < SAMPLE_INTERVAL {
                continue;
            }
            let bytes = downloaded.saturating_sub(last_downloaded);
            self.rates
                .insert(download.id().clone(), bytes as f64 / elapsed.as_secs_f64());
            self.samples
                .insert(download.id().clone(), (downloaded, now));
        }
        self.samples.retain(|id, _| alive.contains(id));
        self.rates.retain(|id, _| alive.contains(id));
    }

    /// Returns the last measured rate, zero when the download has no sample.
    pub(crate) fn rate(&self, id: &DownloadId) -> f64 {
        self.rates.get(id).copied().unwrap_or(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dafa_core::format_speed;
    use std::path::PathBuf;

    fn download(id: &str) -> Download {
        Download::new(
            DownloadId::new(id).expect("valid id"),
            "https://example.test/file.bin",
            PathBuf::from("file.bin"),
        )
        .expect("valid download")
    }

    fn running(id: &str, downloaded: u64, at: SystemTime) -> Download {
        let mut download = download(id);
        download.start().expect("start");
        download.begin_timing(at);
        download
            .record_progress(downloaded, Some(10 * 1024 * 1024))
            .expect("record progress");
        download
    }

    fn paused(id: &str, downloaded: u64, at: SystemTime) -> Download {
        let mut download = running(id, downloaded, at);
        download.pause().expect("pause");
        download
    }

    fn id() -> DownloadId {
        DownloadId::new("dl-1").expect("valid id")
    }

    #[test]
    fn measures_the_rate_over_a_full_second() {
        let start = SystemTime::UNIX_EPOCH;
        let one_second = start + Duration::from_secs(1);
        let mut tracker = SpeedTracker::default();

        tracker.update(&[running("dl-1", 0, start)], start);
        assert_eq!(format_speed(tracker.rate(&id())), "0 B/s");

        tracker.update(&[running("dl-1", 1024 * 1024, one_second)], one_second);

        assert_eq!(format_speed(tracker.rate(&id())), "1.0 MB/s");
    }

    #[test]
    fn waits_for_a_full_second_before_advancing_the_sample() {
        let start = SystemTime::UNIX_EPOCH;
        let half_second = start + Duration::from_millis(500);
        let one_two_seconds = start + Duration::from_millis(1_200);
        let mut tracker = SpeedTracker::default();

        tracker.update(&[running("dl-1", 0, start)], start);
        tracker.update(&[running("dl-1", 1024 * 1024, half_second)], half_second);
        assert_eq!(format_speed(tracker.rate(&id())), "0 B/s");

        tracker.update(
            &[running("dl-1", 2 * 1024 * 1024, one_two_seconds)],
            one_two_seconds,
        );

        assert_eq!(format_speed(tracker.rate(&id())), "1.7 MB/s");
    }

    #[test]
    fn reports_zero_when_not_running() {
        let start = SystemTime::UNIX_EPOCH;
        let one_second = start + Duration::from_secs(1);
        let mut tracker = SpeedTracker::default();

        tracker.update(&[running("dl-1", 0, start)], start);
        tracker.update(&[running("dl-1", 2 * 1024 * 1024, one_second)], one_second);
        assert_eq!(format_speed(tracker.rate(&id())), "2.0 MB/s");

        tracker.update(&[paused("dl-1", 2 * 1024 * 1024, one_second)], one_second);

        assert_eq!(format_speed(tracker.rate(&id())), "0 B/s");
    }

    #[test]
    fn resets_the_sample_when_a_download_resumes() {
        let start = SystemTime::UNIX_EPOCH;
        let one_second = start + Duration::from_secs(1);
        let three_seconds = start + Duration::from_secs(3);
        let four_seconds = three_seconds + Duration::from_secs(1);
        let mut tracker = SpeedTracker::default();

        tracker.update(&[running("dl-1", 0, start)], start);
        tracker.update(&[running("dl-1", 2 * 1024 * 1024, one_second)], one_second);
        tracker.update(&[paused("dl-1", 2 * 1024 * 1024, one_second)], one_second);
        tracker.update(
            &[running("dl-1", 2 * 1024 * 1024, three_seconds)],
            three_seconds,
        );
        assert_eq!(format_speed(tracker.rate(&id())), "0 B/s");

        tracker.update(
            &[running("dl-1", 3 * 1024 * 1024, four_seconds)],
            four_seconds,
        );

        assert_eq!(format_speed(tracker.rate(&id())), "1.0 MB/s");
    }
}
