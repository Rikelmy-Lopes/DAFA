//! Segment math, verification and error utilities.

use std::path::Path;

use crate::application::ports::TransportError;
use crate::infrastructure::segment_progress::SegmentProgress;

/// Splits `total_size` bytes into at most `segment_count` inclusive ranges.
///
/// Every byte of the file belongs to exactly one range, so the parts can be
/// written straight into one preallocated file with no merge step.
pub(super) fn segment_ranges(total_size: u64, segment_count: usize) -> Vec<(u64, u64)> {
    if total_size == 0 || segment_count == 0 {
        return vec![(0, 0)];
    }
    let segment_count = (segment_count as u64).min(total_size);
    let segment_size = total_size.div_ceil(segment_count);
    let mut ranges = Vec::new();
    let mut start = 0;
    for index in 0..segment_count {
        let end = ((index + 1) * segment_size).min(total_size) - 1;
        ranges.push((start, end));
        start = end + 1;
    }
    ranges
}

/// Returns the number of bytes in an inclusive range, or zero when it is empty.
pub(super) fn segment_len(start: u64, end: u64) -> u64 {
    if end < start {
        return 0;
    }
    end - start + 1
}

/// Caps one response read so it never crosses the end of this segment.
pub(super) fn segment_read_limit(position: u64, segment_end: u64, buffer_len: usize) -> usize {
    let owed = (segment_end + 1).saturating_sub(position);
    owed.min(buffer_len as u64) as usize
}

/// Caps one write slice so a slow share cannot hold a whole buffer read.
pub(super) fn transfer_slice(share: u64, remaining: usize) -> usize {
    const MAX_SLICE: usize = 16 * 1024;
    if share == 0 {
        return remaining.min(MAX_SLICE);
    }
    remaining.min(MAX_SLICE).min(share as usize).max(1)
}

/// Rejects a result set unless every segment reported and reached its size.
pub(super) fn verify_segments(
    progress: &SegmentProgress,
    completed: &[bool],
    expected: &[u64],
) -> Result<(), TransportError> {
    for (index, expected_size) in expected.iter().enumerate() {
        if !completed.get(index).copied().unwrap_or(false) {
            return Err(TransportError::Network(format!(
                "segment {index} did not report a result"
            )));
        }
        let downloaded = progress.segment_downloaded(index);
        if downloaded != *expected_size {
            return Err(TransportError::Network(format!(
                "segment {index} is incomplete: {downloaded} of {expected_size} bytes"
            )));
        }
    }
    let total_downloaded = progress.total_downloaded();
    if total_downloaded != progress.total_size {
        return Err(TransportError::Network(format!(
            "incomplete download: {total_downloaded} of {} bytes",
            progress.total_size
        )));
    }
    Ok(())
}

/// Persists the segment manifest, surfacing a failed write instead of ignoring it.
pub(super) fn save_progress(progress: &SegmentProgress, path: &Path) -> Result<(), TransportError> {
    progress.save(path).map_err(TransportError::from)
}

/// Names one segment in a message: index, requested range and progress.
pub(super) fn describe_segment(
    segment_index: usize,
    range: &str,
    downloaded: u64,
    segment_size: u64,
) -> String {
    format!("segment {segment_index} for {range} ({downloaded} of {segment_size} bytes)")
}

/// Describes a request failure with its kind and cause chain, without the URL.
///
/// `Display` for `reqwest::Error` embeds the URL, which can carry credentials, so
/// the chain is walked from the source instead. The chain is what names a real
/// cause: a DNS failure, a refused connection or a reset mid-body.
pub(super) fn describe_request_failure(error: &reqwest::Error) -> String {
    let mut detail = error_kind(error).to_owned();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !detail.contains(&text) {
            detail.push_str(": ");
            detail.push_str(&text);
        }
        source = cause.source();
    }
    detail
}

/// Names the phase of a transfer a `reqwest` failure belongs to.
pub(super) fn error_kind(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connection failed"
    } else if error.is_body() {
        "response body failed"
    } else if error.is_decode() {
        "response decode failed"
    } else if error.is_redirect() {
        "redirect failed"
    } else if error.is_request() {
        "request failed"
    } else if error.is_status() {
        "status error"
    } else {
        "request failed"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::fallback;
    use crate::infrastructure::http_headers;
    use std::net::TcpListener;

    #[test]
    fn segment_ranges_cover_the_file_without_gaps_or_overlap() {
        let ranges = segment_ranges(1000, 4);

        assert_eq!(ranges, vec![(0, 249), (250, 499), (500, 749), (750, 999)]);
        // Every byte exactly once.
        let mut covered = 0_u64;
        for (start, end) in &ranges {
            assert_eq!(*start, covered);
            covered = end + 1;
        }
        assert_eq!(covered, 1000);
    }

    #[test]
    fn segment_ranges_clamp_more_parts_than_bytes() {
        let ranges = segment_ranges(3, 10);

        assert_eq!(ranges, vec![(0, 0), (1, 1), (2, 2)]);
    }

    #[test]
    fn segment_ranges_handle_an_empty_file() {
        assert_eq!(segment_ranges(0, 4), vec![(0, 0)]);
    }

    #[test]
    fn segment_len_handles_degenerate_and_normal_ranges() {
        assert_eq!(segment_len(10, 9), 0);
        assert_eq!(segment_len(0, 0), 1);
        assert_eq!(segment_len(0, 9), 10);
    }

    #[test]
    fn verify_segments_rejects_a_segment_without_a_result() {
        let mut progress = SegmentProgress::new(20, 2);
        progress.update_segment(0, 10);
        progress.update_segment(1, 10);

        let result = verify_segments(&progress, &[true], &[10, 10]);

        assert!(result.is_err());
    }

    #[test]
    fn verify_segments_rejects_a_segment_short_of_its_size() {
        let mut progress = SegmentProgress::new(20, 2);
        progress.update_segment(0, 10);
        progress.update_segment(1, 4);

        let result = verify_segments(&progress, &[true, true], &[10, 10]);

        assert!(result.is_err());
    }

    #[test]
    fn verify_segments_accepts_a_complete_download() {
        let mut progress = SegmentProgress::new(20, 2);
        progress.update_segment(0, 10);
        progress.update_segment(1, 10);

        let result = verify_segments(&progress, &[true, true], &[10, 10]);

        assert!(result.is_ok());
    }

    #[test]
    fn parallel_mode_requires_ranges_a_size_and_multiple_parts() {
        assert!(fallback::should_use_parallel(
            Some(2 * 1024 * 1024),
            true,
            4
        ));
        assert!(!fallback::should_use_parallel(
            Some(2 * 1024 * 1024),
            false,
            4
        ));
        assert!(!fallback::should_use_parallel(None, true, 4));
        assert!(!fallback::should_use_parallel(
            Some(2 * 1024 * 1024),
            true,
            1
        ));
        assert!(!fallback::should_use_parallel(Some(1024), true, 4));
    }

    #[test]
    fn fallback_runs_only_when_the_server_cannot_serve_ranges() {
        assert!(fallback::fallback_is_safe(&TransportError::RangeIgnored));
        assert!(fallback::fallback_is_safe(&TransportError::RangeMismatch));
        assert!(fallback::fallback_is_safe(&TransportError::HttpStatus(403)));
        assert!(fallback::fallback_is_safe(&TransportError::HttpStatus(416)));
        assert!(!fallback::fallback_is_safe(&TransportError::HttpStatus(
            500
        )));
        // A rate limit asks for a slower pace, not for a different strategy:
        // resetting the parts would send the same burst over one stream.
        assert!(!fallback::fallback_is_safe(&TransportError::HttpStatus(
            429
        )));
        assert!(!fallback::fallback_is_safe(&TransportError::HttpStatus(
            408
        )));
        assert!(!fallback::fallback_is_safe(&TransportError::RateLimited));
        assert!(!fallback::fallback_is_safe(&TransportError::Network(
            "connection reset".to_owned()
        )));
        assert!(!fallback::fallback_is_safe(&TransportError::Cancelled));
    }

    #[test]
    fn segment_read_limit_never_crosses_the_segment_end() {
        assert_eq!(segment_read_limit(0, 9, 256), 10);
        assert_eq!(segment_read_limit(5, 9, 256), 5);
        assert_eq!(segment_read_limit(9, 9, 256), 1);
        assert_eq!(segment_read_limit(10, 9, 256), 0);
        assert_eq!(segment_read_limit(0, 99, 16), 16);
    }

    #[test]
    fn content_range_bounds_parses_a_partial_response() {
        assert_eq!(
            http_headers::parse_content_range_bounds("bytes 10-19/60"),
            Some((10, 19))
        );
        assert_eq!(http_headers::parse_content_range_bounds("bytes */60"), None);
    }

    #[test]
    fn save_progress_reports_a_failed_write() {
        let directory = tempfile::tempdir().expect("tempdir");
        let blocked_parent = directory.path().join("blocked");
        std::fs::write(&blocked_parent, b"not a directory").expect("write file");
        let path = blocked_parent.join("progress.json");
        let progress = SegmentProgress::new(100, 2);

        assert!(save_progress(&progress, &path).is_err());
    }

    #[test]
    fn a_segment_is_named_with_its_range_and_progress() {
        assert_eq!(
            describe_segment(3, "bytes=300-399", 40, 100),
            "segment 3 for bytes=300-399 (40 of 100 bytes)"
        );
    }

    #[test]
    fn a_failed_request_names_its_cause_without_the_url() {
        let runtime = test_runtime();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        // Nothing listens on the port once it is closed, so the connection is
        // refused immediately instead of waiting for a reply.
        drop(listener);
        let url = format!("http://{address}/file.bin");

        let detail = runtime.block_on(async {
            let error = reqwest::Client::new()
                .get(&url)
                .send()
                .await
                .expect_err("the port is closed");
            describe_request_failure(&error)
        });

        assert!(detail.starts_with("connection failed"), "{detail}");
        assert!(!detail.contains("http://"), "the URL leaked: {detail}");
        assert!(
            !detail.contains(&address.to_string()),
            "the address leaked: {detail}"
        );
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[allow(dead_code)]
    fn headers(entries: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut map = reqwest::header::HeaderMap::new();
        for (name, value) in entries {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).expect("name"),
                reqwest::header::HeaderValue::from_str(value).expect("value"),
            );
        }
        map
    }
}
