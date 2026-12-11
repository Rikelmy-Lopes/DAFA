//! Address and display helpers shared by the browser UI.

use percent_encoding::percent_decode_str;
use url::Url;

/// Accepts a bare host such as `google.com` by adding the default scheme.
///
/// Absolute URLs and non-web schemes are returned unchanged. Empty input
/// returns `None`.
pub fn normalize_url(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(trimmed.to_owned());
    }
    if has_scheme_separator(trimmed) {
        return Some(trimmed.to_owned());
    }
    for (prefix, scheme) in [("http:", "http"), ("https:", "https")] {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim_start_matches('/');
            return Some(format!("{scheme}://{rest}"));
        }
    }
    for prefix in [
        "about:",
        "data:",
        "mailto:",
        "file:",
        "blob:",
        "view-source:",
        "javascript:",
    ] {
        if lower.starts_with(prefix) {
            return Some(trimmed.to_owned());
        }
    }
    let host = trimmed.split('/').next().unwrap_or(trimmed);
    let scheme = if is_local_host(host) { "http" } else { "https" };
    Some(format!("{scheme}://{trimmed}"))
}

/// Returns true when the value starts with an absolute `scheme://` URL.
fn has_scheme_separator(value: &str) -> bool {
    let Some((scheme, _)) = value.split_once("://") else {
        return false;
    };
    let mut characters = scheme.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    characters
        .all(|character| character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.'))
}

fn is_local_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.starts_with("localhost:")
        || host.starts_with("127.")
        || host.starts_with("[::1]")
}

/// Returns a safe file name suggested by the URL path.
///
/// The last segment is percent-decoded, then reduced to its final path
/// component so encoded separators such as `%2F` keep the real file name.
/// A `+` stays literal: a path is not form encoding.
pub fn suggest_file_name(value: &str) -> String {
    let Ok(url) = Url::parse(value) else {
        return "download".to_owned();
    };
    let Some(segment) = last_path_segment(&url) else {
        return "download".to_owned();
    };
    let decoded = percent_decode_str(segment).decode_utf8_lossy();
    let name = decoded
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim();
    if name.is_empty() || name == "." || name == ".." {
        return "download".to_owned();
    }
    name.to_owned()
}

/// Shortens a URL in the middle without changing its identity.
pub fn shorten_url(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars || max_chars < 5 {
        return value.to_owned();
    }
    let keep = max_chars - 3;
    let head_len = keep / 2;
    let tail_len = keep - head_len;
    let head: String = value.chars().take(head_len).collect();
    let tail: String = value
        .chars()
        .rev()
        .take(tail_len)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}...{tail}")
}

/// Returns the trimmed last path segment when it is not empty.
pub(crate) fn last_path_segment(url: &Url) -> Option<&str> {
    url.path_segments()?
        .next_back()
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
}

/// Stable 32-bit hash used to name files whose URL has no useful segment.
pub(crate) fn stable_hash(value: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for byte in value.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggested_file_name_comes_from_the_path() {
        assert_eq!(
            suggest_file_name("https://example.test/images/cat.png?size=2"),
            "cat.png"
        );
    }

    #[test]
    fn suggested_file_name_has_a_fallback() {
        assert_eq!(suggest_file_name("https://example.test/"), "download");
        assert_eq!(suggest_file_name("not a url"), "download");
    }

    #[test]
    fn encoded_separators_keep_the_final_file_name() {
        assert_eq!(
            suggest_file_name(
                "https://example.test/files/C:%2FUsers%2FSI30%2FCoding%2FDB%2Fsigp_belooriente.sql"
            ),
            "sigp_belooriente.sql"
        );
    }

    #[test]
    fn encoded_spaces_are_decoded_in_the_file_name() {
        assert_eq!(
            suggest_file_name("https://example.test/files/my%20report.pdf"),
            "my report.pdf"
        );
    }

    #[test]
    fn plus_signs_stay_literal_in_the_path() {
        assert_eq!(
            suggest_file_name("https://example.test/files/my+video+file+01.rar"),
            "my+video+file+01.rar"
        );
    }

    #[test]
    fn a_plus_in_a_path_is_not_a_space() {
        assert_eq!(
            suggest_file_name("http://127.0.0.1:8000/C++%20Primer.pdf"),
            "C++ Primer.pdf"
        );
    }

    #[test]
    fn encoded_backslashes_are_treated_as_separators() {
        assert_eq!(
            suggest_file_name("https://example.test/files/C:%5CUsers%5CSI30%5Cnotes.txt"),
            "notes.txt"
        );
    }

    #[test]
    fn short_urls_are_unchanged() {
        assert_eq!(shorten_url("https://a.test", 60), "https://a.test");
    }

    #[test]
    fn long_urls_keep_both_ends() {
        let shortened = shorten_url("https://example.test/very/long/path/image.png", 20);

        assert_eq!(shortened.chars().count(), 20);
        assert!(shortened.starts_with("https://"));
        assert!(shortened.ends_with(".png"));
        assert!(shortened.contains("..."));
    }

    #[test]
    fn bare_hosts_get_https() {
        assert_eq!(
            normalize_url("google.com"),
            Some("https://google.com".to_owned())
        );
        assert_eq!(
            normalize_url("  www.example.test/path  "),
            Some("https://www.example.test/path".to_owned())
        );
        assert_eq!(
            normalize_url("localhost:8080"),
            Some("http://localhost:8080".to_owned())
        );
    }

    #[test]
    fn absolute_urls_are_unchanged() {
        assert_eq!(
            normalize_url("https://example.test/a"),
            Some("https://example.test/a".to_owned())
        );
        assert_eq!(
            normalize_url("http://example.test/a"),
            Some("http://example.test/a".to_owned())
        );
    }

    #[test]
    fn missing_slashes_are_repaired() {
        assert_eq!(
            normalize_url("https:example.test"),
            Some("https://example.test".to_owned())
        );
    }

    #[test]
    fn non_web_schemes_are_kept() {
        assert_eq!(normalize_url("about:blank"), Some("about:blank".to_owned()));
    }

    #[test]
    fn unknown_absolute_schemes_are_kept() {
        assert_eq!(
            normalize_url("ftp://example.test/file.bin"),
            Some("ftp://example.test/file.bin".to_owned())
        );
        assert_eq!(
            normalize_url("ws://example.test/socket"),
            Some("ws://example.test/socket".to_owned())
        );
        assert_eq!(
            normalize_url("chrome://settings"),
            Some("chrome://settings".to_owned())
        );
    }

    #[test]
    fn empty_address_has_no_target() {
        assert_eq!(normalize_url("   "), None);
    }
}
