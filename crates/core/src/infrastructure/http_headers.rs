//! Shared HTTP header parsing utilities.

use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    LAST_MODIFIED,
};

use crate::application::media::content_type_extension;
use crate::application::ports::SourceMetadata;

use percent_encoding::percent_decode_str;

/// Reads the file name and content-type extension from response headers.
pub(super) fn metadata_from_headers(headers: &reqwest::header::HeaderMap) -> SourceMetadata {
    SourceMetadata {
        size_bytes: None,
        file_name: headers
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(content_disposition_file_name),
        extension: headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_type_extension)
            .map(str::to_owned),
    }
}

/// Extracts a file name from a `Content-Disposition` header value.
///
/// The RFC 5987 `filename*` form wins over plain `filename`, which keeps
/// non-ASCII names intact through percent decoding. A `+` is a literal
/// character here: neither form is form encoding.
pub(super) fn content_disposition_file_name(value: &str) -> Option<String> {
    let mut plain = None;
    let mut encoded = None;
    for parameter in value.split(';').skip(1) {
        let Some((name, raw)) = parameter.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let raw = raw.trim();
        match name.as_str() {
            "filename*" => {
                let encoded_value = raw
                    .split_once("''")
                    .map(|(_, encoded)| encoded)
                    .unwrap_or(raw);
                let decoded = percent_decode_str(encoded_value).decode_utf8_lossy();
                encoded = Some(decoded.trim_matches('"').to_owned());
            }
            "filename" => {
                plain = Some(raw.trim_matches('"').to_owned());
            }
            _ => {}
        }
    }
    encoded
        .or(plain)
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.trim().to_owned())
}

/// Try to extract hash from Content-SHA256 or similar headers
pub(super) fn extract_hash(headers: &reqwest::header::HeaderMap) -> Option<String> {
    // Try to extract hash from Content-SHA256 or similar headers
    headers
        .get("content-sha256")
        .or_else(|| headers.get("x-content-sha256"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Parses the served bounds from a `Content-Range: bytes <start>-<end>/<total>`.
pub(super) fn parse_content_range_bounds(value: &str) -> Option<(u64, u64)> {
    let (unit, range) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (start, rest) = range.split_once('-')?;
    let (end, _) = rest.split_once('/')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

/// Returns the total file size from a `Content-Range` header value.
pub(super) fn parse_content_range_total(value: &str) -> Option<u64> {
    let (_, total) = value.rsplit_once('/')?;
    total.trim().parse().ok()
}

/// Returns the start byte from a `Content-Range` header value.
pub(super) fn parse_content_range_start(value: &str) -> Option<u64> {
    parse_content_range_bounds(value).map(|(start, _)| start)
}

/// Computes the total response size from headers.
pub(super) fn response_total(headers: &reqwest::header::HeaderMap, offset: u64) -> Option<u64> {
    if let Some(value) = headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range_total)
    {
        return Some(value);
    }
    let length = headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())?;
    let ranges = headers
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("bytes"))
        .unwrap_or(false);
    Some(if ranges { length + offset } else { length })
}

/// Selects a validator accepted by `If-Range`.
///
/// A weak ETag cannot be used for range validation, so `Last-Modified` is the
/// fallback when the strong form is unavailable.
pub(super) fn validator_from_headers(headers: &reqwest::header::HeaderMap) -> Option<String> {
    if let Some(etag) = headers.get(ETAG).and_then(|value| value.to_str().ok()) {
        if !etag.trim_start().starts_with("W/") && !etag.trim().is_empty() {
            return Some(etag.to_owned());
        }
    }
    headers
        .get(LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .filter(|value| !value.trim().is_empty())
}

/// Returns true when a resume response indicates the partial file is already complete.
pub(super) fn resume_is_complete(headers: &reqwest::header::HeaderMap, existing: u64) -> bool {
    existing > 0
        && headers
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range_total)
            == Some(existing)
}

/// Returns true when both responses carry validators and they disagree.
pub(super) fn validators_conflict(previous: Option<&str>, current: Option<&str>) -> bool {
    matches!((previous, current), (Some(previous), Some(current)) if previous != current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_total_is_parsed() {
        assert_eq!(parse_content_range_total("bytes 0-99/1000"), Some(1000));
    }

    #[test]
    fn malformed_content_range_is_ignored() {
        assert_eq!(parse_content_range_total("bytes 0-99/*"), None);
    }

    #[test]
    fn resume_is_complete_when_the_partial_file_matches_the_total() {
        let headers = headers(&[("content-range", "bytes */1000")]);

        assert!(resume_is_complete(&headers, 1000));
    }

    #[test]
    fn resume_is_not_complete_when_the_partial_file_has_a_different_size() {
        let range = headers(&[("content-range", "bytes */1000")]);

        assert!(!resume_is_complete(&range, 999));
        assert!(!resume_is_complete(&range, 1001));
        assert!(!resume_is_complete(&headers(&[]), 1000));
    }

    #[test]
    fn content_range_start_is_parsed() {
        assert_eq!(parse_content_range_start("bytes 400-999/1000"), Some(400));
    }

    #[test]
    fn an_unsatisfied_content_range_has_no_start() {
        assert_eq!(parse_content_range_start("bytes */1000"), None);
    }

    #[test]
    fn validator_prefers_a_strong_etag() {
        let headers = headers(&[
            ("etag", "\"abc\""),
            ("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ]);

        assert_eq!(validator_from_headers(&headers), Some("\"abc\"".to_owned()));
    }

    #[test]
    fn validator_uses_last_modified_for_a_weak_etag() {
        let headers = headers(&[
            ("etag", "W/\"abc\""),
            ("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ]);

        assert_eq!(
            validator_from_headers(&headers),
            Some("Wed, 21 Oct 2015 07:28:00 GMT".to_owned())
        );
    }

    #[test]
    fn validator_ignores_a_weak_etag_without_last_modified() {
        let headers = headers(&[("etag", "W/\"abc\"")]);

        assert_eq!(validator_from_headers(&headers), None);
    }

    #[test]
    fn differing_validators_conflict() {
        assert!(validators_conflict(Some("\"a\""), Some("\"b\"")));
        assert!(!validators_conflict(Some("\"a\""), Some("\"a\"")));
        assert!(!validators_conflict(None, Some("\"b\"")));
        assert!(!validators_conflict(Some("\"a\""), None));
    }

    #[test]
    fn content_range_total_wins_over_content_length() {
        let headers = headers(&[
            ("content-range", "bytes 100-199/1000"),
            ("content-length", "100"),
        ]);

        assert_eq!(response_total(&headers, 100), Some(1000));
    }

    #[test]
    fn content_length_with_accept_ranges_adds_the_offset() {
        let headers = headers(&[("content-length", "900"), ("accept-ranges", "bytes")]);

        assert_eq!(response_total(&headers, 100), Some(1000));
    }

    #[test]
    fn content_length_without_accept_ranges_ignores_the_offset() {
        let headers = headers(&[("content-length", "900")]);

        assert_eq!(response_total(&headers, 100), Some(900));
    }

    #[test]
    fn missing_size_headers_have_no_total() {
        assert_eq!(response_total(&headers(&[]), 0), None);
    }

    #[test]
    fn metadata_reads_a_quoted_disposition_file_name() {
        let headers = headers(&[(
            "content-disposition",
            "attachment; filename=\"archive.rar\"",
        )]);

        assert_eq!(
            metadata_from_headers(&headers).file_name,
            Some("archive.rar".to_owned())
        );
    }

    #[test]
    fn metadata_prefers_the_encoded_disposition_file_name() {
        let headers = headers(&[(
            "content-disposition",
            "attachment; filename=\"fallback.txt\"; filename*=UTF-8''my%20report.pdf",
        )]);

        assert_eq!(
            metadata_from_headers(&headers).file_name,
            Some("my report.pdf".to_owned())
        );
    }

    #[test]
    fn metadata_keeps_plus_signs_in_the_file_name() {
        let headers = headers(&[(
            "content-disposition",
            "attachment; filename=\"my+video+file+01.rar\"",
        )]);

        assert_eq!(
            metadata_from_headers(&headers).file_name,
            Some("my+video+file+01.rar".to_owned())
        );
    }

    #[test]
    fn metadata_keeps_plus_signs_encoded_in_the_filename_star() {
        let headers = headers(&[(
            "content-disposition",
            "attachment; filename*=UTF-8''C%2B%2B.pdf",
        )]);

        assert_eq!(
            metadata_from_headers(&headers).file_name,
            Some("C++.pdf".to_owned())
        );
    }

    #[test]
    fn metadata_reads_the_content_type_extension() {
        let headers = headers(&[("content-type", "application/pdf")]);

        assert_eq!(
            metadata_from_headers(&headers).extension,
            Some("pdf".to_owned())
        );
    }

    #[test]
    fn metadata_without_disposition_has_no_file_name() {
        let headers = headers(&[("content-type", "image/png")]);

        assert_eq!(metadata_from_headers(&headers).file_name, None);
    }

    fn headers(entries: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in entries {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                reqwest::header::HeaderValue::from_str(value).expect("header value"),
            );
        }
        map
    }
}
