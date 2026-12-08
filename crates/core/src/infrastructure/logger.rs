//! Tracing-based logging with daily rotation and bounded retention.

use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::application::config::LogLevel;
use crate::application::ports::Logger;
use crate::infrastructure::paths::AppPaths;

const LOG_FILE_PREFIX: &str = "dafa.log";
const LOG_RETENTION: usize = 7;

/// Logging could not be initialised.
#[derive(Debug, Error)]
pub enum LogError {
    /// Another subscriber is already installed.
    #[error("logging is already initialised")]
    AlreadyInitialized,
    /// The log filter is invalid.
    #[error("invalid log filter: {0}")]
    InvalidFilter(String),
    /// The log directory could not be created.
    #[error("cannot create log directory: {0}")]
    Directory(String),
}

/// Keeps the background writer alive for the application lifetime.
pub struct LogGuard {
    _guard: tracing_appender::non_blocking::WorkerGuard,
}

/// Logger that writes structured events through `tracing`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TracingLogger;

impl Logger for TracingLogger {
    fn info(&self, message: &str) {
        tracing::info!("{message}");
    }

    fn warn(&self, message: &str) {
        tracing::warn!("{message}");
    }

    fn error(&self, message: &str) {
        tracing::error!("{message}");
    }

    fn debug(&self, message: &str) {
        tracing::debug!("{message}");
    }
}

/// Installs the global subscriber and returns the guard that flushes it.
pub fn init_logging(paths: &AppPaths, level: LogLevel) -> Result<LogGuard, LogError> {
    fs::create_dir_all(paths.logs_dir()).map_err(|error| LogError::Directory(error.to_string()))?;
    prune_logs(paths.logs_dir(), LOG_RETENTION);
    let appender = tracing_appender::rolling::daily(paths.logs_dir(), LOG_FILE_PREFIX);
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_new(level.as_filter())
        .map_err(|error| LogError::InvalidFilter(error.to_string()))?;
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer),
        )
        .try_init()
        .map_err(|_| LogError::AlreadyInitialized)?;
    Ok(LogGuard { _guard: guard })
}

/// Deletes the oldest log files beyond the retention limit.
pub fn prune_logs(directory: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(LOG_FILE_PREFIX)
        })
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|(modified, _)| *modified);
    let remove_count = files.len() - keep;
    for (_, path) in files.into_iter().take(remove_count) {
        let _ = fs::remove_file(path);
    }
}

impl LogLevel {
    /// Returns the filter directive for this level.
    pub fn as_filter(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_keeps_only_the_newest_files() {
        let directory = tempfile::tempdir().expect("tempdir");
        for index in 0..5 {
            let path = directory.path().join(format!("{LOG_FILE_PREFIX}.{index}"));
            fs::write(&path, b"log").expect("write");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        prune_logs(directory.path(), 2);

        let remaining = fs::read_dir(directory.path()).expect("read").count();
        assert_eq!(remaining, 2);
    }

    #[test]
    fn levels_map_to_filters() {
        assert_eq!(LogLevel::Info.as_filter(), "info");
        assert_eq!(LogLevel::Trace.as_filter(), "trace");
    }
}
