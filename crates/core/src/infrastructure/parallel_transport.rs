//! Parallel HTTP transport with segmented downloads, fallback and resume.
//!
//! The adapter is async inside and synchronous at its port boundary: every call
//! enters the owned runtime once, so no other layer has to know about futures.

use std::sync::Arc;

use reqwest::Client;
use tokio::runtime::Runtime;

use crate::application::ports::{
    DownloadStorage, DownloadTransport, SourceMetadata, TransferOutcome, TransferRequest,
    TransportError,
};

/// HTTP adapter with parallel segmented download support.
pub struct ParallelHttpTransport {
    runtime: Runtime,
    client: Client,
    storage: Arc<dyn DownloadStorage>,
}

impl ParallelHttpTransport {
    /// Creates the adapter with the storage used for partial files.
    pub fn new(storage: Arc<dyn DownloadStorage>) -> Result<Self, TransportError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_count())
            .max_blocking_threads(super::retry::MAX_BLOCKING_THREADS)
            .thread_name("dafa-http")
            .enable_all()
            .build()
            .map_err(|error| TransportError::Network(error.to_string()))?;
        // Build the client inside the runtime so it never has to guess where it
        // runs; every request after this point is driven by `runtime.block_on`.
        let client = {
            let _entered = runtime.enter();
            Client::builder()
                .build()
                .map_err(|error| TransportError::Network(error.to_string()))?
        };
        Ok(Self {
            runtime,
            client,
            storage,
        })
    }

    /// Probes the source and routes the transfer to the parallel or single path.
    async fn transfer(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        if cancelled() {
            return Err(TransportError::Cancelled);
        }
        let probe = super::probe::probe(&self.client, &request.url).await?;

        // Parallel mode needs range support, a reported size, more than one part
        // and a file large enough to be worth splitting.
        if !super::fallback::should_use_parallel(
            probe.size,
            probe.supports_ranges,
            request.segment_count,
        ) {
            return super::fallback::download_single(
                &self.client,
                &self.storage,
                request,
                &probe,
                on_progress,
                cancelled,
            )
            .await;
        }

        match super::segment::download_parallel(
            &self.client,
            &self.storage,
            request,
            &probe,
            on_progress,
            cancelled,
        )
        .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) if super::fallback::fallback_is_safe(&error) => {
                tracing::warn!(
                    download_id = request.download_id.as_str(),
                    error = %error,
                    "falling back to one stream because the server refused the byte ranges"
                );
                // The server cannot serve the parts we ask for. Discard the
                // partial parallel state and fetch the file over one stream.
                let _ = self.storage.reset(&request.destination);
                // Report the fallback's own failure: a cancel or a network
                // error during the retry is what the caller must see.
                super::fallback::download_single(
                    &self.client,
                    &self.storage,
                    request,
                    &probe,
                    on_progress,
                    cancelled,
                )
                .await
            }
            // Retryable failures keep every downloaded byte and the manifest so
            // the next attempt continues the same parallel session.
            Err(error) => Err(error),
        }
    }
}

impl DownloadTransport for ParallelHttpTransport {
    fn probe_metadata(&self, url: &str) -> Result<SourceMetadata, TransportError> {
        let probe = self
            .runtime
            .block_on(super::probe::probe(&self.client, url))?;
        Ok(SourceMetadata {
            size_bytes: probe.size,
            file_name: probe.file_name,
            extension: probe.extension,
        })
    }

    fn download(
        &self,
        request: &TransferRequest,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        self.runtime
            .block_on(self.transfer(request, on_progress, cancelled))
    }
}

/// Worker threads driving every socket in this transport.
fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map_or(super::retry::MAX_WORKER_THREADS, |count| {
            count.get().min(super::retry::MAX_WORKER_THREADS)
        })
        .max(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::BandwidthLimiter;
    use crate::domain::download::DownloadId;
    use crate::infrastructure::http_headers;
    use crate::infrastructure::retry;
    use crate::FsStorage;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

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
    fn downloads_a_large_file_in_parallel_parts() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("parallel.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);
        let mut progress = Vec::new();

        let outcome = transport
            .download(
                &request,
                &mut |offset, total| progress.push((offset, total)),
                &|| false,
            )
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(outcome.total, Some(body.len() as u64));
        let written = std::fs::read(&destination).expect("read");
        assert_eq!(written, body);
        assert!(progress
            .iter()
            .any(|(offset, _)| *offset == body.len() as u64));
    }

    #[test]
    fn parallel_progress_updates_are_coalesced() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("coalesced.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);
        let mut progress = Vec::new();

        transport
            .download(
                &request,
                &mut |offset, total| progress.push((offset, total)),
                &|| false,
            )
            .expect("download");

        // Four segments over a local server finish inside one interval, so the
        // caller sees the first report and the final one, not one per chunk.
        assert!(progress.len() <= 3, "{progress:?}");
        assert_eq!(
            progress.last(),
            Some(&(body.len() as u64, Some(body.len() as u64)))
        );
    }

    #[test]
    fn parallel_resume_skips_a_completed_segment() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let server = RangeServer::start_with_hits(body.clone(), true, true, Arc::clone(&hits));
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("parallel.bin");
        let first_segment = (body.len() / 4) as u64;

        // Pretend a previous run finished the first segment and was lost.
        {
            let mut writer = FsStorage
                .preallocate(&destination, body.len() as u64)
                .expect("preallocate");
            writer
                .write_at(0, &body[..first_segment as usize])
                .expect("write");
            writer.finish().expect("finish");
        }
        let mut progress =
            crate::infrastructure::segment_progress::SegmentProgress::new(body.len() as u64, 4);
        progress.update_segment(0, first_segment);
        progress.set_validator(0, "\"v1\"".to_string());
        progress
            .save(&FsStorage::progress_path(&destination).expect("progress path"))
            .expect("save");

        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);

        // The probe sends a 0-0 range, so ignore it. No large download should
        // start at offset 0 once segment 0 is already complete.
        let large_ranges: Vec<(u64, u64)> = server
            .hits()
            .into_iter()
            .filter(|(start, end)| end - start > 1)
            .collect();
        assert!(
            large_ranges.iter().all(|(start, _)| *start != 0),
            "segment 0 was requested again: {large_ranges:?}"
        );
    }

    #[test]
    fn stale_progress_without_its_partial_file_is_not_resumed() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("stale.bin");
        let first_segment = (body.len() / 4) as u64;

        // A cancelled run left the manifest behind after its partial file was
        // discarded. The first segment was never written to a surviving file.
        let mut progress =
            crate::infrastructure::segment_progress::SegmentProgress::new(body.len() as u64, 4);
        progress.update_segment(0, first_segment);
        progress
            .save(&FsStorage::progress_path(&destination).expect("progress path"))
            .expect("save");
        assert!(!FsStorage::partial_path(&destination)
            .expect("partial path")
            .exists());

        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
    }

    #[test]
    fn corrupt_progress_manifest_does_not_block_a_download() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("corrupt.bin");
        let progress = FsStorage::progress_path(&destination).expect("progress path");
        std::fs::write(&progress, b"not json").expect("write manifest");

        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
    }

    #[test]
    fn falls_back_to_one_stream_when_the_server_ignores_ranges() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| (i % 97) as u8).collect();
        let server = RangeServer::start(body.clone(), false, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("single.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
    }

    #[test]
    fn parallel_progress_is_saved_for_a_crash_resume() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("resume.bin");
        let mut progress = crate::infrastructure::segment_progress::SegmentProgress::new(1000, 4);
        progress.update_segment(0, 250);
        progress.update_segment(1, 100);
        let path = FsStorage::progress_path(&destination).expect("progress path");
        progress.save(&path).expect("save");

        let loaded = crate::infrastructure::segment_progress::SegmentProgress::load(&path)
            .expect("load")
            .expect("present");

        assert_eq!(loaded.segment_downloaded(0), 250);
        assert_eq!(loaded.segment_downloaded(1), 100);
        assert_eq!(loaded.segment_downloaded(2), 0);
    }

    #[test]
    fn cancelling_a_parallel_download_saves_partial_progress() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        // Progress now reaches the caller once per second, so the cancel has to
        // come from a watchdog. One 32 KiB chunk every 20 ms keeps the transfer
        // running for about a second, well past the watchdog's delay.
        let server = RangeServer::start_slow(body.clone(), Duration::from_millis(20));
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("cancelled.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            flag.store(true, Ordering::SeqCst);
        });

        let result = transport.download(&request, &mut |_, _| {}, &|| {
            cancelled.load(Ordering::SeqCst)
        });
        let _ = watchdog.join();

        assert!(matches!(result, Err(TransportError::Cancelled)));
        let saved = crate::infrastructure::segment_progress::SegmentProgress::load(
            &FsStorage::progress_path(&destination).expect("progress path"),
        )
        .expect("load")
        .expect("manifest saved on the cancel path");
        assert!(saved.total_downloaded() > 0);
        assert!(saved.total_downloaded() < body.len() as u64);
    }

    #[test]
    fn downloads_a_file_in_sixteen_parts() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let server = RangeServer::start_with_hits(body.clone(), true, true, Arc::clone(&hits));
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("sixteen.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 16);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
        let mut starts: Vec<u64> = hits
            .lock()
            .expect("hits")
            .iter()
            .filter(|(start, end)| end > start)
            .map(|(start, _)| *start)
            .collect();
        starts.sort_unstable();
        starts.dedup();
        assert_eq!(starts.len(), 16, "expected sixteen parts, got {starts:?}");
    }

    #[test]
    fn worker_count_stays_within_the_parallel_bounds() {
        assert!((2..=retry::MAX_WORKER_THREADS).contains(&worker_count()));
    }

    #[test]
    fn probe_metadata_reports_size_and_range_support() {
        let body = vec![7_u8; 2 * 1024 * 1024];
        let server = RangeServer::start(body, true, true);
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");

        let metadata = transport.probe_metadata(&server.url).expect("probe");

        assert_eq!(metadata.size_bytes, Some(2 * 1024 * 1024));
    }

    #[test]
    fn probe_result_extraction_reads_a_range_total() {
        let headers = headers(&[("content-range", "bytes 0-0/2048")]);

        assert_eq!(
            headers
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(http_headers::parse_content_range_total),
            Some(2048)
        );
    }

    /// Serves a body over HTTP/1.1, optionally honouring byte ranges.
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

        /// Serves the body slowly so a test can cancel while it is in flight.
        fn start_slow(body: Vec<u8>, delay: Duration) -> Self {
            Self::start_with_mode(
                body,
                true,
                true,
                false,
                false,
                Arc::new(Mutex::new(Vec::new())),
                Some(delay),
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
        /// Promises a full segment but closes the body halfway through it.
        fn start_truncating(body: Vec<u8>) -> Self {
            Self::start_with_mode(
                body,
                true,
                true,
                false,
                true,
                Arc::new(Mutex::new(Vec::new())),
                None,
                Arc::new(Mutex::new(VecDeque::new())),
                None,
            )
        }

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

        #[allow(dead_code)]
        /// Refuses the next range requests with `status`, then serves normally.
        ///
        /// Status zero closes the connection without a response, which is what a
        /// host does when it drops a client mid-request.
        fn start_refusing(
            body: Vec<u8>,
            statuses: Vec<u16>,
            retry_after: Option<&'static str>,
            hits: Arc<Mutex<Vec<(u64, u64)>>>,
        ) -> Self {
            Self::start_with_mode(
                body,
                true,
                true,
                false,
                false,
                hits,
                None,
                Arc::new(Mutex::new(statuses.into())),
                retry_after,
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
            chunk_delay: Option<Duration>,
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
                            std::thread::sleep(Duration::from_millis(1));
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
        chunk_delay: Option<Duration>,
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
        delay: Option<Duration>,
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
