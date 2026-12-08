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

impl DownloadState {
    /// Returns true when no further transfer work is possible.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled)
    }

    /// Returns true when the state can be retried.
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Failed | Self::Paused)
    }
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

impl Download {
    /// Creates a queued download after validating its inputs.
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
            state: DownloadState::Queued,
            downloaded: 0,
            total: None,
            last_error: None,
            elapsed: Duration::ZERO,
            active_since: None,
        })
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

    /// Moves a queued download into the running state.
    pub fn start(&mut self) -> Result<(), DomainError> {
        if self.state != DownloadState::Queued {
            return Err(DomainError::InvalidTransition {
                id: self.id.clone(),
                from: self.state,
                to: DownloadState::Running,
            });
        }
        self.transition(DownloadState::Running)
    }

    /// Moves a running download into the paused state.
    pub fn pause(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Paused)
    }

    /// Moves a paused download back into the running state.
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
    pub fn requeue(&mut self) -> Result<(), DomainError> {
        self.transition(DownloadState::Queued)?;
        self.last_error = None;
        self.elapsed = Duration::ZERO;
        self.active_since = None;
        Ok(())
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

    /// Returns true when the download can be removed from the queue.
    pub fn can_remove(&self) -> bool {
        self.state != DownloadState::Running
    }

    fn transition(&mut self, next: DownloadState) -> Result<(), DomainError> {
        let allowed = matches!(
            (self.state, next),
            (DownloadState::Queued, DownloadState::Running)
                | (DownloadState::Running, DownloadState::Paused)
                | (DownloadState::Paused, DownloadState::Running)
                | (DownloadState::Running, DownloadState::Completed)
                | (DownloadState::Running, DownloadState::Failed)
                | (DownloadState::Paused, DownloadState::Failed)
                | (DownloadState::Queued, DownloadState::Cancelled)
                | (DownloadState::Running, DownloadState::Cancelled)
                | (DownloadState::Paused, DownloadState::Cancelled)
                | (DownloadState::Failed, DownloadState::Cancelled)
                | (DownloadState::Failed, DownloadState::Queued)
                | (DownloadState::Paused, DownloadState::Queued)
        );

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

    #[test]
    fn queued_download_starts_and_completes() {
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
    fn requeue_resets_the_elapsed_time() {
        let mut download = download();
        download.start().expect("start");
        download.begin_timing(SystemTime::UNIX_EPOCH);
        download.fail("network").expect("fail");

        download.requeue().expect("requeue");

        assert_eq!(download.elapsed(SystemTime::UNIX_EPOCH), Duration::ZERO);
    }
}
