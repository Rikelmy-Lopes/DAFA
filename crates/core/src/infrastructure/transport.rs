//! Blocking HTTP transport with range-based resume and cancellation.

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use reqwest::StatusCode;

use crate::application::media::{content_type_extension, sniff_image_extension};
use crate::application::ports::{
    DownloadStorage, DownloadTransport, TransferOutcome, TransferRequest, TransportError,
};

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
            .map_err(|error| TransportError::Network(error.to_string()))?;
        Ok(Self { client, storage })
    }
}

impl DownloadTransport for HttpTransport {
    fn probe_size(&self, url: &str) -> Result<Option<u64>, TransportError> {
        let head = self
            .client
            .head(url)
            .send()
            .map_err(|error| TransportError::Network(error.to_string()))?;
        match classify_probe(head.status(), head.headers()) {
            ProbeResponse::Size(size) => return Ok(Some(size)),
            ProbeResponse::Failed(status) => return Err(TransportError::HttpStatus(status)),
            ProbeResponse::RetryRange => {}
        }

        // Some servers reject HEAD. A one-byte range request still reports the
        // full size through Content-Range without transferring the file.
        let ranged = self
            .client
            .get(url)
            .header(RANGE, "bytes=0-0")
            .send()
            .map_err(|error| TransportError::Network(error.to_string()))?;
        match classify_probe(ranged.status(), ranged.headers()) {
            ProbeResponse::Size(size) => Ok(Some(size)),
            ProbeResponse::Failed(status) => Err(TransportError::HttpStatus(status)),
            ProbeResponse::RetryRange => Ok(None),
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
        let mut builder = self.client.get(&request.url);
        if existing > 0 {
            builder = builder.header(RANGE, format!("bytes={existing}-"));
        }
        let mut response = builder
            .send()
            .map_err(|error| TransportError::Network(error.to_string()))?;
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE && existing > 0 {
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

        let mut offset = if existing > 0 && status == StatusCode::PARTIAL_CONTENT {
            existing
        } else {
            self.storage
                .reset(&request.destination)
                .map_err(transport_storage)?;
            0
        };

        let total = response_total(response.headers(), offset);
        let mut extension = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_type_extension)
            .map(str::to_owned);
        let mut buffer = vec![0_u8; CHUNK_SIZE];
        let mut writer = self
            .storage
            .open_writer(&request.destination)
            .map_err(transport_storage)?;
        let mut throttle = ProgressThrottle::new(PROGRESS_INTERVAL);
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
            if extension.is_none() {
                extension = sniff_image_extension(&buffer[..read]).map(str::to_owned);
            }
            writer.append(&buffer[..read]).map_err(transport_storage)?;
            offset += read as u64;
            if throttle.ready(Instant::now()) {
                on_progress(offset, total);
            }
        }
        writer.finish().map_err(transport_storage)?;
        on_progress(offset, total);
        if status.is_success() {
            self.storage
                .finalize(&request.destination)
                .map_err(transport_storage)?;
            Ok(TransferOutcome {
                downloaded: offset,
                total,
                extension,
            })
        } else {
            Err(TransportError::HttpStatus(status.as_u16()))
        }
    }
}

fn transport_storage(error: crate::application::ports::StorageError) -> TransportError {
    TransportError::Network(error.to_string())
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

/// Outcome of reading the size headers of one probe response.
enum ProbeResponse {
    Size(u64),
    RetryRange,
    Failed(u16),
}

fn classify_probe(status: StatusCode, headers: &reqwest::header::HeaderMap) -> ProbeResponse {
    if status.is_success() {
        return match response_total(headers, 0) {
            Some(size) => ProbeResponse::Size(size),
            None => ProbeResponse::RetryRange,
        };
    }
    if matches!(
        status,
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
    ) {
        return ProbeResponse::RetryRange;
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
    fn progress_throttle_limits_reports_to_the_interval() {
        let start = Instant::now();
        let mut throttle = ProgressThrottle::new(Duration::from_millis(100));

        assert!(throttle.ready(start));
        assert!(!throttle.ready(start + Duration::from_millis(50)));
        assert!(throttle.ready(start + Duration::from_millis(100)));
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
    fn probe_falls_back_to_a_range_request_when_head_is_rejected() {
        assert!(matches!(
            classify_probe(StatusCode::METHOD_NOT_ALLOWED, &headers(&[])),
            ProbeResponse::RetryRange
        ));
        assert!(matches!(
            classify_probe(StatusCode::NOT_IMPLEMENTED, &headers(&[])),
            ProbeResponse::RetryRange
        ));
    }

    #[test]
    fn probe_retries_with_a_range_request_when_no_size_header_exists() {
        assert!(matches!(
            classify_probe(StatusCode::OK, &headers(&[])),
            ProbeResponse::RetryRange
        ));
    }

    #[test]
    fn probe_reports_other_failures() {
        assert!(matches!(
            classify_probe(StatusCode::FORBIDDEN, &headers(&[])),
            ProbeResponse::Failed(403)
        ));
    }
}
