//! Server probing for range support and file metadata.

use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, RANGE};
use reqwest::StatusCode;

use crate::application::ports::TransportError;

use super::http_headers::{extract_hash, metadata_from_headers, parse_content_range_total};

/// Result of probing a server for range support and file size.
#[derive(Debug, Clone)]
pub(super) struct ProbeResult {
    /// Total file size if known.
    pub(super) size: Option<u64>,
    /// Whether the server supports range requests.
    pub(super) supports_ranges: bool,
    /// File name from the response disposition, when present.
    pub(super) file_name: Option<String>,
    /// Extension from Content-Type header.
    pub(super) extension: Option<String>,
    /// Expected SHA256 hash if provided by server (Content-SHA256 or similar).
    pub(super) expected_hash: Option<String>,
}

/// Probes the server to check range support and get file metadata.
pub(super) async fn probe(
    client: &reqwest::Client,
    url: &str,
) -> Result<ProbeResult, TransportError> {
    // First try a ranged GET to get accurate size and check range support
    let ranged = client
        .get(url)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|error| {
            TransportError::Network(format!(
                "the range probe failed: {}",
                describe_request_failure(&error)
            ))
        })?;

    let ranged_metadata = metadata_from_headers(ranged.headers());
    let status = ranged.status();

    if status == StatusCode::PARTIAL_CONTENT {
        // Server supports ranges
        let size = ranged
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total);
        return Ok(ProbeResult {
            size,
            supports_ranges: true,
            file_name: ranged_metadata.file_name,
            extension: ranged_metadata.extension,
            expected_hash: extract_hash(ranged.headers()),
        });
    }

    if status.is_success() {
        // Server returned 200 OK for a range request - treat as no range support
        let head = client.head(url).send().await.map_err(|error| {
            TransportError::Network(format!(
                "the metadata probe failed: {}",
                describe_request_failure(&error)
            ))
        })?;
        let head_metadata = metadata_from_headers(head.headers());
        let size = head
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        return Ok(ProbeResult {
            size,
            supports_ranges: false,
            file_name: head_metadata.file_name,
            extension: head_metadata.extension,
            expected_hash: extract_hash(head.headers()),
        });
    }

    if matches!(
        status,
        StatusCode::RANGE_NOT_SATISFIABLE
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::NOT_IMPLEMENTED
    ) {
        // Fall back to HEAD
        let head = client.head(url).send().await.map_err(|error| {
            TransportError::Network(format!(
                "the metadata probe failed: {}",
                describe_request_failure(&error)
            ))
        })?;
        let head_metadata = metadata_from_headers(head.headers());
        let size = head
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let supports_ranges = head
            .headers()
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("bytes"))
            .unwrap_or(false);
        return Ok(ProbeResult {
            size,
            supports_ranges,
            file_name: head_metadata.file_name,
            extension: head_metadata.extension,
            expected_hash: extract_hash(head.headers()),
        });
    }

    Err(TransportError::HttpStatus(status.as_u16()))
}

/// Describes a request failure with its kind and cause chain, without the URL.
///
/// `Display` for `reqwest::Error` embeds the URL, which can carry credentials, so
/// the chain is walked from the source instead. The chain is what names a real
/// cause: a DNS failure, a refused connection or a reset mid-body.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    #[test]
    fn probe_metadata_reports_size_and_range_support() {
        let body = vec![7_u8; 2 * 1024 * 1024];
        let server = RangeServer::start(body, true, true);
        let client = reqwest::Client::new();
        let probe_result = test_runtime()
            .block_on(probe(&client, &server.url))
            .expect("probe");

        assert_eq!(probe_result.size, Some(2 * 1024 * 1024));
        assert!(probe_result.supports_ranges);
    }

    #[test]
    fn probe_result_extraction_reads_a_range_total() {
        let headers = headers(&[("content-range", "bytes 0-0/2048")]);

        assert_eq!(
            headers
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range_total),
            Some(2048)
        );
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
    }

    /// Serves a body over HTTP/1.1, optionally honouring byte ranges.
    struct RangeServer {
        url: String,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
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
            let stop = Arc::new(AtomicBool::new(false));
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
            }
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
        _hits: &Mutex<Vec<(u64, u64)>>,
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
