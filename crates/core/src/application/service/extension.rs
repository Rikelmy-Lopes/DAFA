//! File-extension correction after a download publishes its bytes.

use std::path::{Path, PathBuf};

use crate::application::scan::image::PLACEHOLDER_EXTENSION;

/// Returns the destination with a corrected extension, or `None` when it has a real one.
///
/// Only a missing extension or the placeholder the image scanner invents is
/// replaced. Every other extension is user-confirmed: the name wins over the
/// detected type, which may be wrong for a generic server response.
pub(super) fn corrected_path(destination: &Path, extension: Option<&str>) -> Option<PathBuf> {
    let extension = extension?;
    let Some(current) = destination.extension().and_then(|value| value.to_str()) else {
        return Some(destination.with_extension(extension));
    };
    if !current.eq_ignore_ascii_case(PLACEHOLDER_EXTENSION) {
        return None;
    }
    Some(destination.with_extension(extension))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detected_extension_replaces_a_placeholder() {
        let path = PathBuf::from("image.img");

        assert_eq!(
            corrected_path(&path, Some("jpg")),
            Some(PathBuf::from("image.jpg"))
        );
    }

    #[test]
    fn known_extension_is_never_replaced() {
        let path = PathBuf::from("archive.rar");

        assert_eq!(corrected_path(&path, Some("bmp")), None);
    }

    #[test]
    fn known_extension_of_any_case_is_never_replaced() {
        let path = PathBuf::from("archive.RAR");

        assert_eq!(corrected_path(&path, Some("bmp")), None);
    }

    #[test]
    fn user_confirmed_extension_outside_the_known_types_is_never_replaced() {
        assert_eq!(
            corrected_path(&PathBuf::from("script.py"), Some("txt")),
            None
        );
        assert_eq!(corrected_path(&PathBuf::from("app.jar"), Some("zip")), None);
    }

    #[test]
    fn matching_extension_is_kept() {
        let path = PathBuf::from("image.JPG");

        assert_eq!(corrected_path(&path, Some("jpg")), None);
    }

    #[test]
    fn missing_extension_is_added() {
        let path = PathBuf::from("image");

        assert_eq!(
            corrected_path(&path, Some("png")),
            Some(PathBuf::from("image.png"))
        );
    }

    #[test]
    fn unknown_type_leaves_the_name_alone() {
        assert_eq!(corrected_path(&PathBuf::from("image.img"), None), None);
    }
}
