//! Metadata for one download waiting on user confirmation.

use std::path::{Path, PathBuf};

/// Everything the confirmation dialog needs before a download is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadPrompt {
    /// Source URL reported by the browser.
    pub url: String,
    /// File name suggested by the URL or supplied by another feature.
    pub file_name: String,
    /// Size reported by the source, when it is known.
    pub size_bytes: Option<u64>,
    /// Full destination path shown and edited in the dialog.
    pub destination: PathBuf,
}

impl DownloadPrompt {
    /// Builds a prompt with an editable destination derived from the file name.
    pub fn new(
        url: impl Into<String>,
        file_name: impl Into<String>,
        size_bytes: Option<u64>,
        downloads_dir: &Path,
    ) -> Self {
        let file_name = sanitize_file_name(&file_name.into());
        let destination = downloads_dir.join(&file_name);
        Self {
            url: url.into(),
            file_name,
            size_bytes,
            destination,
        }
    }

    /// Renames the file and moves the destination into the same directory.
    pub fn set_file_name(&mut self, value: &str) {
        self.file_name = sanitize_file_name(value);
        let directory = self
            .destination
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        self.destination = directory.join(&self.file_name);
    }

    /// Replaces the full destination and keeps the file name in sync.
    pub fn set_destination_path(&mut self, destination: PathBuf) {
        self.destination = destination;
        if let Some(name) = self.destination.file_name() {
            self.file_name = name.to_string_lossy().into_owned();
        }
    }

    /// Replaces the full destination path.
    pub fn set_destination(&mut self, value: &str) {
        self.set_destination_path(PathBuf::from(value));
    }
}

/// Replaces characters that are invalid in a file name.
pub fn sanitize_file_name(value: &str) -> String {
    let mut name: String = value
        .chars()
        .map(|character| {
            if matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            ) {
                '_'
            } else {
                character
            }
        })
        .collect();
    name = name.trim().trim_matches('.').to_owned();
    if name.is_empty() {
        "download".to_owned()
    } else {
        name
    }
}
