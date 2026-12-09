//! Metadata for one download waiting on user confirmation.

use std::path::{Path, PathBuf};

use dafa_core::{
    compose_file_name, destination_in, sanitize_extension, sanitize_file_name, split_file_name,
    suggest_file_name, FileLink, SourceMetadata,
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

    /// Builds a prompt from a scanned file, keeping the current download folder.
    pub fn from_file_link(link: &FileLink, downloads_dir: &Path) -> Self {
        Self::new(
            link.url.clone(),
            link.file_name.clone(),
            None,
            downloads_dir,
        )
    }

    /// Builds a prompt from an entered URL and the metadata its server reported.
    ///
    /// A missing file name falls back to the URL path. A reported extension
    /// fills the field only when the chosen name does not already carry one.
    pub fn from_source(
        url: impl Into<String>,
        metadata: &SourceMetadata,
        downloads_dir: &Path,
    ) -> Self {
        let url = url.into();
        let file_name = metadata
            .file_name
            .clone()
            .unwrap_or_else(|| suggest_file_name(&url));
        let mut prompt = Self::new(url, file_name, metadata.size_bytes, downloads_dir);
        if prompt.extension.is_empty() {
            if let Some(extension) = &metadata.extension {
                prompt.set_extension(extension);
            }
        }
        prompt
    }

    /// Returns the final destination built from directory, stem and extension.
    pub fn destination(&self) -> PathBuf {
        let file_name = compose_file_name(&self.file_name, &self.extension);
        destination_in(&self.directory, &file_name)
    }

    /// Replaces the file stem, keeping the extension and directory.
    ///
    /// The value is stored as typed so spaces and characters that are only
    /// invalid on disk stay visible while the user edits the field. Sanitizing
    /// happens when [`Self::destination`] builds the final path.
    pub fn set_file_name(&mut self, value: &str) {
        self.file_name = value.to_owned();
    }

    /// Replaces the extension, keeping the file stem and directory.
    pub fn set_extension(&mut self, value: &str) {
        self.extension = sanitize_extension(value);
    }

    /// Records a size probed from this prompt's source, ignoring another URL.
    pub fn apply_probed_size(&mut self, url: &str, size: u64) {
        if self.url == url {
            self.size_bytes = Some(size);
        }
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

#[cfg(test)]
mod tests {
    use dafa_core::FileType;

    use super::*;

    fn link(file_name: &str) -> FileLink {
        FileLink {
            file_type: FileType::Compressed,
            url: "https://example.test/files/archive.rar".to_owned(),
            file_name: file_name.to_owned(),
        }
    }

    #[test]
    fn scanned_file_prefills_url_stem_extension_and_folder() {
        let downloads_dir = Path::new("C:/Downloads");

        let prompt = DownloadPrompt::from_file_link(&link("archive.rar"), downloads_dir);

        assert_eq!(prompt.url, "https://example.test/files/archive.rar");
        assert_eq!(prompt.file_name, "archive");
        assert_eq!(prompt.extension, "rar");
        assert_eq!(prompt.size_bytes, None);
        assert_eq!(prompt.directory, downloads_dir);
    }

    #[test]
    fn scanned_file_destination_stays_inside_the_download_folder() {
        let downloads_dir = Path::new("C:/Downloads");

        let prompt = DownloadPrompt::from_file_link(&link("archive.rar"), downloads_dir);

        assert_eq!(prompt.destination(), downloads_dir.join("archive.rar"));
    }

    #[test]
    fn scanned_file_without_extension_keeps_an_empty_extension() {
        let prompt = DownloadPrompt::from_file_link(&link("README"), Path::new("C:/Downloads"));

        assert_eq!(prompt.file_name, "README");
        assert_eq!(prompt.extension, "");
    }

    #[test]
    fn typing_keeps_spaces_in_the_file_stem() {
        let mut prompt = DownloadPrompt::new(
            "https://example.test/files/archive.rar",
            "archive.rar",
            None,
            Path::new("C:/Downloads"),
        );

        prompt.set_file_name("my report");

        assert_eq!(prompt.file_name, "my report");
    }

    #[test]
    fn typing_keeps_invalid_characters_visible() {
        let mut prompt = DownloadPrompt::new(
            "https://example.test/files/archive.rar",
            "archive.rar",
            None,
            Path::new("C:/Downloads"),
        );

        prompt.set_file_name("a/b:c?d");

        assert_eq!(prompt.file_name, "a/b:c?d");
    }

    #[test]
    fn probed_size_is_applied_to_the_matching_source() {
        let mut prompt = DownloadPrompt::new(
            "https://example.test/files/archive.rar",
            "archive.rar",
            None,
            Path::new("C:/Downloads"),
        );

        prompt.apply_probed_size("https://example.test/files/archive.rar", 2048);

        assert_eq!(prompt.size_bytes, Some(2048));
    }

    #[test]
    fn probed_size_for_another_source_is_ignored() {
        let mut prompt = DownloadPrompt::new(
            "https://example.test/files/archive.rar",
            "archive.rar",
            None,
            Path::new("C:/Downloads"),
        );

        prompt.apply_probed_size("https://example.test/files/other.rar", 2048);

        assert_eq!(prompt.size_bytes, None);
    }

    #[test]
    fn destination_sanitizes_the_typed_file_stem() {
        let mut prompt = DownloadPrompt::new(
            "https://example.test/files/archive.rar",
            "archive.rar",
            None,
            Path::new("C:/Downloads"),
        );

        prompt.set_file_name("  my report  ");
        prompt.set_extension("pdf");

        assert_eq!(
            prompt.destination(),
            Path::new("C:/Downloads").join("my report.pdf")
        );
    }

    #[test]
    fn destination_replaces_invalid_characters_from_the_file_stem() {
        let mut prompt = DownloadPrompt::new(
            "https://example.test/files/archive.rar",
            "archive.rar",
            None,
            Path::new("C:/Downloads"),
        );

        prompt.set_file_name("my:report");
        prompt.set_extension("pdf");

        assert_eq!(
            prompt.destination(),
            Path::new("C:/Downloads").join("my_report.pdf")
        );
    }

    fn metadata(
        file_name: Option<&str>,
        extension: Option<&str>,
        size: Option<u64>,
    ) -> SourceMetadata {
        SourceMetadata {
            size_bytes: size,
            file_name: file_name.map(str::to_owned),
            extension: extension.map(str::to_owned),
        }
    }

    #[test]
    fn manual_source_prefills_reported_name_extension_size_and_folder() {
        let prompt = DownloadPrompt::from_source(
            "https://example.test/download?id=7",
            &metadata(Some("report.pdf"), Some("pdf"), Some(2048)),
            Path::new("C:/Downloads"),
        );

        assert_eq!(prompt.url, "https://example.test/download?id=7");
        assert_eq!(prompt.file_name, "report");
        assert_eq!(prompt.extension, "pdf");
        assert_eq!(prompt.size_bytes, Some(2048));
        assert_eq!(prompt.directory, Path::new("C:/Downloads"));
    }

    #[test]
    fn manual_source_falls_back_to_the_url_file_name() {
        let prompt = DownloadPrompt::from_source(
            "https://example.test/files/archive.rar",
            &SourceMetadata::default(),
            Path::new("C:/Downloads"),
        );

        assert_eq!(prompt.file_name, "archive");
        assert_eq!(prompt.extension, "rar");
    }

    #[test]
    fn manual_source_fills_a_missing_extension_from_the_content_type() {
        let prompt = DownloadPrompt::from_source(
            "https://example.test/download",
            &metadata(Some("report"), Some("pdf"), None),
            Path::new("C:/Downloads"),
        );

        assert_eq!(prompt.file_name, "report");
        assert_eq!(prompt.extension, "pdf");
    }

    #[test]
    fn manual_source_keeps_the_reported_name_extension() {
        let prompt = DownloadPrompt::from_source(
            "https://example.test/download",
            &metadata(Some("photo.jpg"), Some("png"), None),
            Path::new("C:/Downloads"),
        );

        assert_eq!(prompt.extension, "jpg");
    }
}
