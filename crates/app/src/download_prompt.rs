//! Metadata for one download waiting on user confirmation.

use std::path::{Path, PathBuf};

use dafa_core::{
    compose_file_name, destination_in, sanitize_extension, sanitize_file_name, split_file_name,
};

/// Everything the confirmation dialog needs before a download is queued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadPrompt {
    /// Source URL reported by the browser.
    pub url: String,
    /// File stem shown in the dialog, without the extension.
    pub file_name: String,
    /// File extension shown in the dialog, without the leading dot.
    pub extension: String,
    /// Size reported by the source, when it is known.
    pub size_bytes: Option<u64>,
    /// Directory that will receive the file.
    pub directory: PathBuf,
}

impl DownloadPrompt {
    /// Builds a prompt with the destination derived from the suggested name.
    pub fn new(
        url: impl Into<String>,
        file_name: impl Into<String>,
        size_bytes: Option<u64>,
        downloads_dir: &Path,
    ) -> Self {
        let (file_name, extension) = split_file_name(&sanitize_file_name(&file_name.into()));
        Self {
            url: url.into(),
            file_name,
            extension,
            size_bytes,
            directory: downloads_dir.to_path_buf(),
        }
    }

    /// Returns the final destination built from directory, stem and extension.
    pub fn destination(&self) -> PathBuf {
        let file_name = compose_file_name(&self.file_name, &self.extension);
        destination_in(&self.directory, &file_name)
    }

    /// Replaces the file stem, keeping the extension and directory.
    pub fn set_file_name(&mut self, value: &str) {
        self.file_name = sanitize_file_name(value);
    }

    /// Replaces the extension, keeping the file stem and directory.
    pub fn set_extension(&mut self, value: &str) {
        self.extension = sanitize_extension(value);
    }

    /// Moves the destination into `directory` without changing the file name.
    pub fn set_directory(&mut self, directory: PathBuf) {
        self.directory = directory;
    }

    /// Replaces the whole destination and keeps stem, extension and directory in sync.
    pub fn set_destination_path(&mut self, destination: PathBuf) {
        if let Some(directory) = destination.parent() {
            self.directory = directory.to_path_buf();
        }
        if let Some(name) = destination.file_name() {
            let name = name.to_string_lossy().into_owned();
            let (file_name, extension) = split_file_name(&name);
            self.file_name = file_name;
            self.extension = extension;
        }
    }
}
