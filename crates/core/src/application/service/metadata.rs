//! Preview and metadata use cases.

use std::path::{Path, PathBuf};

use url::Url;

use crate::application::errors::ApplicationError;
use crate::application::ports::SourceMetadata;

use super::model::DownloadService;

impl DownloadService {
    /// Returns a destination that does not collide with a tracked download.
    ///
    /// The queue also checks the filesystem before enqueueing. This query does
    /// not touch the disk, so callers use it for previews.
    pub fn available_destination(&self, destination: &Path) -> Result<PathBuf, ApplicationError> {
        let reserved = self.tracked_destinations()?;
        Ok(crate::application::naming::unique_path(
            destination,
            |candidate| !reserved.iter().any(|taken| taken == candidate),
        ))
    }

    /// Inspects the source headers and returns metadata without downloading the body.
    pub fn probe_metadata(&self, url: &str) -> Result<SourceMetadata, ApplicationError> {
        let parsed =
            Url::parse(url).map_err(|error| ApplicationError::InvalidUrl(error.to_string()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ApplicationError::UnsupportedScheme(
                parsed.scheme().to_owned(),
            ));
        }
        Ok(self.inner.ports.transport.probe_metadata(parsed.as_str())?)
    }
}
