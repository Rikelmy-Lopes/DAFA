//! Ports required by the application and implemented by infrastructure.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use thiserror::Error;

use crate::application::config::{Config, ConfigError, LogLevel};
use crate::domain::download::{DownloadId, DownloadSnapshot};

/// Network transfer failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    /// The request could not be completed.
    #[error("network failure: {0}")]
    Network(String),
    /// The server rejected the request.
    #[error("server returned status {0}")]
    HttpStatus(u16),
    /// The server ignored a byte-range request and sent the whole representation.
    #[error("server ignored the byte range request")]
    RangeIgnored,
    /// The server answered a range request with bytes outside the requested range.
    #[error("server returned bytes outside the requested range")]
    RangeMismatch,
    /// The request was cancelled by the application.
    #[error("transfer cancelled")]
    Cancelled,
    /// The server refused the transfer as too frequent and kept asking for a wait.
    #[error("server is rate limiting downloads; try again later")]
    RateLimited,
}

impl From<StorageError> for TransportError {
    fn from(error: StorageError) -> Self {
        TransportError::Network(error.to_string())
    }
}

/// Launching a published file with an external program failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OpenError {
    /// The path no longer names an existing file.
    #[error("file is not available: {0}")]
    Unavailable(String),
    /// The operating system could not start a program for the file.
    #[error("could not launch a program: {0}")]
    Launch(String),
    /// The platform has no file opener adapter.
    #[error("opening files is not supported on this platform")]
    Unsupported,
}

/// Filesystem failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StorageError {
    /// A file could not be created, written or read.
    #[error("filesystem failure: {0}")]
    Io(String),
    /// The destination does not contain a file name.
    #[error("destination has no file name")]
    MissingFileName,
}

/// Metadata a server reports before a transfer starts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceMetadata {
    /// Total size when the server reports it.
    pub size_bytes: Option<u64>,
    /// File name from the response disposition, when present.
    pub file_name: Option<String>,
    /// Extension inferred from the response content type, without the leading dot.
    pub extension: Option<String>,
}

impl SourceMetadata {
    /// Returns the same metadata with the given size.
    pub fn with_size(mut self, size_bytes: Option<u64>) -> Self {
        self.size_bytes = size_bytes;
        self
    }
}

/// Asynchronous-friendly transfer abstraction with resume and cancellation.
pub trait DownloadTransport: Send + Sync {
    /// Transfers one source to its destination, reporting progress and honouring cancellation.
    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError>;

    /// Inspects the source headers without downloading the body.
    ///
    /// Adapters that cannot inspect a source return the default metadata.
    fn probe_metadata(&self, _url: &str) -> Result<SourceMetadata, TransportError> {
        Ok(SourceMetadata::default())
    }
}

/// Everything a transport needs to perform one transfer.
#[derive(Clone)]
pub struct TransferRequest {
    /// Source URL.
    pub url: String,
    /// Final destination path.
    pub destination: std::path::PathBuf,
    /// Maximum number of segments to request.
    pub segment_count: usize,
    /// Stable identifier used for bandwidth accounting.
    pub download_id: DownloadId,
    /// Shared bandwidth budget every active transfer registers with.
    pub bandwidth: Arc<dyn BandwidthLimiter>,
}

impl std::fmt::Debug for TransferRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TransferRequest")
            .field("url", &self.url)
            .field("destination", &self.destination)
            .field("segment_count", &self.segment_count)
            .field("download_id", &self.download_id)
            .finish()
    }
}

/// Shared bandwidth budget for every active transfer.
pub trait BandwidthLimiter: Send + Sync {
    /// Registers a transfer so it participates in bandwidth sharing.
    fn begin(&self, download: &DownloadId);

    /// Stops sharing bandwidth for a transfer.
    fn end(&self, download: &DownloadId);

    /// Returns the current per-download share in bytes per second, zero for unlimited.
    fn share(&self, download: &DownloadId) -> u64;

    /// Blocks until `bytes` may be written, or returns false when cancelled.
    fn acquire(&self, download: &DownloadId, bytes: u64, cancelled: &dyn Fn() -> bool) -> bool;

    /// Replaces the global cap; zero means unlimited.
    fn set_limit(&self, bytes_per_second: u64);
}

/// Summary of a completed transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferOutcome {
    /// Total bytes transferred.
    pub downloaded: u64,
    /// Total size when the server reported it.
    pub total: Option<u64>,
    /// Extension inferred from the response content type or file signature.
    pub extension: Option<String>,
    /// Path actually published, which can differ when the requested path was taken.
    pub destination: PathBuf,
}

/// Open handle that appends to a partial file without reopening it.
pub trait PartialWriter {
    /// Appends bytes at the end of the partial file.
    fn append(&mut self, bytes: &[u8]) -> Result<(), StorageError>;
    /// Flushes buffered bytes and releases the file.
    fn finish(self: Box<Self>) -> Result<(), StorageError>;
}

/// Open handle that writes to a preallocated file at specific offsets.
pub trait RandomAccessWriter: Send {
    /// Writes bytes at the given offset.
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError>;
    /// Flushes buffered bytes and releases the file.
    fn finish(self: Box<Self>) -> Result<(), StorageError>;
}

impl RandomAccessWriter for Box<dyn RandomAccessWriter> {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.as_mut().write_at(offset, bytes)
    }

    fn finish(self: Box<Self>) -> Result<(), StorageError> {
        (*self).finish()
    }
}

/// Partial-file layout a transfer writes.
///
/// The two layouts are stored in different files so one can never be read as
/// the other: an appended file holds exactly the bytes received, while a
/// preallocated file is already at its full size before any byte arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialLayout {
    /// One file grown by appending bytes in arrival order.
    Append,
    /// One preallocated file written at absolute offsets.
    RandomAccess,
}

/// Partial-file management used by transfers.
pub trait DownloadStorage: Send + Sync {
    /// Returns the bytes appended to the append partial file.
    ///
    /// Returns zero when a random-access partial or a segment manifest exists:
    /// the append layout does not own those files and must not resume them.
    fn existing_len(&self, destination: &Path) -> Result<u64, StorageError>;
    /// Returns the allocated length of the random-access partial file.
    fn random_access_len(&self, destination: &Path) -> Result<u64, StorageError>;
    /// Returns the path of the segment-progress manifest for a destination.
    fn progress_path(&self, destination: &Path) -> Result<PathBuf, StorageError>;
    /// Removes a stale partial file before a new transfer starts.
    fn reset(&self, destination: &Path) -> Result<(), StorageError>;
    /// Opens the partial file for appending, creating it when missing.
    fn open_writer(&self, destination: &Path) -> Result<Box<dyn PartialWriter>, StorageError>;
    /// Preallocates a file of the given size and returns a random-access writer.
    fn preallocate(
        &self,
        destination: &Path,
        size: u64,
    ) -> Result<Box<dyn RandomAccessWriter>, StorageError>;
    /// Returns the validator saved for the partial file, when one exists.
    fn resume_validator(&self, destination: &Path) -> Result<Option<String>, StorageError>;
    /// Saves the validator used by the next `If-Range` resume, or clears it for `None`.
    fn save_resume_validator(
        &self,
        destination: &Path,
        validator: Option<&str>,
    ) -> Result<(), StorageError>;
    /// Publishes the partial file of `layout` without replacing an existing file.
    fn finalize(&self, destination: &Path, layout: PartialLayout) -> Result<PathBuf, StorageError>;
    /// Deletes the partial file and any published destination.
    fn discard(&self, destination: &Path) -> Result<(), StorageError>;
    /// Returns a destination that is free on disk and not listed in `reserved`.
    fn unique_destination(
        &self,
        destination: &Path,
        reserved: &[PathBuf],
    ) -> Result<PathBuf, StorageError>;
    /// Renames a published file, returning the path actually used.
    fn rename(&self, from: &Path, to: &Path) -> Result<std::path::PathBuf, StorageError>;
}

/// Opens a published file with the platform's default program.
pub trait FileOpener: Send + Sync {
    /// Opens `path` with the associated program and returns a typed failure.
    fn open(&self, path: &Path) -> Result<(), OpenError>;
}

/// Data recovered from a persisted file, plus problems worth logging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadReport<T> {
    /// The data that could be recovered.
    pub value: T,
    /// Recoverable problems found while loading.
    pub warnings: Vec<String>,
}

impl<T> LoadReport<T> {
    /// Creates a report without recovery problems.
    pub fn clean(value: T) -> Self {
        Self {
            value,
            warnings: Vec::new(),
        }
    }

    /// Creates a report with one recovery problem.
    pub fn with_warning(value: T, warning: String) -> Self {
        Self {
            value,
            warnings: vec![warning],
        }
    }
}

/// Download snapshot storage failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DownloadRepositoryError {
    /// The persisted file could not be read.
    #[error("could not read downloads: {0}")]
    Read(String),
    /// The persisted file could not be written.
    #[error("could not write downloads: {0}")]
    Write(String),
    /// The persisted file is not valid download data.
    #[error("downloads file is malformed: {0}")]
    Malformed(String),
}

/// Persistent download list, kept separate from the configuration file.
pub trait DownloadRepository: Send + Sync {
    /// Loads every recoverable download. A missing file is an empty list.
    fn load(&self) -> Result<LoadReport<Vec<DownloadSnapshot>>, DownloadRepositoryError>;
    /// Replaces the stored list atomically.
    fn save(&self, downloads: &[DownloadSnapshot]) -> Result<(), DownloadRepositoryError>;
}

/// Persistent configuration storage.
pub trait ConfigRepository: Send + Sync {
    /// Loads configuration, recovering to defaults when the file is malformed.
    fn load(&self) -> Result<LoadReport<Config>, ConfigError>;
    /// Saves configuration atomically.
    fn save(&self, config: &Config) -> Result<(), ConfigError>;
}

/// Structured logging port.
pub trait Logger: Send + Sync {
    /// Records a lifecycle message.
    fn info(&self, message: &str);
    /// Records a recoverable problem.
    fn warn(&self, message: &str);
    /// Records a failure the user must see.
    fn error(&self, message: &str);
    /// Records flow details.
    fn debug(&self, message: &str);
    /// Records one download lifecycle event with its stable ID and redacted URL.
    fn download(&self, level: LogLevel, id: &str, url: &str, event: &str, message: &str);
}

/// Key lookup with English fallback.
pub trait TranslationProvider: Send + Sync {
    /// Returns the text for a dotted key in the requested locale.
    fn translate(&self, locale: &str, key: &str) -> String;
    /// Returns the locales shipped in the binary.
    fn locales(&self) -> Vec<String>;
}

/// Timestamps for events and logs.
pub trait Clock: Send + Sync {
    /// Returns the current instant.
    fn now(&self) -> SystemTime;
}

/// Stable identifier creation.
pub trait IdGenerator: Send + Sync {
    /// Returns a new unique download identifier.
    fn next_download_id(&self) -> DownloadId;
}
