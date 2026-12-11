//! Blocking HTTP transport with range-based resume and cancellation.

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    IF_RANGE, LAST_MODIFIED, RANGE,
};
use reqwest::StatusCode;

use percent_encoding::percent_decode_str;

use crate::application::media::{content_type_extension, sniff_image_extension};
use crate::application::ports::{
    BandwidthLimiter, DownloadStorage, DownloadTransport, SourceMetadata, TransferOutcome,
    TransferRequest, TransportError,
};
use crate::domain::download::DownloadId;

const CHUNK_SIZE: usize = 256 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

/// Limits how often transfer progress is reported.
struct ProgressThrottle {
    interval: Duration,
    last: Option<Instant>,
}

impl ProgressThrottle {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
        }
    }

    fn ready(&mut self, now: Instant) -> bool {
        let elapsed = self
            .last
            .map(|last| now.duration_since(last))
            .unwrap_or(self.interval);
        if elapsed < self.interval {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// Reports a slice boundary at most once per interval.
///
/// Callers pass every written slice so a throttled transfer still publishes
/// progress during a large read buffer instead of only when the buffer ends.
fn report_slice_progress(
    throttle: &mut ProgressThrottle,
    now: Instant,
    offset: u64,
    total: Option<u64>,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) {
    if throttle.ready(now) {
        on_progress(offset, total);
    }
}

/// Detects an extension from the first chunk of a fresh response only.
///
/// Magic bytes are meaningful at the start of the file. Sniffing later chunks
/// of a resumed or multi-chunk transfer would let an inner block masquerade as
/// the file signature.
struct ExtensionSniffer {
    extension: Option<String>,
    fresh: bool,
}

impl ExtensionSniffer {
    fn new(extension: Option<String>, offset: u64) -> Self {
        Self {
            extension,
            fresh: offset == 0,
        }
    }

    fn observe(&mut self, chunk: &[u8]) {
        if !self.fresh {
            return;
        }
        self.fresh = false;
        if self.extension.is_none() {
            self.extension = sniff_image_extension(chunk).map(str::to_owned);
        }
    }

    fn into_extension(self) -> Option<String> {
        self.extension
    }
}

/// HTTP adapter using one resumable stream.
pub struct HttpTransport {
    client: reqwest::blocking::Client,
    storage: Arc<dyn DownloadStorage>,
}

impl HttpTransport {
    /// Creates the adapter with the storage used for partial files.
    pub fn new(storage: Arc<dyn DownloadStorage>) -> Result<Self, TransportError> {
        let client = reqwest::blocking::Client::builder()
            .build()
            .map_err(network_failure)?;
        Ok(Self { client, storage })
    }
}

impl DownloadTransport for HttpTransport {
    fn probe_metadata(&self, url: &str) -> Result<SourceMetadata, TransportError> {
        // Probe with the same method as the transfer. A server may answer HEAD
        // through a different redirect chain than GET, so a HEAD probe can
        // report the size of an error page instead of the file.
        let ranged = self
            .client
            .get(url)
            .header(RANGE, "bytes=0-0")
            .send()
            .map_err(network_failure)?;
        let ranged_metadata = metadata_from_headers(ranged.headers());
        match classify_probe(ranged.status(), ranged.headers()) {
            ProbeResponse::Size(size) => return Ok(ranged_metadata.with_size(Some(size))),
            ProbeResponse::Failed(status) => return Err(TransportError::HttpStatus(status)),
            ProbeResponse::Fallback => {}
        }

        // Servers that reject ranges still answer HEAD with the file size.
        let head = self.client.head(url).send().map_err(network_failure)?;
        let head_metadata = metadata_from_headers(head.headers());
        match classify_probe(head.status(), head.headers()) {
            ProbeResponse::Size(size) => Ok(head_metadata.with_size(Some(size))),
            ProbeResponse::Failed(status) => Err(TransportError::HttpStatus(status)),
            ProbeResponse::Fallback => Ok(head_metadata),
        }
    }

    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        // The range request resumes a partial file. The requested segment count is
        // recorded in configuration and reserved for the segmented implementation.
        let existing = self
            .storage
            .existing_len(&request.destination)
            .map_err(transport_storage)?;
        let validator = if existing > 0 {
            self.storage
                .resume_validator(&request.destination)
                .map_err(transport_storage)?
        } else {
            None
        };
        let mut builder = self.client.get(&request.url);
        if existing > 0 {
            builder = builder.header(RANGE, format!("bytes={existing}-"));
            if let Some(validator) = &validator {
                builder = builder.header(IF_RANGE, validator);
            }
        }
        let mut response = builder.send().map_err(network_failure)?;
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE && existing > 0 {
            let current_validator = validator_from_headers(response.headers());
            if validators_conflict(validator.as_deref(), current_validator.as_deref()) {
                self.storage
                    .reset(&request.destination)
                    .map_err(transport_storage)?;
                return Err(TransportError::Network(
                    "remote file changed since the partial download started".to_owned(),
                ));
            }
            if resume_is_complete(response.headers(), existing) {
                let destination = self
                    .storage
                    .finalize(&request.destination)
                    .map_err(transport_storage)?;
                return Ok(TransferOutcome {
                    downloaded: existing,
                    total: Some(existing),
                    extension: None,
                    destination,
                });
            }
            self.storage
                .reset(&request.destination)
                .map_err(transport_storage)?;
            return Err(TransportError::Network(
                "resume offset exceeds the remote file".to_owned(),
            ));
        }
        if !status.is_success() {
            return Err(TransportError::HttpStatus(status.as_u16()));
        }

        let resuming = existing > 0 && status == StatusCode::PARTIAL_CONTENT;
        let mut offset = if resuming {
            let start = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range_start);
            if start != Some(existing) {
                self.storage
                    .reset(&request.destination)
                    .map_err(transport_storage)?;
                return Err(TransportError::Network(
                    "resume response does not start at the requested offset".to_owned(),
                ));
            }
            existing
        } else {
            self.storage
                .reset(&request.destination)
                .map_err(transport_storage)?;
            0
        };

        let total = response_total(response.headers(), offset);
        let response_validator = validator_from_headers(response.headers());
        if resuming && validators_conflict(validator.as_deref(), response_validator.as_deref()) {
            self.storage
                .reset(&request.destination)
                .map_err(transport_storage)?;
            return Err(TransportError::Network(
                "remote file changed since the partial download started".to_owned(),
            ));
        }
        self.storage
            .save_resume_validator(&request.destination, response_validator.as_deref())
            .map_err(transport_storage)?;
        let header_extension = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_type_extension)
            .map(str::to_owned);
        let mut sniffer = ExtensionSniffer::new(header_extension, offset);
        let mut buffer = vec![0_u8; CHUNK_SIZE];
        let mut writer = self
            .storage
            .open_writer(&request.destination)
            .map_err(transport_storage)?;
        let mut throttle = ProgressThrottle::new(PROGRESS_INTERVAL);
        request.bandwidth.begin(&request.download_id);
        let _bandwidth =
            BandwidthGuard::new(request.bandwidth.clone(), request.download_id.clone());
        loop {
            if cancelled() {
                return Err(TransportError::Cancelled);
            }
            let read = response
                .read(&mut buffer)
                .map_err(|error| TransportError::Network(error.to_string()))?;
            if read == 0 {
                break;
            }
            sniffer.observe(&buffer[..read]);
            let mut written = 0;
            while written < read {
                let slice = transfer_slice(
                    request.bandwidth.share(&request.download_id),
                    read - written,
                );
                if !request
                    .bandwidth
                    .acquire(&request.download_id, slice as u64, cancelled)
                {
                    return Err(TransportError::Cancelled);
                }
                writer
                    .append(&buffer[written..written + slice])
                    .map_err(transport_storage)?;
                written += slice;
                offset += slice as u64;
                // Report here, not once per buffer: a throttled transfer takes
                // several seconds to empty a 256 KiB read, so checking after the
                // whole buffer would hide all progress for that period.
                report_slice_progress(&mut throttle, Instant::now(), offset, total, on_progress);
            }
        }
        writer.finish().map_err(transport_storage)?;
        on_progress(offset, total);
        if let Some(expected) = total {
            if offset != expected {
                return Err(TransportError::Network(format!(
                    "incomplete response body: received {offset} of {expected} bytes"
                )));
            }
        }
        if status.is_success() {
            let destination = self
                .storage
                .finalize(&request.destination)
                .map_err(transport_storage)?;
            Ok(TransferOutcome {
                downloaded: offset,
                total,
                extension: sniffer.into_extension(),
                destination,
            })
        } else {
            Err(TransportError::HttpStatus(status.as_u16()))
        }
    }
}

/// Ends bandwidth sharing when the transfer finishes, fails or is cancelled.
struct BandwidthGuard {
    limiter: Arc<dyn BandwidthLimiter>,
    download: DownloadId,
}

impl BandwidthGuard {
    fn new(limiter: Arc<dyn BandwidthLimiter>, download: DownloadId) -> Self {
        Self { limiter, download }
    }
}

impl Drop for BandwidthGuard {
    fn drop(&mut self) {
        self.limiter.end(&self.download);
    }
}

/// Caps one write slice so a slow share cannot hold a whole buffer read.
fn transfer_slice(share: u64, remaining: usize) -> usize {
    const MAX_SLICE: usize = 16 * 1024;
    if share == 0 {
        return remaining.min(MAX_SLICE);
    }
    remaining.min(MAX_SLICE).min(share as usize).max(1)
}

fn transport_storage(error: crate::application::ports::StorageError) -> TransportError {
    TransportError::Network(error.to_string())
}

/// Maps a request failure to a transport error without leaking the request URL.
///
/// `reqwest` embeds the full URL, query string included, in its error text.
/// Dropping the URL keeps credentials and tokens out of logs, UI and the
/// persisted download list.
fn network_failure(error: reqwest::Error) -> TransportError {
    TransportError::Network(error.without_url().to_string())
}

fn resume_is_complete(headers: &reqwest::header::HeaderMap, existing: u64) -> bool {
    existing > 0
        && headers
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range_total)
            == Some(existing)
}

/// Returns true when both responses carry validators and they disagree.
fn validators_conflict(previous: Option<&str>, current: Option<&str>) -> bool {
    matches!((previous, current), (Some(previous), Some(current)) if previous != current)
}

/// Selects a validator accepted by `If-Range`.
///
/// A weak ETag cannot be used for range validation, so `Last-Modified` is the
/// fallback when the strong form is unavailable.
fn validator_from_headers(headers: &reqwest::header::HeaderMap) -> Option<String> {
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

fn parse_content_range_start(value: &str) -> Option<u64> {
    let (_, range) = value.split_once(' ')?;
    let (start, _) = range.split_once('-')?;
    start.parse().ok()
}

fn response_total(headers: &reqwest::header::HeaderMap, offset: u64) -> Option<u64> {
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

fn parse_content_range_total(value: &str) -> Option<u64> {
    let (_, total) = value.rsplit_once('/')?;
    total.trim().parse().ok()
}

/// Reads the file name and content-type extension from response headers.
fn metadata_from_headers(headers: &reqwest::header::HeaderMap) -> SourceMetadata {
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
fn content_disposition_file_name(value: &str) -> Option<String> {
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

/// Outcome of reading the size headers of one probe response.
enum ProbeResponse {
    Size(u64),
    Fallback,
    Failed(u16),
}

fn classify_probe(status: StatusCode, headers: &reqwest::header::HeaderMap) -> ProbeResponse {
    if status.is_success() {
        return match response_total(headers, 0) {
            Some(size) => ProbeResponse::Size(size),
            None => ProbeResponse::Fallback,
        };
    }
    if matches!(
        status,
        StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_IMPLEMENTED
            | StatusCode::RANGE_NOT_SATISFIABLE
    ) {
        return ProbeResponse::Fallback;
    }
    ProbeResponse::Failed(status.as_u16())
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
    fn network_failure_omits_the_url_and_secrets() {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client");
        // Port 0 has no listener, so the request fails before any transfer.
        let error = client
            .get("http://127.0.0.1:0/f.bin?token=SECRET123")
            .send()
            .expect_err("connection must fail");

        let text = network_failure(error).to_string();

        assert!(!text.contains("SECRET123"));
        assert!(!text.contains("/f.bin"));
    }

    #[test]
    fn sniffer_uses_magic_bytes_from_the_first_chunk() {
        let mut sniffer = ExtensionSniffer::new(None, 0);

        sniffer.observe(&[0xFF, 0xD8, 0xFF, 0xE0]);

        assert_eq!(sniffer.into_extension(), Some("jpg".to_owned()));
    }

    #[test]
    fn sniffer_ignores_magic_bytes_from_later_chunks() {
        let mut sniffer = ExtensionSniffer::new(None, 0);

        sniffer.observe(b"random first block");
        sniffer.observe(b"BMrest of a bitmap header");

        assert_eq!(sniffer.into_extension(), None);
    }

    #[test]
    fn sniffer_never_sniffs_a_resumed_response() {
        let mut sniffer = ExtensionSniffer::new(None, 4096);

        sniffer.observe(&[0xFF, 0xD8, 0xFF, 0xE0]);

        assert_eq!(sniffer.into_extension(), None);
    }

    #[test]
    fn sniffer_keeps_an_extension_from_the_content_type() {
        let mut sniffer = ExtensionSniffer::new(Some("txt".to_owned()), 0);

        sniffer.observe(b"BMrest of a bitmap header");

        assert_eq!(sniffer.into_extension(), Some("txt".to_owned()));
    }

    #[test]
    fn progress_throttle_limits_reports_to_the_interval() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(Duration::from_millis(100));

        assert!(throttle.ready(start));
        assert!(!throttle.ready(start + Duration::from_millis(50)));
        assert!(throttle.ready(start + Duration::from_millis(100)));
    }

    #[test]
    fn slice_progress_is_reported_within_a_long_throttled_read() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(Duration::from_secs(1));
        let mut reports = Vec::new();
        let mut report = |offset: u64, total: Option<u64>| reports.push((offset, total));

        // One 256 KiB buffer, written as sixteen 16 KiB slices over eight
        // seconds. Waiting for the buffer boundary would report nothing at all.
        for slice in 1..=16_u64 {
            let offset = slice * 16 * 1024;
            let now = start + Duration::from_millis(slice * 500);
            report_slice_progress(&mut throttle, now, offset, Some(256 * 1024), &mut report);
        }

        assert_eq!(reports.len(), 8);
        assert_eq!(reports.first(), Some(&(16 * 1024, Some(256 * 1024))));
        assert_eq!(reports.last(), Some(&(15 * 16 * 1024, Some(256 * 1024))));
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
    fn probe_reads_content_length_from_a_head_response() {
        let headers = headers(&[("content-length", "1024")]);

        assert!(matches!(
            classify_probe(StatusCode::OK, &headers),
            ProbeResponse::Size(1024)
        ));
    }

    #[test]
    fn probe_reads_the_total_from_a_range_response() {
        let headers = headers(&[("content-range", "bytes 0-0/2048")]);

        assert!(matches!(
            classify_probe(StatusCode::PARTIAL_CONTENT, &headers),
            ProbeResponse::Size(2048)
        ));
    }

    #[test]
    fn probe_falls_back_when_the_server_rejects_the_range_request() {
        assert!(matches!(
            classify_probe(StatusCode::METHOD_NOT_ALLOWED, &headers(&[])),
            ProbeResponse::Fallback
        ));
        assert!(matches!(
            classify_probe(StatusCode::NOT_IMPLEMENTED, &headers(&[])),
            ProbeResponse::Fallback
        ));
        assert!(matches!(
            classify_probe(StatusCode::RANGE_NOT_SATISFIABLE, &headers(&[])),
            ProbeResponse::Fallback
        ));
    }

    #[test]
    fn probe_falls_back_when_no_size_header_exists() {
        assert!(matches!(
            classify_probe(StatusCode::OK, &headers(&[])),
            ProbeResponse::Fallback
        ));
    }

    #[test]
    fn probe_reports_other_failures() {
        assert!(matches!(
            classify_probe(StatusCode::FORBIDDEN, &headers(&[])),
            ProbeResponse::Failed(403)
        ));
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

    #[test]
    fn probe_size_is_replaced_by_metadata_size() {
        let metadata = SourceMetadata {
            size_bytes: Some(1),
            ..SourceMetadata::default()
        };

        assert_eq!(metadata.with_size(Some(2048)).size_bytes, Some(2048));
    }

    #[test]
    fn probe_prefers_the_range_response_over_a_head_error_page() {
        use std::sync::atomic::Ordering;

        use crate::infrastructure::storage::FsStorage;

        let (url, stop, server) = probe_server();
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");

        let metadata = transport.probe_metadata(&url).expect("probe");

        stop.store(true, Ordering::SeqCst);
        server.join().expect("server");
        // The HEAD branch answers with a small HTML page, like the Zorin
        // mirror. Only the ranged GET reports the real file size.
        assert_eq!(metadata.size_bytes, Some(4_227_858_432));
    }

    /// Serves one small HEAD page and a one-byte range of a large file.
    fn probe_server() -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        const HEAD_PAGE: &str = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/html\r\n",
            "Content-Length: 7177\r\n",
            "Connection: close\r\n\r\n"
        );
        const RANGE: &str = concat!(
            "HTTP/1.1 206 Partial Content\r\n",
            "Content-Type: application/x-iso9660-image\r\n",
            "Content-Range: bytes 0-0/4227858432\r\n",
            "Content-Length: 1\r\n",
            "Connection: close\r\n\r\n",
            "X"
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!(
            "http://{}/Zorin-OS-18.2-Core-64-bit.iso",
            listener.local_addr().expect("address")
        );
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            while !flag.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    Err(_) => return,
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut request = String::new();
                reader.read_line(&mut request).expect("request line");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).expect("header") == 0 || line == "\r\n" {
                        break;
                    }
                }
                let response = if request.starts_with("HEAD ") {
                    HEAD_PAGE
                } else {
                    RANGE
                };
                stream.write_all(response.as_bytes()).expect("response");
            }
        });
        (url, stop, server)
    }
}
