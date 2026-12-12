//! Download identity, state machine and progress rules.

use std::fmt;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::domain::errors::DomainError;

/// Stable identifier for a download.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DownloadId(String);

impl DownloadId {
    /// Creates an identifier and rejects empty values.
    pub fn new(value: impl Into<String>) -> Result<Self, DomainError> {
        let value = value.into();
        if value.trim().is_empty() {
            return Err(DomainError::EmptyDownloadId);
        }
        Ok(Self(value))
    }

    /// Creates an identifier from a trusted generator that guarantees a non-empty value.
    pub fn from_generated(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Returns the identifier as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DownloadId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Lifecycle of one download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadState {
    /// Registered by the user and not yet started.
    ///
    /// The scheduler ignores it until an explicit start. If no transfer slot is
    /// free, that start request queues it, so it waits as `Queued` instead of
    /// staying `Added`. It stays distinct from a paused transfer.
    Added,
    /// Waiting in the queue.
    Queued,
    /// Transfer in progress.
    Running,
    /// Transfer stopped by the user and resumable.
    Paused,
    /// Transfer finished successfully.
    Completed,
    /// Transfer ended with an error and may be retried.
    Failed,
    /// Transfer stopped permanently by the user.
    Cancelled,
}

/// One download owned by the queue.
#[derive(Debug, Clone)]
pub struct Download {
    id: DownloadId,
    url: String,
    destination: PathBuf,
    state: DownloadState,
    downloaded: u64,
    total: Option<u64>,
    last_error: Option<String>,
    elapsed: Duration,
    active_since: Option<SystemTime>,
}

/// Persisted description of one download, used to restore the queue after a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadSnapshot {
    /// Stable identifier.
    pub id: DownloadId,
    /// Source URL.
    pub url: String,
    /// Final destination path.
    pub destination: PathBuf,
    /// Lifecycle state at the moment of the snapshot.
    pub state: DownloadState,
    /// Bytes transferred so far.
    pub downloaded: u64,
    /// Total bytes when known.
    pub total: Option<u64>,
    /// Last failure message, when any.
    pub last_error: Option<String>,
    /// Accumulated transfer time.
    pub elapsed: Duration,
}

impl Download {
    /// Creates an added download after validating its inputs.
    pub fn new(
        id: DownloadId,
        url: impl Into<String>,
        destination: PathBuf,
    ) -> Result<Self, DomainError> {
        let url = url.into();
        if url.trim().is_empty() {
            return Err(DomainError::EmptyUrl);
        }
        Ok(Self {
            id,
            url,
            destination,
            state: DownloadState::Added,
            downloaded: 0,
            total: None,
            last_error: None,
            elapsed: Duration::ZERO,
            active_since: None,
        })
    }

    /// Rebuilds a download from persisted data.
    ///
    /// A snapshot taken while running or queued is restored as paused: no
    /// transfer or queue membership survives a restart, so only an explicit
    /// start or resume may move it back to running.
    pub fn restore(snapshot: DownloadSnapshot) -> Result<Self, DomainError> {
        if snapshot.url.trim().is_empty() {
            return Err(DomainError::EmptyUrl);
        }
        if let Some(total) = snapshot.total {
            if snapshot.downloaded > total {
                return Err(DomainError::InvalidProgress {
                    downloaded: snapshot.downloaded,
                    total: Some(total),
                });
            }
        }
        let state = if matches!(
            snapshot.state,
            DownloadState::Running | DownloadState::Queued
        ) {
            DownloadState::Paused
        } else {
            snapshot.state
        };
        Ok(Self {
            id: snapshot.id,
            url: snapshot.url,
            destination: snapshot.destination,
            state,
            downloaded: snapshot.downloaded,
            total: snapshot.total,
            last_error: snapshot.last_error,
            elapsed: snapshot.elapsed,
            active_since: None,
        })
    }

    /// Captures the state that must survive a restart.
    ///
    /// Queue membership is runtime-only, so a queued download is saved as
    /// paused and never restored into the queue.
    pub fn snapshot(&self, now: SystemTime) -> DownloadSnapshot {
        let state = if self.state == DownloadState::Queued {
            DownloadState::Paused
        } else {
            self.state
        };
        DownloadSnapshot {
            id: self.id.clone(),
            url: self.url.clone(),
            destination: self.destination.clone(),
            state,
            downloaded: self.downloaded,
            total: self.total,
            last_error: self.last_error.clone(),
            elapsed: self.elapsed(now),
        }
    }

    /// Returns the stable identifier.
    pub fn id(&self) -> &DownloadId {
        &self.id
    }

    /// Returns the source URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns the final destination path.
    pub fn destination(&self) -> &std::path::Path {
        &self.destination
    }

    /// Records the path actually published after the extension was corrected.
    pub fn set_destination(&mut self, destination: PathBuf) {
        self.destination = destination;
    }

    /// Returns the current lifecycle state.
    pub fn state(&self) -> DownloadState {
        self.state
    }

    /// Returns the number of bytes already transferred.
    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }

    /// Returns the total size when the server reports it.
    pub fn total(&self) -> Option<u64> {
        self.total
    }

    /// Starts measuring transfer time at `now`.
    pub fn begin_timing(&mut self, now: SystemTime) {
        self.active_since = Some(now);
    }

    /// Stops measuring transfer time and adds it to the accumulated total.
    pub fn stop_timing(&mut self, now: SystemTime) {
        let Some(since) = self.active_since.take() else {
            return;
        };
        self.elapsed += now.duration_since(since).unwrap_or(Duration::ZERO);
    }

    /// Returns the transfer time accumulated so far, including the active run.
    pub fn elapsed(&self, now: SystemTime) -> Duration {
        match self.active_since {
            Some(since) => self.elapsed + now.duration_since(since).unwrap_or(Duration::ZERO),
            None => self.elapsed,
        }
    }

    /// Returns the last failure message.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Moves a queued or added download into the running state.
    pub fn start(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Running)
    }

    /// Moves a running or queued download into the paused state.
    pub fn pause(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Paused)
    }

    /// Moves a paused download back into the running state.
    ///
    /// `start` also accepts `Added` and `Queued`; `resume` does not, so the
    /// source state is checked here before the shared transition table.
    pub fn resume(&mut self) -> Result<(), DomainError> {
        if self.state != DownloadState::Paused {
            return Err(DomainError::InvalidTransition {
                id: self.id.clone(),
                from: self.state,
                to: DownloadState::Running,
            });
        }
        self.transition(DownloadState::Running)
    }

    /// Marks a running download as completed.
    pub fn complete(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Completed)?;
        self.last_error = None;
        if let Some(total) = self.total {
            self.downloaded = total;
        }
        Ok(())
    }

    /// Marks an active download as failed with a user-facing message.
    pub fn fail(&mut self, message: impl Into<String>) -> Result<(), DomainError> {
        self.transition(DownloadState::Failed)?;
        self.last_error = Some(message.into());
        Ok(())
    }

    /// Cancels an active download.
    pub fn cancel(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Cancelled)
    }

    /// Returns a failed or paused download to the queue.
    ///
    /// `queue` is the general move and also accepts `Added`; `requeue` means
    /// retry, so it only accepts `Failed` and `Paused`.
    pub fn requeue(&mut self) -> Result<(), DomainError> {
        if !matches!(self.state, DownloadState::Failed | DownloadState::Paused) {
            return Err(DomainError::InvalidTransition {
                id: self.id.clone(),
                from: self.state,
                to: DownloadState::Queued,
            });
        }
        self.transition(DownloadState::Queued)?;
        self.last_error = None;
        self.elapsed = Duration::ZERO;
        self.active_since = None;
        Ok(())
    }

    /// Moves an added or paused download into the waiting queue, keeping progress.
    pub fn queue(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Queued)
    }

    /// Records progress, keeping it monotonic and bounded by the total size.
    pub fn record_progress(
        &mut self,
        downloaded: u64,
        total: Option<u64>,
    ) -> Result<(), DomainError> {
        if let Some(total) = total {
            if downloaded > total {
                return Err(DomainError::InvalidProgress {
                    downloaded,
                    total: Some(total),
                });
            }
        }
        if downloaded < self.downloaded {
            return Err(DomainError::InvalidProgress { downloaded, total });
        }
        self.downloaded = downloaded;
        if total.is_some() {
            self.total = total;
        }
        Ok(())
    }

    /// Replaces the recorded progress with a value read from the partial file.
    ///
    /// Unlike [`Download::record_progress`], the new value may be smaller: the
    /// bytes on disk are authoritative, so a deleted partial file resets the
    /// progress before the transfer restarts from zero.
    pub fn reset_progress(&mut self, downloaded: u64) -> Result<(), DomainError> {
        if let Some(total) = self.total {
            if downloaded > total {
                return Err(DomainError::InvalidProgress {
                    downloaded,
                    total: Some(total),
                });
            }
        }
        self.downloaded = downloaded;
        Ok(())
    }

    /// Returns true when the download can be removed from the queue.
    pub fn can_remove(&self) -> bool {
        self.state != DownloadState::Running
    }

    fn transition(&mut self, next: DownloadState) -> Result<(), DomainError> {
        let allowed = match self.state {
            DownloadState::Added => matches!(
                next,
                DownloadState::Running
                    | DownloadState::Paused
                    | DownloadState::Cancelled
                    | DownloadState::Queued
            ),
            DownloadState::Queued => matches!(
                next,
                DownloadState::Running | DownloadState::Paused | DownloadState::Cancelled
            ),
            DownloadState::Running => matches!(
                next,
                DownloadState::Paused
                    | DownloadState::Completed
                    | DownloadState::Failed
                    | DownloadState::Cancelled
            ),
            DownloadState::Paused => matches!(
                next,
                DownloadState::Running
                    | DownloadState::Failed
                    | DownloadState::Cancelled
                    | DownloadState::Queued
            ),
            DownloadState::Failed => {
                matches!(next, DownloadState::Queued | DownloadState::Cancelled)
            }
            DownloadState::Completed | DownloadState::Cancelled => false,
        };

        if !allowed {
            return Err(DomainError::InvalidTransition {
                id: self.id.clone(),
                from: self.state,
                to: next,
            });
        }

        self.state = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn download() -> Download {
        let id = DownloadId::new("dl-1").expect("valid id");
        Download::new(
            id,
            "https://example.test/file.bin",
            PathBuf::from("file.bin"),
        )
        .expect("valid download")
    }

    fn download_in(state: DownloadState) -> Download {
        let mut download = download();
        match state {
            DownloadState::Added => {}
            DownloadState::Paused => {
                download.start().expect("start");
                download.pause().expect("pause");
            }
            DownloadState::Queued => {
                download.start().expect("start");
                download.pause().expect("pause");
                download.queue().expect("queue");
            }
            DownloadState::Running => {
                download.start().expect("start");
            }
            DownloadState::Completed => {
                download.start().expect("start");
                download.complete().expect("complete");
            }
            DownloadState::Failed => {
                download.start().expect("start");
                download.fail("test failure").expect("fail");
            }
            DownloadState::Cancelled => {
                download.start().expect("start");
                download.cancel().expect("cancel");
            }
        }
        download
    }

    #[test]
    fn transition_table_allows_exactly_the_documented_pairs() {
        use crate::domain::errors::DomainError;

        let allowed = [
            (DownloadState::Added, DownloadState::Running),
            (DownloadState::Added, DownloadState::Paused),
            (DownloadState::Added, DownloadState::Queued),
            (DownloadState::Added, DownloadState::Cancelled),
            (DownloadState::Queued, DownloadState::Running),
            (DownloadState::Queued, DownloadState::Paused),
            (DownloadState::Queued, DownloadState::Cancelled),
            (DownloadState::Running, DownloadState::Paused),
            (DownloadState::Running, DownloadState::Completed),
            (DownloadState::Running, DownloadState::Failed),
            (DownloadState::Running, DownloadState::Cancelled),
            (DownloadState::Paused, DownloadState::Running),
            (DownloadState::Paused, DownloadState::Failed),
            (DownloadState::Paused, DownloadState::Cancelled),
            (DownloadState::Paused, DownloadState::Queued),
            (DownloadState::Failed, DownloadState::Queued),
            (DownloadState::Failed, DownloadState::Cancelled),
        ];
        let states = [
            DownloadState::Added,
            DownloadState::Queued,
            DownloadState::Running,
            DownloadState::Paused,
            DownloadState::Completed,
            DownloadState::Failed,
            DownloadState::Cancelled,
        ];

        for from in states {
            for to in states {
                let mut download = download_in(from);
                let result = download.transition(to);
                match result {
                    Ok(()) => assert!(
                        allowed.contains(&(from, to)),
                        "{from:?} -> {to:?} should be rejected"
                    ),
                    Err(DomainError::InvalidTransition {
                        from: actual_from,
                        to: actual_to,
                        ..
                    }) => {
                        assert!(
                            !allowed.contains(&(from, to)),
                            "{from:?} -> {to:?} should be allowed"
                        );
                        assert_eq!(actual_from, from);
                        assert_eq!(actual_to, to);
                    }
                    Err(error) => panic!("unexpected error for {from:?} -> {to:?}: {error}"),
                }
            }
        }
    }

    #[test]
    fn added_download_starts_and_completes() {
        let mut download = download();

        download.start().expect("start");
        download.complete().expect("complete");

        assert_eq!(download.state(), DownloadState::Completed);
    }

    #[test]
    fn running_download_can_pause_and_resume() {
        let mut download = download();
        download.start().expect("start");

        download.pause().expect("pause");
        download.resume().expect("resume");

        assert_eq!(download.state(), DownloadState::Running);
    }

    #[test]
    fn completed_download_rejects_restart() {
        let mut download = download();
        download.start().expect("start");
        download.complete().expect("complete");

        assert!(download.start().is_err());
    }

    #[test]
    fn progress_is_monotonic_and_bounded() {
        let mut download = download();
        download.start().expect("start");
        download.record_progress(10, Some(20)).expect("first");

        assert!(download.record_progress(9, Some(20)).is_err());
        assert!(download.record_progress(21, Some(20)).is_err());
        assert_eq!(download.downloaded(), 10);
        assert_eq!(download.total(), Some(20));
    }

    #[test]
    fn reset_progress_can_lower_the_recorded_value() {
        let mut download = download();
        download.start().expect("start");
        download.record_progress(8, Some(20)).expect("progress");

        download.reset_progress(3).expect("reset");

        assert_eq!(download.downloaded(), 3);
        assert_eq!(download.total(), Some(20));
    }

    #[test]
    fn reset_progress_rejects_more_than_the_total() {
        let mut download = download();
        download.start().expect("start");
        download.record_progress(8, Some(20)).expect("progress");

        assert!(download.reset_progress(21).is_err());
        assert_eq!(download.downloaded(), 8);
    }

    #[test]
    fn added_download_can_queue_without_starting() {
        let mut download = download();

        download.queue().expect("queue");

        assert_eq!(download.state(), DownloadState::Queued);
        assert_eq!(download.downloaded(), 0);
    }

    #[test]
    fn added_download_cannot_be_requeued() {
        let mut download = download();

        assert!(download.requeue().is_err());
        assert_eq!(download.state(), DownloadState::Added);
    }

    #[test]
    fn failed_download_can_be_requeued() {
        let mut download = download();
        download.start().expect("start");
        download.fail("network").expect("fail");

        download.requeue().expect("requeue");

        assert_eq!(download.state(), DownloadState::Queued);
        assert!(download.last_error().is_none());
    }

    #[test]
    fn destination_can_be_corrected_after_publish() {
        let mut download = download();
        download.set_destination(PathBuf::from("file.jpg"));

        assert_eq!(download.destination(), Path::new("file.jpg"));
    }

    #[test]
    fn elapsed_time_grows_while_timing_is_active() {
        let mut download = download();
        let start = SystemTime::UNIX_EPOCH;
        download.begin_timing(start);

        assert_eq!(
            download.elapsed(start + Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn paused_download_keeps_its_elapsed_time() {
        let mut download = download();
        let start = SystemTime::UNIX_EPOCH;
        download.begin_timing(start);
        download.stop_timing(start + Duration::from_secs(5));

        assert_eq!(
            download.elapsed(start + Duration::from_secs(60)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn resumed_download_continues_accumulating_time() {
        let mut download = download();
        let start = SystemTime::UNIX_EPOCH;
        download.begin_timing(start);
        download.stop_timing(start + Duration::from_secs(5));
        download.begin_timing(start + Duration::from_secs(10));

        assert_eq!(
            download.elapsed(start + Duration::from_secs(12)),
            Duration::from_secs(7)
        );
    }

    #[test]
    fn restored_running_download_starts_paused() {
        let snapshot = DownloadSnapshot {
            id: DownloadId::new("dl-1").expect("valid id"),
            url: "https://example.test/file.bin".to_owned(),
            destination: PathBuf::from("file.bin"),
            state: DownloadState::Running,
            downloaded: 4,
            total: Some(10),
            last_error: None,
            elapsed: Duration::from_secs(3),
        };

        let download = Download::restore(snapshot).expect("restore");

        assert_eq!(download.state(), DownloadState::Paused);
        assert_eq!(download.downloaded(), 4);
        assert_eq!(download.total(), Some(10));
    }

    #[test]
    fn restored_queued_download_starts_paused() {
        let snapshot = DownloadSnapshot {
            id: DownloadId::new("dl-1").expect("valid id"),
            url: "https://example.test/file.bin".to_owned(),
            destination: PathBuf::from("file.bin"),
            state: DownloadState::Queued,
            downloaded: 0,
            total: None,
            last_error: None,
            elapsed: Duration::ZERO,
        };

        let download = Download::restore(snapshot).expect("restore");

        assert_eq!(download.state(), DownloadState::Paused);
    }

    #[test]
    fn added_download_snapshot_is_saved_as_added() {
        let download = download();

        let snapshot = download.snapshot(SystemTime::UNIX_EPOCH);

        assert_eq!(snapshot.state, DownloadState::Added);
    }

    #[test]
    fn restored_added_download_stays_added() {
        let snapshot = DownloadSnapshot {
            id: DownloadId::new("dl-1").expect("valid id"),
            url: "https://example.test/file.bin".to_owned(),
            destination: PathBuf::from("file.bin"),
            state: DownloadState::Added,
            downloaded: 0,
            total: None,
            last_error: None,
            elapsed: Duration::ZERO,
        };

        let download = Download::restore(snapshot).expect("restore");

        assert_eq!(download.state(), DownloadState::Added);
    }

    #[test]
    fn added_download_can_be_cancelled() {
        let mut download = download();

        download.cancel().expect("cancel");

        assert_eq!(download.state(), DownloadState::Cancelled);
    }

    #[test]
    fn added_download_cannot_be_resumed() {
        let mut download = download();

        assert!(download.resume().is_err());
    }

    #[test]
    fn paused_download_can_join_the_queue_without_losing_progress() {
        let mut download = download();
        download.start().expect("start");
        download.record_progress(4, Some(10)).expect("progress");
        download.pause().expect("pause");

        download.queue().expect("queue");

        assert_eq!(download.state(), DownloadState::Queued);
        assert_eq!(download.downloaded(), 4);
    }

    #[test]
    fn restored_progress_cannot_exceed_the_total() {
        let snapshot = DownloadSnapshot {
            id: DownloadId::new("dl-1").expect("valid id"),
            url: "https://example.test/file.bin".to_owned(),
            destination: PathBuf::from("file.bin"),
            state: DownloadState::Paused,
            downloaded: 11,
            total: Some(10),
            last_error: None,
            elapsed: Duration::ZERO,
        };

        assert!(Download::restore(snapshot).is_err());
    }

    #[test]
    fn snapshot_round_trips_through_restore() {
        let mut download = download();
        download.start().expect("start");
        download.begin_timing(SystemTime::UNIX_EPOCH);
        download
            .record_progress(4, Some(10))
            .expect("record progress");

        let restored =
            Download::restore(download.snapshot(SystemTime::UNIX_EPOCH)).expect("restore");

        assert_eq!(restored.state(), DownloadState::Paused);
        assert_eq!(restored.downloaded(), 4);
        assert_eq!(restored.total(), Some(10));
        assert_eq!(restored.destination(), download.destination());
    }

    #[test]
    fn requeue_resets_the_elapsed_time() {
        let mut download = download();
        download.start().expect("start");
        download.begin_timing(SystemTime::UNIX_EPOCH);
        download.fail("network").expect("fail");

        download.requeue().expect("requeue");

        assert_eq!(download.elapsed(SystemTime::UNIX_EPOCH), Duration::ZERO);
    }
}
