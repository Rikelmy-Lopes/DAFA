//! Blocking HTTP transport with range-based resume and cancellation.

use std::io::Read;
use std::path::Path;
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
    BandwidthLimiter, DownloadStorage, DownloadTransport, PartialLayout, SourceMetadata,
    TransferOutcome, TransferRequest, TransportError,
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

    /// Reads the partial size and validator that a resume must match.
    fn resolve_resume(&self, destination: &Path) -> Result<Resume, TransportError> {
        let existing = self
            .storage
            .existing_len(destination)
            .map_err(transport_storage)?;
        let validator = if existing > 0 {
            self.storage
                .resume_validator(destination)
                .map_err(transport_storage)?
        } else {
            None
        };
        Ok(Resume {
            existing,
            validator,
        })
    }

    /// Builds the request, adding the range and validator for a partial file.
    fn build_resume_request(
        &self,
        request: &TransferRequest,
        resume: &Resume,
    ) -> reqwest::blocking::RequestBuilder {
        // The range request resumes a partial file. The requested segment count is
        // recorded in configuration and reserved for the segmented implementation.
        let mut builder = self.client.get(&request.url);
        if resume.existing > 0 {
            builder = builder.header(RANGE, format!("bytes={}-", resume.existing));
            if let Some(validator) = &resume.validator {
                builder = builder.header(IF_RANGE, validator);
            }
        }
        builder
    }

    /// Checks the response status and range against the saved resume state.
    fn validate_response(
        &self,
        request: &TransferRequest,
        response: reqwest::blocking::Response,
        resume: &Resume,
    ) -> Result<Validated, TransportError> {
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE && resume.existing > 0 {
            let current_validator = validator_from_headers(response.headers());
            if validators_conflict(resume.validator.as_deref(), current_validator.as_deref()) {
                self.storage
                    .reset(&request.destination)
                    .map_err(transport_storage)?;
                return Err(TransportError::Network(
                    "remote file changed since the partial download started".to_owned(),
                ));
            }
            if resume_is_complete(response.headers(), resume.existing) {
                let outcome = self.publish_completed_file(
                    request,
                    resume.existing,
                    Some(resume.existing),
                    None,
                )?;
                return Ok(Validated::Complete(outcome));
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

        let offset = self.resolve_resume_offset(request, status, response.headers(), resume)?;
        let total = response_total(response.headers(), offset);
        let response_validator = validator_from_headers(response.headers());
        if resume.existing > 0
            && status == StatusCode::PARTIAL_CONTENT
            && validators_conflict(resume.validator.as_deref(), response_validator.as_deref())
        {
            self.storage
                .reset(&request.destination)
                .map_err(transport_storage)?;
            return Err(TransportError::Network(
                "remote file changed since the partial download started".to_owned(),
            ));
        }
        let header_extension = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_type_extension)
            .map(str::to_owned);

        Ok(Validated::Stream(ValidatedResponse {
            response,
            status,
            offset,
            total,
            validator: response_validator,
            header_extension,
        }))
    }

    /// Returns the offset the body starts at, resetting a stale partial file.
    fn resolve_resume_offset(
        &self,
        request: &TransferRequest,
        status: StatusCode,
        headers: &reqwest::header::HeaderMap,
        resume: &Resume,
    ) -> Result<u64, TransportError> {
        if resume.existing > 0 && status == StatusCode::PARTIAL_CONTENT {
            let start = headers
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range_start);
            if start != Some(resume.existing) {
                self.storage
                    .reset(&request.destination)
                    .map_err(transport_storage)?;
                return Err(TransportError::Network(
                    "resume response does not start at the requested offset".to_owned(),
                ));
            }
            Ok(resume.existing)
        } else {
            self.storage
                .reset(&request.destination)
                .map_err(transport_storage)?;
            Ok(0)
        }
    }

    /// Saves the validator the next resume must match.
    fn persist_response_validator(
        &self,
        destination: &Path,
        validator: Option<&str>,
    ) -> Result<(), TransportError> {
        self.storage
            .save_resume_validator(destination, validator)
            .map_err(transport_storage)
    }

    /// Streams the body into the partial file and publishes it when complete.
    fn stream_body(
        &self,
        request: &TransferRequest,
        validated: ValidatedResponse,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        let ValidatedResponse {
            mut response,
            status,
            offset: start,
            total,
            header_extension,
            ..
        } = validated;
        let mut offset = start;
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
            self.publish_completed_file(request, offset, total, sniffer.into_extension())
        } else {
            Err(TransportError::HttpStatus(status.as_u16()))
        }
    }

    /// Publishes the partial file and returns the transfer summary.
    fn publish_completed_file(
        &self,
        request: &TransferRequest,
        downloaded: u64,
        total: Option<u64>,
        extension: Option<String>,
    ) -> Result<TransferOutcome, TransportError> {
        let destination = self
            .storage
            .finalize(&request.destination, PartialLayout::Append)
            .map_err(transport_storage)?;
        Ok(TransferOutcome {
            downloaded,
            total,
            extension,
            destination,
        })
    }
}

/// Bytes on disk for a partial file and the validator describing them.
struct Resume {
    existing: u64,
    validator: Option<String>,
}

/// A response accepted for streaming, including the offset and total it reports.
struct ValidatedResponse {
    response: reqwest::blocking::Response,
    status: StatusCode,
    offset: u64,
    total: Option<u64>,
    validator: Option<String>,
    header_extension: Option<String>,
}

/// Outcome of validating a response before its body is streamed.
enum Validated {
    /// The body can be appended to the partial file.
    Stream(ValidatedResponse),
    /// The partial file already holds the whole remote file.
    Complete(TransferOutcome),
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
        let resume = self.resolve_resume(&request.destination)?;
        let response = self
            .build_resume_request(request, &resume)
            .send()
            .map_err(network_failure)?;
        let validated = match self.validate_response(request, response, &resume)? {
            Validated::Complete(outcome) => return Ok(outcome),
            Validated::Stream(validated) => validated,
        };
        self.persist_response_validator(&request.destination, validated.validator.as_deref())?;
        self.stream_body(request, validated, on_progress, cancelled)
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
    use crate::FsStorage;
    use std::sync::Mutex;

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

    #[test]
    fn response_validator_is_saved_for_the_next_resume() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("save-validator.bin");
        seed_partial(&destination, &[0_u8; 4096], Some("\"old\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");

        transport
            .persist_response_validator(&destination, Some("\"abc\""))
            .expect("validator");

        assert_eq!(
            transport
                .resolve_resume(&destination)
                .expect("resume")
                .validator
                .as_deref(),
            Some("\"abc\"")
        );
    }

    #[test]
    fn response_validator_can_be_cleared() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("clear-validator.bin");
        seed_partial(&destination, &[0_u8; 4096], Some("\"old\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");

        transport
            .persist_response_validator(&destination, None)
            .expect("validator");

        let resume = transport.resolve_resume(&destination).expect("resume");
        assert_eq!(resume.existing, 4096);
        assert_eq!(resume.validator, None);
    }

    #[test]
    fn completed_file_is_published_with_the_summary() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("published.bin");
        seed_partial(&destination, &[0_u8; 128], None);
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request("https://example.test/file.bin", &destination);

        let outcome = transport
            .publish_completed_file(&request, 128, Some(128), Some("bin".to_owned()))
            .expect("publish");

        assert_eq!(outcome.downloaded, 128);
        assert_eq!(outcome.total, Some(128));
        assert_eq!(outcome.extension.as_deref(), Some("bin"));
        assert_eq!(outcome.destination, destination);
        assert!(destination.exists());
    }

    #[test]
    fn resolve_resume_reads_the_partial_size_and_validator() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("resume-state.bin");
        seed_partial(&destination, &[0_u8; 4096], Some("\"old\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");

        let resume = transport.resolve_resume(&destination).expect("resume");

        assert_eq!(resume.existing, 4096);
        assert_eq!(resume.validator.as_deref(), Some("\"old\""));
    }

    #[test]
    fn partial_response_keeps_the_offset_and_validator() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("partial-match.bin");
        seed_partial(&destination, &[0_u8; 4096], Some("\"old\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request("https://example.test/file.bin", &destination);
        let resume = transport.resolve_resume(&destination).expect("resume");
        let headers = headers(&[("content-range", "bytes 4096-7999/8000")]);

        let offset = transport
            .resolve_resume_offset(&request, StatusCode::PARTIAL_CONTENT, &headers, &resume)
            .expect("offset");

        assert_eq!(offset, 4096);
        assert_eq!(
            transport
                .resolve_resume(&destination)
                .expect("resume")
                .validator
                .as_deref(),
            Some("\"old\"")
        );
    }

    #[test]
    fn partial_response_with_a_mismatched_start_resets_the_partial_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("partial-mismatch.bin");
        seed_partial(&destination, &[0_u8; 4096], Some("\"old\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request("https://example.test/file.bin", &destination);
        let resume = transport.resolve_resume(&destination).expect("resume");
        let headers = headers(&[("content-range", "bytes 0-3999/4000")]);

        let error = transport
            .resolve_resume_offset(&request, StatusCode::PARTIAL_CONTENT, &headers, &resume)
            .expect_err("offset");

        assert!(matches!(error, TransportError::Network(_)));
        assert_eq!(
            transport
                .resolve_resume(&destination)
                .expect("resume")
                .existing,
            0
        );
    }

    #[test]
    fn full_response_resets_the_partial_file_and_starts_at_zero() {
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("full-response.bin");
        seed_partial(&destination, &[0_u8; 4096], Some("\"old\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request("https://example.test/file.bin", &destination);
        let resume = transport.resolve_resume(&destination).expect("resume");
        let headers = headers(&[]);

        let offset = transport
            .resolve_resume_offset(&request, StatusCode::OK, &headers, &resume)
            .expect("offset");

        assert_eq!(offset, 0);
        assert_eq!(
            transport
                .resolve_resume(&destination)
                .expect("resume")
                .existing,
            0
        );
    }

    #[test]
    fn download_streams_a_fresh_body_and_publishes_it() {
        let (url, seen, server) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
            "/fresh.bin",
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("fresh.bin");
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&url, &destination);
        let mut progress = Vec::new();

        let outcome = transport
            .download(
                &request,
                &mut |offset, total| progress.push((offset, total)),
                &|| false,
            )
            .expect("download");

        assert_eq!(outcome.downloaded, 5);
        assert_eq!(outcome.total, Some(5));
        assert_eq!(std::fs::read(&destination).expect("file"), b"hello");
        assert!(matches!(progress.last(), Some((5, Some(5)))));
        let request = seen.lock().expect("seen").clone();
        assert!(request.to_ascii_lowercase().contains("get /fresh.bin"));
        assert!(!request.to_ascii_lowercase().contains("range:"));
        server.join().expect("server");
    }

    #[test]
    fn download_resumes_from_the_partial_file() {
        let (url, seen, server) = serve_once(
            "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes 5-9/10\r\nContent-Length: 5\r\nConnection: close\r\n\r\nworld",
            "/resume.bin",
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("resume.bin");
        seed_partial(&destination, b"hello", Some("\"v1\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&url, &destination);

        let outcome = transport
            .download(&request, &mut |_offset, _total| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, 10);
        assert_eq!(outcome.total, Some(10));
        assert_eq!(std::fs::read(&destination).expect("file"), b"helloworld");
        let request = seen.lock().expect("seen").clone();
        let lowered = request.to_ascii_lowercase();
        assert!(lowered.contains("range: bytes=5-"));
        assert!(lowered.contains("if-range: \"v1\""));
        server.join().expect("server");
    }

    #[test]
    fn download_publishes_a_complete_partial_on_416() {
        let (url, seen, server) = serve_once(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */10\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "/complete.bin",
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("complete.bin");
        seed_partial(&destination, b"0123456789", Some("\"v1\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&url, &destination);

        let outcome = transport
            .download(&request, &mut |_offset, _total| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, 10);
        assert_eq!(outcome.total, Some(10));
        assert_eq!(outcome.extension, None);
        assert_eq!(std::fs::read(&destination).expect("file"), b"0123456789");
        let request = seen.lock().expect("seen").clone();
        let lowered = request.to_ascii_lowercase();
        assert!(lowered.contains("range: bytes=10-"));
        assert!(lowered.contains("if-range: \"v1\""));
        server.join().expect("server");
    }

    #[test]
    fn download_resets_a_stale_partial_when_the_offset_exceeds_the_file() {
        let (url, _seen, server) = serve_once(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */20\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "/stale.bin",
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let destination = dir.path().join("stale.bin");
        seed_partial(&destination, b"0123456789", Some("\"v1\""));
        let transport = HttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&url, &destination);

        let error = transport
            .download(&request, &mut |_offset, _total| {}, &|| false)
            .expect_err("download");

        assert!(matches!(error, TransportError::Network(_)));
        assert_eq!(
            transport
                .resolve_resume(&destination)
                .expect("resume")
                .existing,
            0
        );
        server.join().expect("server");
    }

    fn serve_once(
        response: &'static str,
        path: &str,
    ) -> (String, Arc<Mutex<String>>, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}{}", listener.local_addr().expect("address"), path);
        let seen = Arc::new(Mutex::new(String::new()));
        let captured = Arc::clone(&seen);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut request = String::new();
            reader.read_line(&mut request).expect("request line");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).expect("header") == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            *captured.lock().expect("seen") = request;
            stream.write_all(response.as_bytes()).expect("response");
        });
        (url, seen, server)
    }

    fn seed_partial(destination: &Path, contents: &[u8], validator: Option<&str>) {
        let partial = FsStorage::partial_path(destination).expect("partial path");
        std::fs::write(partial, contents).expect("partial file");
        FsStorage
            .save_resume_validator(destination, validator)
            .expect("validator");
    }

    struct UnlimitedBandwidth;

    impl BandwidthLimiter for UnlimitedBandwidth {
        fn begin(&self, _: &DownloadId) {}
        fn end(&self, _: &DownloadId) {}
        fn share(&self, _: &DownloadId) -> u64 {
            0
        }
        fn acquire(&self, _: &DownloadId, _: u64, _: &dyn Fn() -> bool) -> bool {
            true
        }
        fn set_limit(&self, _: u64) {}
    }

    fn test_request(url: &str, destination: &Path) -> TransferRequest {
        TransferRequest {
            url: url.to_owned(),
            destination: destination.to_owned(),
            segment_count: 1,
            download_id: DownloadId::from_generated("transport-test"),
            bandwidth: Arc::new(UnlimitedBandwidth),
        }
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
                // The listener is nonblocking; accepted streams inherit that mode
                // and would fail the blocking reads below with WouldBlock.
                stream.set_nonblocking(false).expect("blocking");
                let connection = stream.try_clone().expect("clone");
                connection.set_nonblocking(false).expect("blocking");
                let mut reader = BufReader::new(connection);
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
