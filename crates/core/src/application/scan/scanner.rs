//! Contract shared by every page scanner.

use ::url::Url;

use crate::application::scan::filter::FileType;

/// One scanner that turns page elements into candidate file URLs.
pub trait FileScanner: Send + Sync {
    /// File type produced by this scanner.
    fn file_type(&self) -> FileType;

    /// Returns a normalised file name, or `None` when the URL does not belong here.
    fn file_name(&self, url: &Url) -> Option<String>;
}

/// Returns the scanner wired for a file type, if any.
pub fn registered(file_type: FileType) -> Option<&'static dyn FileScanner> {
    match file_type {
        FileType::Images => Some(&super::image::ImageScanner),
        FileType::Videos | FileType::Audio | FileType::Documents | FileType::Compressed => None,
    }
}
