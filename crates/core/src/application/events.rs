//! Domain events published to the interface.

use crate::domain::download::DownloadId;

/// Something that happened to the download queue.
#[derive(Debug, Clone)]
pub enum DomainEvent {
    /// A download entered the queue.
    DownloadQueued {
        /// Download identifier.
        id: DownloadId,
    },
    /// Transfer work started.
    DownloadStarted {
        /// Download identifier.
        id: DownloadId,
    },
    /// Transfer progress advanced.
    DownloadProgress {
        /// Download identifier.
        id: DownloadId,
        /// Bytes transferred so far.
        downloaded: u64,
        /// Total bytes when known.
        total: Option<u64>,
    },
    /// Transfer stopped by the user.
    DownloadPaused {
        /// Download identifier.
        id: DownloadId,
    },
    /// Paused transfer resumed.
    DownloadResumed {
        /// Download identifier.
        id: DownloadId,
    },
    /// Transfer finished successfully.
    DownloadCompleted {
        /// Download identifier.
        id: DownloadId,
    },
    /// Transfer failed.
    DownloadFailed {
        /// Download identifier.
        id: DownloadId,
        /// Human readable reason.
        message: String,
    },
    /// Transfer was cancelled.
    DownloadCancelled {
        /// Download identifier.
        id: DownloadId,
    },
    /// Queue membership or ordering changed.
    QueueChanged,
}
