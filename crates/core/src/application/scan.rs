//! Image-link proposal rules for the embedded browser.

use url::Url;

/// One image URL proposed for download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLink {
    /// Full source URL.
    pub url: String,
    /// Suggested file name, always unique enough for the queue.
    pub file_name: String,
}

/// Turns image-element sources into proposals without requiring a file extension.
///
/// Browsers load many images from URLs whose path has no suffix, including
/// thumbnail hosts and content-delivery services. The webview only reports
/// `<img>` sources, so every HTTP(S) candidate is an image proposal.
pub fn propose_page_images(candidates: impl IntoIterator<Item = String>) -> Vec<ImageLink> {
    let mut links = Vec::new();
    for candidate in candidates {
        let Ok(url) = Url::parse(&candidate) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let link = ImageLink {
            url: url.to_string(),
            file_name: page_image_name(&url),
        };
        if !links.contains(&link) {
            links.push(link);
        }
    }
    links
}

/// Filters raw page URLs to image files and normalises their names.
pub fn propose_images(candidates: impl IntoIterator<Item = String>) -> Vec<ImageLink> {
    let mut links = Vec::new();
    for candidate in candidates {
        let Ok(url) = Url::parse(&candidate) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let Some(file_name) = image_file_name(&url) else {
            continue;
        };
        let link = ImageLink {
            url: url.to_string(),
            file_name,
        };
        if !links.contains(&link) {
            links.push(link);
        }
    }
    links
}

fn page_image_name(url: &Url) -> String {
    if let Some(name) = image_file_name(url) {
        return name;
    }
    let segment = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .map(str::trim)
        .filter(|segment| !segment.is_empty() && *segment != "images")
        .unwrap_or("image");
    format!("{segment}-{:08x}.img", stable_hash(url.as_str()))
}

fn stable_hash(value: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for byte in value.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

/// Returns true when the URL path carries a supported image extension.
pub fn is_image_url(value: &str) -> bool {
    Url::parse(value)
        .ok()
        .and_then(|url| image_file_name(&url))
        .is_some()
}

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
    for scheme in ["http://", "https://"] {
        if lower.starts_with(scheme) {
            return Some(trimmed.to_owned());
        }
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

fn is_local_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.starts_with("localhost:")
        || host.starts_with("127.")
        || host.starts_with("[::1]")
}

fn image_file_name(url: &Url) -> Option<String> {
    let segment = url.path_segments()?.next_back()?.trim();
    if segment.is_empty() {
        return None;
    }
    let extension = segment.rsplit_once('.')?.1.to_ascii_lowercase();
    let supported = matches!(
        extension.as_str(),
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "avif" | "ico"
    );
    supported.then(|| segment.to_owned())
}

/// Returns a safe file name suggested by the URL path.
pub fn suggest_file_name(value: &str) -> String {
    let Ok(url) = Url::parse(value) else {
        return "download".to_owned();
    };
    let segment = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or_default()
        .trim();
    if segment.is_empty() || segment == "." || segment == ".." {
        return "download".to_owned();
    }
    segment.to_owned()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn image_links_are_filtered_by_extension() {
        let links = propose_images(urls(&[
            "https://example.test/cat.PNG",
            "https://example.test/page.html",
            "ftp://example.test/dog.png",
        ]));

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].file_name, "cat.PNG");
        assert_eq!(links[0].url, "https://example.test/cat.PNG");
    }

    #[test]
    fn duplicate_links_are_removed() {
        let links = propose_images(urls(&[
            "https://example.test/a.jpg",
            "https://example.test/a.jpg",
        ]));

        assert_eq!(links.len(), 1);
    }

    #[test]
    fn query_string_does_not_hide_extension() {
        assert!(is_image_url("https://example.test/a.webp?size=large"));
    }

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
    fn page_images_are_accepted_without_an_extension() {
        let links = propose_page_images(urls(&[
            "https://encrypted-tbn0.gstatic.com/images?q=tbn:ANd9GcS7HEMFvBoqHvpOljkhb6Q-_dbZ1ojpu78_GYQwt1kEGQ&s=10",
        ]));

        assert_eq!(links.len(), 1);
        assert!(links[0].file_name.starts_with("image-"));
        assert!(links[0].file_name.ends_with(".img"));
    }

    #[test]
    fn page_image_names_are_unique_per_url() {
        let links = propose_page_images(urls(&[
            "https://encrypted-tbn0.gstatic.com/images?q=one",
            "https://encrypted-tbn0.gstatic.com/images?q=two",
        ]));

        assert_eq!(links.len(), 2);
        assert_ne!(links[0].file_name, links[1].file_name);
    }

    #[test]
    fn page_images_keep_real_file_names() {
        let links = propose_page_images(urls(&[
            "https://example.test/cat.PNG",
            "mailto:person@example.test",
        ]));

        assert_eq!(links.len(), 1);
        assert_eq!(links[0].file_name, "cat.PNG");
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
    fn empty_address_has_no_target() {
        assert_eq!(normalize_url("   "), None);
    }
}
