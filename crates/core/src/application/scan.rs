//! Page file discovery: scanner contract, filters and normalised results.

pub mod downloads;
pub mod filter;
pub mod image;
pub mod scanner;
pub mod url;

use ::url::Url;

pub use downloads::{download_type, is_download_url};
pub use filter::{FileType, ScanFilter};
pub use image::is_image_url;
pub use scanner::FileScanner;
pub use url::{normalize_url, shorten_url, suggest_file_name};

/// One file discovered on a page before naming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredFile {
    /// Category reported by the page scanner.
    pub file_type: FileType,
    /// Absolute source URL.
    pub url: String,
}

/// One normalised file proposal ready for the download queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLink {
    /// Category of the discovered file.
    pub file_type: FileType,
    /// Full source URL.
    pub url: String,
    /// Suggested file name, always unique enough for the queue.
    pub file_name: String,
}

/// Returns the scanner wired for a file type, if any.
pub fn scanner_for(file_type: FileType) -> Option<&'static dyn FileScanner> {
    scanner::registered(file_type)
}

/// Normalises discovered files and keeps only enabled, implemented types.
///
/// Duplicate URLs within the same file type are removed.
pub fn propose_files(
    items: impl IntoIterator<Item = DiscoveredFile>,
    filter: &ScanFilter,
) -> Vec<FileLink> {
    let mut links = Vec::new();
    for item in items {
        if !filter.is_enabled(item.file_type) {
            continue;
        }
        let Some(scanner) = scanner_for(item.file_type) else {
            continue;
        };
        let Ok(url) = Url::parse(&item.url) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let Some(file_name) = scanner.file_name(&url) else {
            continue;
        };
        let link = FileLink {
            file_type: scanner.file_type(),
            url: url.to_string(),
            file_name,
        };
        if !links.contains(&link) {
            links.push(link);
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discovered(file_type: FileType, url: &str) -> DiscoveredFile {
        DiscoveredFile {
            file_type,
            url: url.to_owned(),
        }
    }

    #[test]
    fn enabled_images_are_proposed() {
        let filter = ScanFilter::defaults();
        let links = propose_files(
            [
                discovered(FileType::Images, "https://example.test/cat.PNG"),
                discovered(FileType::Images, "ftp://example.test/dog.png"),
            ],
            &filter,
        );

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].file_type, FileType::Images);
        assert_eq!(links[0].file_name, "cat.PNG");
    }

    #[test]
    fn disabled_types_are_skipped() {
        let mut filter = ScanFilter::defaults();
        filter.set(FileType::Images, false);
        let links = propose_files(
            [discovered(FileType::Images, "https://example.test/a.jpg")],
            &filter,
        );

        assert!(links.is_empty());
    }

    #[test]
    fn types_without_a_scanner_are_skipped() {
        let mut filter = ScanFilter::defaults();
        filter.set(FileType::Videos, true);
        let links = propose_files(
            [discovered(FileType::Videos, "https://example.test/a.mp4")],
            &filter,
        );

        assert!(links.is_empty());
    }

    #[test]
    fn duplicate_urls_are_removed() {
        let filter = ScanFilter::defaults();
        let links = propose_files(
            [
                discovered(FileType::Images, "https://example.test/a.jpg"),
                discovered(FileType::Images, "https://example.test/a.jpg"),
            ],
            &filter,
        );

        assert_eq!(links.len(), 1);
    }

    #[test]
    fn only_images_have_a_registered_scanner() {
        assert!(scanner_for(FileType::Images).is_some());
        assert!(scanner_for(FileType::Videos).is_none());
        assert!(scanner_for(FileType::Audio).is_none());
        assert!(scanner_for(FileType::Documents).is_none());
        assert!(scanner_for(FileType::Compressed).is_none());
    }
}
