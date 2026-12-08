//! Direct-download detection for URLs that point at a real file.

use ::url::Url;

use crate::application::scan::filter::FileType;
use crate::application::scan::url::last_path_segment;

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "avif", "ico",
];
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "webm", "avi", "mov", "wmv", "flv", "m4v", "mpg", "mpeg", "ts", "3gp",
];
const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "flac", "aac", "ogg", "m4a", "opus", "wma", "aiff",
];
const DOCUMENT_EXTENSIONS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "csv", "epub", "rtf", "odt", "ods",
    "odp",
];
const COMPRESSED_EXTENSIONS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "cab", "lz", "lzma",
];

/// Returns the file type implied by a URL path extension, if any.
pub fn download_type(value: &str) -> Option<FileType> {
    let url = Url::parse(value).ok()?;
    download_type_for_url(&url)
}

fn download_type_for_url(url: &Url) -> Option<FileType> {
    let segment = last_path_segment(url)?;
    let extension = segment.rsplit_once('.')?.1.to_ascii_lowercase();
    type_for_extension(&extension)
}

/// Maps a lowercase file extension to its file type.
pub fn type_for_extension(extension: &str) -> Option<FileType> {
    if IMAGE_EXTENSIONS.contains(&extension) {
        return Some(FileType::Images);
    }
    if VIDEO_EXTENSIONS.contains(&extension) {
        return Some(FileType::Videos);
    }
    if AUDIO_EXTENSIONS.contains(&extension) {
        return Some(FileType::Audio);
    }
    if DOCUMENT_EXTENSIONS.contains(&extension) {
        return Some(FileType::Documents);
    }
    if COMPRESSED_EXTENSIONS.contains(&extension) {
        return Some(FileType::Compressed);
    }
    None
}

/// Returns true when a URL points at a file the downloader should capture.
pub fn is_download_url(value: &str) -> bool {
    download_type(value).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_links_are_compressed_files() {
        assert_eq!(
            download_type("https://download2391.mediafire.com/abc123/File.zip"),
            Some(FileType::Compressed)
        );
    }

    #[test]
    fn extensions_are_case_insensitive() {
        assert_eq!(
            download_type("https://example.test/Video.MP4?token=1"),
            Some(FileType::Videos)
        );
    }

    #[test]
    fn unknown_extensions_are_not_downloads() {
        assert!(!is_download_url("https://www.mediafire.com/file/abc123"));
        assert!(!is_download_url("https://example.test/page.html"));
        assert!(!is_download_url("not a url"));
    }
}
