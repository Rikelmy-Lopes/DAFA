//! Single-stream fallback download implementation.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, IF_RANGE, RANGE};
use reqwest::StatusCode;

use crate::application::media::{content_type_extension, sniff_image_extension};
use crate::application::ports::{
    DownloadStorage, PartialLayout, TransferOutcome, TransferRequest, TransportError,
};
use crate::infrastructure::progress_throttle::{report_slice_progress, ProgressThrottle};
use crate::infrastructure::segment_progress::SegmentProgress;

use super::bandwidth::{acquire_bandwidth, BandwidthGuard};
use super::http_headers::{
    parse_content_range_start, response_total, resume_is_complete, validator_from_headers,
    validators_conflict,
};
use super::segment_utils::transfer_slice;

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

/// Bytes on disk for a partial file and the validator describing them.
struct Resume {
    existing: u64,
    validator: Option<String>,
}

/// A response accepted for streaming, including the offset and total it reports.
struct ValidatedResponse {
    response: reqwest::Response,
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

/// Fallback single-stream download.
pub(super) async fn download_single(
    client: &reqwest::Client,
    storage: &Arc<dyn DownloadStorage>,
    request: &TransferRequest,
    _probe: &super::probe::ProbeResult,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
    cancelled: &dyn Fn() -> bool,
) -> Result<TransferOutcome, TransportError> {
    // Read the resume state before dropping the segment manifest. The
    // manifest, and any preallocated partial beside it, marks bytes that the
    // append layout must not resume; removing it first would hide that.
    let progress_path = storage
        .progress_path(&request.destination)
        .map_err(|e| TransportError::Network(e.to_string()))?;
    let resume = resolve_resume(storage, &request.destination)?;
    // Single-stream mode never resumes from segment progress; clear it so a
    // later parallel attempt does not trust stale offsets.
    SegmentProgress::remove(&progress_path).ok();
    let response = build_resume_request(client, request, &resume)
        .send()
        .await
        .map_err(|error| {
            TransportError::Network(format!(
                "the request failed: {}",
                describe_request_failure(&error)
            ))
        })?;

    let validated = match validate_response(request, response, &resume, storage)? {
        Validated::Complete(outcome) => return Ok(outcome),
        Validated::Stream(validated) => validated,
    };

    persist_response_validator(
        storage,
        &request.destination,
        validated.validator.as_deref(),
    )?;
    stream_body(request, storage, validated, on_progress, cancelled).await
}

/// Resolves the resume state from the partial file.
fn resolve_resume(
    storage: &Arc<dyn DownloadStorage>,
    destination: &Path,
) -> Result<Resume, TransportError> {
    let existing = storage
        .existing_len(destination)
        .map_err(|e| TransportError::Network(e.to_string()))?;
    let validator = if existing > 0 {
        storage
            .resume_validator(destination)
            .map_err(|e| TransportError::Network(e.to_string()))?
    } else {
        None
    };
    Ok(Resume {
        existing,
        validator,
    })
}

/// Builds the request with range and validator for resume.
fn build_resume_request(
    client: &reqwest::Client,
    request: &TransferRequest,
    resume: &Resume,
) -> reqwest::RequestBuilder {
    let mut builder = client.get(&request.url);
    if resume.existing > 0 {
        builder = builder.header(RANGE, format!("bytes={}-", resume.existing));
        if let Some(validator) = &resume.validator {
            builder = builder.header(IF_RANGE, validator);
        }
    }
    builder
}

/// Validates the response against the resume state.
fn validate_response(
    request: &TransferRequest,
    response: reqwest::Response,
    resume: &Resume,
    storage: &Arc<dyn DownloadStorage>,
) -> Result<Validated, TransportError> {
    let status = response.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE && resume.existing > 0 {
        let current_validator = validator_from_headers(response.headers());
        if validators_conflict(resume.validator.as_deref(), current_validator.as_deref()) {
            storage
                .reset(&request.destination)
                .map_err(|e| TransportError::Network(e.to_string()))?;
            return Err(TransportError::Network(
                "remote file changed since the partial download started".to_owned(),
            ));
        }
        if resume_is_complete(response.headers(), resume.existing) {
            let outcome = publish_completed_file(
                request,
                storage,
                resume.existing,
                Some(resume.existing),
                None,
                PartialLayout::Append,
            )?;
            return Ok(Validated::Complete(outcome));
        }
        storage
            .reset(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        return Err(TransportError::Network(
            "resume offset exceeds the remote file".to_owned(),
        ));
    }
    if !status.is_success() {
        return Err(TransportError::HttpStatus(status.as_u16()));
    }

    let offset = resolve_resume_offset(request, status, response.headers(), resume, storage)?;
    let total = response_total(response.headers(), offset);
    let response_validator = validator_from_headers(response.headers());
    if resume.existing > 0
        && status == StatusCode::PARTIAL_CONTENT
        && validators_conflict(resume.validator.as_deref(), response_validator.as_deref())
    {
        storage
            .reset(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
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

/// Resolves the offset the body starts at.
fn resolve_resume_offset(
    request: &TransferRequest,
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    resume: &Resume,
    storage: &Arc<dyn DownloadStorage>,
) -> Result<u64, TransportError> {
    if resume.existing > 0 && status == StatusCode::PARTIAL_CONTENT {
        let start = headers
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range_start);
        if start != Some(resume.existing) {
            storage
                .reset(&request.destination)
                .map_err(|e| TransportError::Network(e.to_string()))?;
            return Err(TransportError::Network(
                "resume response does not start at the requested offset".to_owned(),
            ));
        }
        Ok(resume.existing)
    } else {
        storage
            .reset(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        Ok(0)
    }
}

/// Persists the response validator for the next resume.
fn persist_response_validator(
    storage: &Arc<dyn DownloadStorage>,
    destination: &Path,
    validator: Option<&str>,
) -> Result<(), TransportError> {
    storage
        .save_resume_validator(destination, validator)
        .map_err(|e| TransportError::Network(e.to_string()))
}

/// Streams the body into the partial file.
async fn stream_body(
    request: &TransferRequest,
    storage: &Arc<dyn DownloadStorage>,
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
    let mut writer = storage
        .open_writer(&request.destination)
        .map_err(|e| TransportError::Network(e.to_string()))?;
    let mut throttle = ProgressThrottle::new(std::time::Duration::from_secs(1));
    request.bandwidth.begin(&request.download_id);
    let _bandwidth = BandwidthGuard::new(request.bandwidth.clone(), request.download_id.clone());
    // The caller's closure is not `Send`; a local flag lets a blocking
    // bandwidth wait run off the worker. A slice already granted finishes
    // first, which bounds pause latency to one limiter window.
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));

    loop {
        if cancelled() {
            return Err(TransportError::Cancelled);
        }
        let Some(chunk) = response.chunk().await.map_err(|error| {
            TransportError::Network(format!(
                "receiving the body failed after {offset} bytes: {}",
                describe_request_failure(&error)
            ))
        })?
        else {
            break;
        };
        sniffer.observe(&chunk);
        let mut written = 0;
        while written < chunk.len() {
            let slice = transfer_slice(
                request.bandwidth.share(&request.download_id),
                chunk.len() - written,
            );
            if !acquire_bandwidth(
                request.bandwidth.clone(),
                request.download_id.clone(),
                slice as u64,
                Arc::clone(&stopped),
            )
            .await?
            {
                return Err(TransportError::Cancelled);
            }
            writer
                .append(&chunk[written..written + slice])
                .map_err(|error| {
                    TransportError::Network(format!(
                        "writing the body to disk at byte {offset} failed: {error}"
                    ))
                })?;
            written += slice;
            offset += slice as u64;
            report_slice_progress(&mut throttle, Instant::now(), offset, total, on_progress);
        }
    }
    writer
        .finish()
        .map_err(|e| TransportError::Network(e.to_string()))?;
    on_progress(offset, total);
    if let Some(expected) = total {
        if offset != expected {
            return Err(TransportError::Network(format!(
                "incomplete response body: received {offset} of {expected} bytes"
            )));
        }
    }
    if status.is_success() {
        publish_completed_file(
            request,
            storage,
            offset,
            total,
            sniffer.into_extension(),
            PartialLayout::Append,
        )
    } else {
        Err(TransportError::HttpStatus(status.as_u16()))
    }
}

/// Publishes the completed file of the layout that wrote it.
pub(super) fn publish_completed_file(
    request: &TransferRequest,
    storage: &Arc<dyn DownloadStorage>,
    downloaded: u64,
    total: Option<u64>,
    extension: Option<String>,
    layout: PartialLayout,
) -> Result<TransferOutcome, TransportError> {
    let destination = storage
        .finalize(&request.destination, layout)
        .map_err(|e| TransportError::Network(e.to_string()))?;
    Ok(TransferOutcome {
        downloaded,
        total,
        extension,
        destination,
    })
}

/// Describes a request failure with its kind and cause chain, without the URL.
fn describe_request_failure(error: &reqwest::Error) -> String {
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
fn error_kind(error: &reqwest::Error) -> &'static str {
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

/// Returns true when a failed parallel transfer may safely restart as one stream.
///
/// Only a server that refuses or mis-serves byte ranges makes the parallel
/// strategy unusable. Any other failure keeps the partial file and its manifest,
/// so a later attempt resumes the same parallel session from its bytes.
pub(super) fn fallback_is_safe(error: &TransportError) -> bool {
    match error {
        TransportError::RangeIgnored | TransportError::RangeMismatch => true,
        // A 4xx on a ranged request, including 416 when the validator or the
        // size changed, means the server will not serve the parts asked for.
        // A rate limit or a request timeout says the opposite: the parts are
        // fine, the server wants a slower pace, so the parallel session and its
        // manifest survive instead of becoming one more request burst.
        TransportError::HttpStatus(status) => {
            (400..500).contains(status) && !super::retry::RETRYABLE_STATUSES.contains(status)
        }
        TransportError::Network(_) | TransportError::Cancelled | TransportError::RateLimited => {
            false
        }
    }
}

/// Returns true when a source is safe to split into parallel parts.
pub(super) fn should_use_parallel(
    size: Option<u64>,
    supports_ranges: bool,
    segment_count: usize,
) -> bool {
    supports_ranges && segment_count > 1 && size.is_some_and(|size| size > 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::BandwidthLimiter;
    use crate::domain::download::DownloadId;
    use crate::infrastructure::probe;
    use crate::FsStorage;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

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

    fn test_request(url: &str, destination: &std::path::Path, segments: usize) -> TransferRequest {
        TransferRequest {
            url: url.to_owned(),
            destination: destination.to_owned(),
            segment_count: segments,
            download_id: DownloadId::from_generated("parallel-test"),
            bandwidth: Arc::new(UnlimitedBandwidth),
        }
    }

    #[test]
    fn parallel_mode_requires_ranges_a_size_and_multiple_parts() {
        assert!(should_use_parallel(Some(2 * 1024 * 1024), true, 4));
        assert!(!should_use_parallel(Some(2 * 1024 * 1024), false, 4));
        assert!(!should_use_parallel(None, true, 4));
        assert!(!should_use_parallel(Some(2 * 1024 * 1024), true, 1));
        assert!(!should_use_parallel(Some(1024), true, 4));
    }

    #[test]
    fn fallback_runs_only_when_the_server_cannot_serve_ranges() {
        assert!(fallback_is_safe(&TransportError::RangeIgnored));
        assert!(fallback_is_safe(&TransportError::RangeMismatch));
        assert!(fallback_is_safe(&TransportError::HttpStatus(403)));
        assert!(fallback_is_safe(&TransportError::HttpStatus(416)));
        assert!(!fallback_is_safe(&TransportError::HttpStatus(500)));
        // A rate limit asks for a slower pace, not for a different strategy:
        // resetting the parts would send the same burst over one stream.
        assert!(!fallback_is_safe(&TransportError::HttpStatus(429)));
        assert!(!fallback_is_safe(&TransportError::HttpStatus(408)));
        assert!(!fallback_is_safe(&TransportError::RateLimited));
        assert!(!fallback_is_safe(&TransportError::Network(
            "connection reset".to_owned()
        )));
        assert!(!fallback_is_safe(&TransportError::Cancelled));
    }

    #[test]
    fn an_overlong_range_falls_back_to_a_single_stream() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i % 97) as u8).collect();
        let server = RangeServer::start_overlong(body.clone());
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("overlong.bin");
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_single(
                    &reqwest::Client::new(),
                    &storage,
                    &request,
                    &probe::ProbeResult {
                        size: Some(body.len() as u64),
                        supports_ranges: true,
                        file_name: None,
                        extension: None,
                        expected_hash: None,
                    },
                    &mut |_, _| {},
                    &|| false,
                )
                .await
            })
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
    }

    #[test]
    fn probe_metadata_reports_size_and_range_support() {
        let body = vec![7_u8; 2 * 1024 * 1024];
        let server = RangeServer::start(body, true, true);
        let client = reqwest::Client::new();
        let probe_result = test_runtime()
            .block_on(probe::probe(&client, &server.url))
            .expect("probe");

        assert_eq!(probe_result.size, Some(2 * 1024 * 1024));
        assert!(probe_result.supports_ranges);
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// Serves a body over HTTP/1.1, optionally honouring byte ranges.
    #[allow(dead_code)]
    struct RangeServer {
        url: String,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        hits: Arc<Mutex<Vec<(u64, u64)>>>,
    }

    impl RangeServer {
        fn start(body: Vec<u8>, honor_ranges: bool, close_after: bool) -> Self {
            Self::start_with_mode(
                body,
                honor_ranges,
                close_after,
                false,
                false,
                Arc::new(Mutex::new(Vec::new())),
                None,
                Arc::new(Mutex::new(VecDeque::new())),
                None,
            )
        }

        #[allow(dead_code)]
        /// Answers every range with a 206 that extends past the requested end.
        fn start_overlong(body: Vec<u8>) -> Self {
            Self::start_with_mode(
                body,
                true,
                true,
                true,
                false,
                Arc::new(Mutex::new(Vec::new())),
                None,
                Arc::new(Mutex::new(VecDeque::new())),
                None,
            )
        }

        #[allow(dead_code)]
        fn start_with_hits(
            body: Vec<u8>,
            honor_ranges: bool,
            close_after: bool,
            hits: Arc<Mutex<Vec<(u64, u64)>>>,
        ) -> Self {
            Self::start_with_mode(
                body,
                honor_ranges,
                close_after,
                false,
                false,
                hits,
                None,
                Arc::new(Mutex::new(VecDeque::new())),
                None,
            )
        }

        // Test scaffolding: one constructor carries every knob the fake server
        // exposes, and the narrow wrappers below name the intent of each test.
        #[allow(clippy::too_many_arguments)]
        fn start_with_mode(
            body: Vec<u8>,
            honor_ranges: bool,
            close_after: bool,
            overlong: bool,
            truncate: bool,
            hits: Arc<Mutex<Vec<(u64, u64)>>>,
            chunk_delay: Option<std::time::Duration>,
            plan: Arc<Mutex<VecDeque<u16>>>,
            retry_after: Option<&'static str>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let url = format!("http://{}/file.bin", listener.local_addr().expect("addr"));
            listener.set_nonblocking(true).expect("nonblocking");
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let body = Arc::new(body);
            let hits_for_thread = Arc::clone(&hits);
            let plan_for_thread = Arc::clone(&plan);
            let handle = std::thread::spawn(move || {
                while !flag.load(std::sync::atomic::Ordering::SeqCst) {
                    let (mut stream, _) = match listener.accept() {
                        Ok(connection) => connection,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                        Err(_) => return,
                    };
                    stream.set_nonblocking(false).expect("blocking");
                    let body = Arc::clone(&body);
                    let hits = Arc::clone(&hits_for_thread);
                    let _ = handle_connection(
                        &mut stream,
                        &body,
                        honor_ranges,
                        close_after,
                        overlong,
                        truncate,
                        &hits,
                        chunk_delay,
                        &plan_for_thread,
                        retry_after,
                    );
                }
            });
            Self {
                url,
                stop,
                handle: Some(handle),
                hits,
            }
        }

        #[allow(dead_code)]
        fn hits(&self) -> Vec<(u64, u64)> {
            self.hits.lock().expect("hits").clone()
        }
    }

    impl Drop for RangeServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_connection(
        stream: &mut std::net::TcpStream,
        body: &[u8],
        honor_ranges: bool,
        close_after: bool,
        overlong: bool,
        truncate: bool,
        hits: &Mutex<Vec<(u64, u64)>>,
        chunk_delay: Option<std::time::Duration>,
        plan: &Mutex<VecDeque<u16>>,
        retry_after: Option<&str>,
    ) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let method = request_line.split_whitespace().next().unwrap_or("GET");
        let mut range: Option<(u64, Option<u64>)> = None;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                break;
            }
            let lowered = line.to_ascii_lowercase();
            if let Some(value) = lowered.strip_prefix("range:") {
                if let Some(spec) = value.trim().strip_prefix("bytes=") {
                    if let Some((start, end)) = spec.split_once('-') {
                        let start = start.trim().parse().unwrap_or(0);
                        let end = if end.trim().is_empty() {
                            None
                        } else {
                            end.trim().parse().ok()
                        };
                        range = Some((start, end));
                    }
                }
            }
        }

        let total = body.len() as u64;
        let write_body = method != "HEAD";

        // The probe asks for one byte and must succeed, so a scripted refusal
        // only ever applies to a real part.
        let is_probe = matches!(range, Some((0, Some(0))));
        if !is_probe {
            let planned = plan.lock().ok().and_then(|mut queue| queue.pop_front());
            if let Some(status) = planned {
                // Status zero stands for a server that hangs up mid-request.
                if status == 0 {
                    return Ok(());
                }
                let retry = retry_after
                    .map(|value| format!("Retry-After: {value}\r\n"))
                    .unwrap_or_default();
                write!(
                    stream,
                    "HTTP/1.1 {status} Refused\r\n{retry}Content-Length: 0\r\nConnection: close\r\n\r\n"
                )?;
                return stream.flush();
            }
        }

        if honor_ranges {
            if let Some((start, requested_end)) = range {
                if let Ok(mut records) = hits.lock() {
                    records.push((start, requested_end.unwrap_or(total - 1)));
                }
                if start >= total {
                    write!(
                        stream,
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )?;
                    return stream.flush();
                }
                let end = if overlong {
                    total - 1
                } else {
                    requested_end.unwrap_or(total - 1)
                }
                .min(total - 1);
                let slice = &body[start as usize..=end as usize];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nAccept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                stream.write_all(header.as_bytes())?;
                if write_body {
                    // Half a body with a full-length header: the client sees an
                    // unexpected end of stream, which is a retryable failure.
                    if truncate && slice.len() > 2 {
                        write_body_slowly(stream, &slice[..slice.len() / 2], chunk_delay)?;
                        return stream.flush();
                    }
                    write_body_slowly(stream, slice, chunk_delay)?;
                }
                return stream.flush();
            }
        }

        let header = format!(
            "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Type: application/octet-stream\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(header.as_bytes())?;
        if write_body {
            write_body_slowly(stream, body, chunk_delay)?;
        }
        let _ = close_after;
        stream.flush()
    }

    /// Writes the body, optionally pausing between chunks for cancellation tests.
    fn write_body_slowly(
        stream: &mut std::net::TcpStream,
        body: &[u8],
        delay: Option<std::time::Duration>,
    ) -> std::io::Result<()> {
        match delay {
            Some(delay) => {
                for chunk in body.chunks(32 * 1024) {
                    stream.write_all(chunk)?;
                    std::thread::sleep(delay);
                }
                Ok(())
            }
            None => stream.write_all(body),
        }
    }
}
