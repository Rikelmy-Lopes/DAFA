//! Image scanner: names image elements without requiring a file extension.

use url::Url;

use crate::application::scan::filter::FileType;
use crate::application::scan::scanner::FileScanner;
use crate::application::scan::url::{last_path_segment, stable_hash};

/// Extension given to scanned images whose source has no file extension.
pub const PLACEHOLDER_EXTENSION: &str = "img";

/// Scanner for `<img>` and `<source>` elements.
pub struct ImageScanner;

impl FileScanner for ImageScanner {
    fn file_type(&self) -> FileType {
        FileType::Images
    }

    fn file_name(&self, url: &Url) -> Option<String> {
        if let Some(name) = image_file_name(url) {
            return Some(name);
        }
        let segment = last_path_segment(url)
            .filter(|segment| *segment != "images")
            .unwrap_or("image");
        Some(format!(
            "{segment}-{:08x}.{PLACEHOLDER_EXTENSION}",
            stable_hash(url.as_str())
        ))
    }
}

/// Returns true when the URL path carries a supported image extension.
pub fn is_image_url(value: &str) -> bool {
    Url::parse(value)
        .ok()
        .and_then(|url| image_file_name(&url))
        .is_some()
}

fn image_file_name(url: &Url) -> Option<String> {
    let segment = last_path_segment(url)?;
    let extension = segment.rsplit_once('.')?.1.to_ascii_lowercase();
    let supported = matches!(
        extension.as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "avif" | "ico"
    );
    supported.then(|| segment.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(value: &str) -> Url {
        Url::parse(value).expect("valid url")
    }

    #[test]
    fn real_file_names_are_kept() {
        assert_eq!(
            ImageScanner.file_name(&url("https://example.test/cat.PNG")),
            Some("cat.PNG".to_owned())
        );
    }

    #[test]
    fn extension_less_sources_get_a_unique_name() {
        let first = ImageScanner
            .file_name(&url("https://encrypted-tbn0.gstatic.com/images?q=one"))
            .expect("name");
        let second = ImageScanner
            .file_name(&url("https://encrypted-tbn0.gstatic.com/images?q=two"))
            .expect("name");

        assert!(first.starts_with("image-"));
        assert!(first.ends_with(".img"));
        assert_ne!(first, second);
    }

    #[test]
    fn supported_extensions_are_recognised() {
        assert!(is_image_url("https://example.test/a.webp?size=large"));
        assert!(!is_image_url("https://example.test/page.html"));
    }
}
