//! Per-user locations for configuration, logs and downloads.

use std::path::{Path, PathBuf};

use thiserror::Error;

const APP_DIR_NAME: &str = "DAFA";

/// A required platform directory could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PathsError {
    /// No local application data directory is available.
    #[error("local application data directory is unavailable")]
    NoLocalData,
    /// No user configuration directory is available.
    #[error("configuration directory is unavailable")]
    NoConfig,
    /// No user state directory is available.
    #[error("state directory is unavailable")]
    NoState,
    /// No downloads directory is available.
    #[error("downloads directory is unavailable")]
    NoDownloads,
}

/// Resolved filesystem locations owned by the application.
#[derive(Debug, Clone)]
pub struct AppPaths {
    config_dir: PathBuf,
    logs_dir: PathBuf,
    state_dir: PathBuf,
    downloads_dir: PathBuf,
}

impl AppPaths {
    /// Resolves paths from the current platform environment.
    #[cfg(target_os = "windows")]
    pub fn discover() -> Result<Self, PathsError> {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir)
            .ok_or(PathsError::NoLocalData)?;
        let base = local.join(APP_DIR_NAME);
        let logs = base.join("logs");
        let downloads = dirs::download_dir().ok_or(PathsError::NoDownloads)?;
        Ok(Self::from_roots(base.clone(), logs, base, downloads))
    }

    /// Resolves paths from the current platform environment.
    #[cfg(not(target_os = "windows"))]
    pub fn discover() -> Result<Self, PathsError> {
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(dirs::config_dir)
            .ok_or(PathsError::NoConfig)?;
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(dirs::state_dir)
            .ok_or(PathsError::NoState)?;
        let downloads = dirs::download_dir().ok_or(PathsError::NoDownloads)?;
        Ok(Self::from_roots(
            config_root.join("dafa"),
            state_root.join("dafa").join("logs"),
            state_root.join("dafa"),
            downloads,
        ))
    }

    /// Builds paths from explicit roots, used by tests and adapters.
    pub fn from_roots(
        config_dir: PathBuf,
        logs_dir: PathBuf,
        state_dir: PathBuf,
        downloads_dir: PathBuf,
    ) -> Self {
        Self {
            config_dir,
            logs_dir,
            state_dir,
            downloads_dir,
        }
    }

    /// Directory that holds the configuration file.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Directory that holds rotated log files.
    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    /// Directory that holds mutable application state, such as the download list.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Default destination directory for downloads.
    pub fn downloads_dir(&self) -> &Path {
        &self.downloads_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_roots_are_preserved() {
        let paths = AppPaths::from_roots(
            PathBuf::from("config"),
            PathBuf::from("logs"),
            PathBuf::from("state"),
            PathBuf::from("downloads"),
        );

        assert_eq!(paths.config_dir(), Path::new("config"));
        assert_eq!(paths.logs_dir(), Path::new("logs"));
        assert_eq!(paths.state_dir(), Path::new("state"));
        assert_eq!(paths.downloads_dir(), Path::new("downloads"));
    }
}
