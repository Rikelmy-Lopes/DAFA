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
    "odp", "sql",
];
const FILE_ROUTE_SEGMENT: &str = "files";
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
///
/// Known file extensions and local `/files/...` routes both count. The route
/// check keeps extensionless or URL-encoded paths from being navigated to.
pub fn is_download_url(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    download_type_for_url(&url).is_some() || is_file_route(&url)
}

fn is_file_route(url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut segments| segments.next())
        .is_some_and(|segment| segment.eq_ignore_ascii_case(FILE_ROUTE_SEGMENT))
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

    #[test]
    fn local_file_routes_are_downloads() {
        assert!(is_download_url(
            "https://example.test/files/C:%2FUsers%2FSI30%2FCoding%2FDB%2Fsigp_belooriente.sql"
        ));
        assert!(is_download_url("https://example.test/Files/report"));
        assert!(is_download_url("http://localhost:8080/files/archive"));
    }

    #[test]
    fn sql_files_are_downloads() {
        assert_eq!(
            download_type("https://example.test/backup.SQL"),
            Some(FileType::Documents)
        );
        assert!(is_download_url("https://example.test/backup.sql"));
    }

    #[test]
    fn unrelated_routes_are_not_downloads() {
        assert!(!is_download_url("https://example.test/file/abc123"));
        assert!(!is_download_url("file:///C:/Users/SI30/file.sql"));
    }
}
