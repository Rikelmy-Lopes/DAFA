//! Pure rules for choosing a file name.

use std::path::{Path, PathBuf};

/// Returns `path` when the predicate accepts it, otherwise a numbered variant.
///
/// The first variant is `<stem>-1<extension>`, then `<stem>-2<extension>`.
/// The original path is returned when every candidate is taken.
pub fn unique_path(path: &Path, is_free: impl Fn(&Path) -> bool) -> PathBuf {
    if is_free(path) {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    for index in 1..=9999 {
        let candidate_name = match &extension {
            Some(extension) => format!("{stem}-{index}.{extension}"),
            None => format!("{stem}-{index}"),
        };
        let candidate = parent.join(candidate_name);
        if is_free(&candidate) {
            return candidate;
        }
    }
    path.to_path_buf()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_the_path_when_it_is_free() {
        assert_eq!(
            unique_path(Path::new("file.bin"), |_| true),
            PathBuf::from("file.bin")
        );
    }

    #[test]
    fn numbers_the_first_variant_after_the_stem() {
        let taken = |path: &Path| path == Path::new("file.bin") || path == Path::new("file-1.bin");

        assert_eq!(
            unique_path(Path::new("file.bin"), |path| !taken(path)),
            PathBuf::from("file-2.bin")
        );
    }

    #[test]
    fn keeps_a_multi_part_extension_in_the_stem() {
        let taken = |path: &Path| path == Path::new("archive.tar.gz");

        assert_eq!(
            unique_path(Path::new("archive.tar.gz"), |path| !taken(path)),
            PathBuf::from("archive.tar-1.gz")
        );
    }

    #[test]
    fn handles_a_name_without_an_extension() {
        let taken = |path: &Path| path == Path::new("README");

        assert_eq!(
            unique_path(Path::new("README"), |path| !taken(path)),
            PathBuf::from("README-1")
        );
    }

    #[test]
    fn replaces_characters_that_are_invalid_in_a_file_name() {
        assert_eq!(
            sanitize_file_name("a/b:c*d?e\"f<g>h|i.j"),
            "a_b_c_d_e_f_g_h_i.j"
        );
    }

    #[test]
    fn trims_spaces_and_dots_from_the_ends() {
        assert_eq!(sanitize_file_name("  report .pdf "), "report .pdf");
        assert_eq!(sanitize_file_name(" .hidden "), "hidden");
    }

    #[test]
    fn falls_back_to_download_for_an_empty_name() {
        assert_eq!(sanitize_file_name(""), "download");
        assert_eq!(sanitize_file_name("   "), "download");
        assert_eq!(sanitize_file_name("..."), "download");
    }

    #[test]
    fn keeps_a_normal_name() {
        assert_eq!(sanitize_file_name("archive.tar.gz"), "archive.tar.gz");
    }
}
