//! Typed application failures shared by commands and use cases.

use thiserror::Error;

use crate::application::config::ConfigError;
use crate::application::ports::{OpenError, StorageError, TransportError};
use crate::domain::errors::DomainError;

/// A command or use case could not complete.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ApplicationError {
    /// The requested download does not exist.
    #[error("download not found")]
    DownloadNotFound,
    /// The URL could not be parsed.
    #[error("invalid url: {0}")]
    InvalidUrl(String),
    /// Only HTTP and HTTPS sources are supported.
    #[error("unsupported url scheme: {0}")]
    UnsupportedScheme(String),
    /// The configured concurrency limit is already in use.
    #[error("concurrency limit reached")]
    ConcurrencyLimitReached,
    /// The previous transfer did not stop within the configured wait limit.
    #[error("previous transfer is still running")]
    PreviousTransferStillRunning,
    /// Only a finished download can be opened.
    #[error("download is not completed")]
    DownloadNotCompleted,
    /// The download is not in a state that accepts the action.
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// The file could not be opened with an external program.
    #[error(transparent)]
    Open(#[from] OpenError),
    /// Transport adapter failure.
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// Storage adapter failure.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Configuration failure.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// An internal lock was poisoned.
    #[error("internal state lock is unavailable")]
    LockPoisoned,
    /// The selected locale has no catalog.
    #[error("unknown locale: {0}")]
    UnknownLocale(String),
}
