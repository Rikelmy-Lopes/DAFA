//! Typed domain failures.

use thiserror::Error;

use crate::domain::download::{DownloadId, DownloadState};

/// A domain invariant was violated.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    /// A state machine transition is not allowed.
    #[error("cannot move download {id} from {from:?} to {to:?}")]
    InvalidTransition {
        /// Download that rejected the transition.
        id: DownloadId,
        /// State before the transition.
        from: DownloadState,
        /// State requested by the caller.
        to: DownloadState,
    },
    /// Download progress moved backwards or exceeded the total size.
    #[error("invalid progress {downloaded} of {total:?}")]
    InvalidProgress {
        /// Bytes reported as downloaded.
        downloaded: u64,
        /// Total size when known.
        total: Option<u64>,
    },
    /// A download identifier was empty or contained only whitespace.
    #[error("download id is empty")]
    EmptyDownloadId,
    /// A download URL was empty.
    #[error("download url is empty")]
    EmptyUrl,
    /// A queue limit outside the supported range was requested.
    #[error("concurrency limit must be at least one")]
    ZeroConcurrency,
    /// A queue limit above the supported maximum was requested.
    #[error("concurrency limit must not exceed {maximum}")]
    ConcurrencyTooLarge {
        /// Largest accepted concurrency.
        maximum: usize,
    },
    /// A queue operation referenced a download that is not a member.
    #[error("download is not part of the queue")]
    NotQueued,
}
