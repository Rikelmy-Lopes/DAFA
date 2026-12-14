//! Parallel HTTP transport with segmented downloads, fallback and resume.
//!
//! The adapter is async inside and synchronous at its port boundary: every call
//! enters the owned runtime once, so no other layer has to know about futures.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE,
};
use reqwest::{Client, StatusCode};
use tokio::runtime::Runtime;
use tokio::task::JoinSet;

use crate::application::ports::{
    BandwidthLimiter, DownloadStorage, DownloadTransport, PartialLayout, RandomAccessWriter,
    SourceMetadata, TransferOutcome, TransferRequest, TransportError,
};
use crate::domain::download::DownloadId;
use crate::infrastructure::progress_throttle::{report_slice_progress, ProgressThrottle};
use crate::infrastructure::segment_progress::{compute_sha256, SegmentProgress};

const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_RETRIES: usize = 3;
/// A rate limit gets a longer budget than a plain refusal: hosts ask for a
/// slower pace for longer than they take to recover from one bad request.
const MAX_RATE_LIMIT_RETRIES: usize = 6;
const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Statuses that ask for a slower pace rather than a different strategy.
const RETRYABLE_STATUSES: [u16; 2] = [408, 429];
/// Upper bound on threads parked in the bandwidth limiter. A queued acquire
/// resumes as soon as one of these frees, so the cap only delays slices.
const MAX_BLOCKING_THREADS: usize = 32;
/// Worker threads driving sockets. More would oversubscribe the CPU while the
/// peer, not the CPU, is the limit of a download.
const MAX_WORKER_THREADS: usize = 4;

/// Detects an extension from the first chunk of a fresh response only.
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
            self.extension =
                crate::application::media::sniff_image_extension(chunk).map(str::to_owned);
        }
    }

    fn into_extension(self) -> Option<String> {
        self.extension
    }
}

/// Message sent from a segment task to the coordinating future.
enum SegmentEvent {
    /// Bytes written for one segment so far.
    Progress(usize, u64),
    /// The segment finished, with its final byte count and validator.
    Finished(usize, Result<(u64, Option<String>), TransportError>),
}

/// Result of probing a server for range support and file size.
#[derive(Debug, Clone)]
struct ProbeResult {
    /// Total file size if known.
    size: Option<u64>,
    /// Whether the server supports range requests.
    supports_ranges: bool,
    /// File name from the response disposition, when present.
    file_name: Option<String>,
    /// Extension from Content-Type header.
    extension: Option<String>,
    /// Expected SHA256 hash if provided by server (Content-SHA256 or similar).
    expected_hash: Option<String>,
}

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
            .max_blocking_threads(MAX_BLOCKING_THREADS)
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

    /// Probes the server to check range support and get file metadata.
    async fn probe(&self, url: &str) -> Result<ProbeResult, TransportError> {
        // First try a ranged GET to get accurate size and check range support
        let ranged = self
            .client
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
            let size = parse_content_range_total(
                ranged
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok()),
            );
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
            let head = self.client.head(url).send().await.map_err(|error| {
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
            let head = self.client.head(url).send().await.map_err(|error| {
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

    /// Downloads using parallel segments.
    async fn download_parallel(
        &self,
        request: &TransferRequest,
        probe: &ProbeResult,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        let total_size = probe.size.ok_or(TransportError::Network(
            "unknown size for parallel download".to_owned(),
        ))?;
        let ranges = segment_ranges(total_size, request.segment_count);
        let segment_count = ranges.len();
        let expected_segments: Vec<u64> = ranges
            .iter()
            .map(|&(start, end)| segment_len(start, end))
            .collect();

        // Load or create segment progress. A manifest that no longer describes the
        // partial file on disk (missing, truncated or replaced) is dropped; resuming
        // it would skip bytes that are not there and publish zeros.
        let progress_path = self
            .storage
            .progress_path(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        let partial_len = self
            .storage
            .random_access_len(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        // An unreadable manifest is as useless as a stale one: drop it instead of
        // failing a download that can simply start from the beginning.
        let stored = match SegmentProgress::load(&progress_path) {
            Ok(stored) => stored,
            Err(_) => {
                SegmentProgress::remove(&progress_path)?;
                None
            }
        };
        let mut progress = match stored {
            Some(stored) if stored.is_resumable(total_size, &expected_segments, partial_len) => {
                stored
            }
            Some(_) => {
                SegmentProgress::remove(&progress_path)?;
                SegmentProgress::new(total_size, segment_count)
            }
            None => SegmentProgress::new(total_size, segment_count),
        };

        // Set expected hash if available
        if let Some(hash) = &probe.expected_hash {
            progress.set_expected_hash(hash.clone());
        }

        // Allocate the destination file at its full size once; each segment then
        // opens its own handle and writes its bytes at its own offset, so no
        // segment file and no merge step exist.
        self.storage
            .preallocate(&request.destination, total_size)?
            .finish()?;

        // Cancellation reaches the segment tasks as a flag: the caller's closure
        // is not `Send`, so the coordinator observes it and publishes the flag.
        let cancelled_flag = Arc::new(AtomicBool::new(false));
        let gate = RetryGate::shared();
        let request = Arc::new(request.clone());
        let client = self.client.clone();
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();

        let mut tasks: JoinSet<()> = JoinSet::new();
        for (segment_index, (segment_start, segment_end)) in ranges.into_iter().enumerate() {
            let request = request.clone();
            let client = client.clone();
            let cancelled_flag = cancelled_flag.clone();
            let gate = Arc::clone(&gate);
            let events = events.clone();
            let storage = self.storage.clone();
            let destination = request.destination.clone();
            let initial_downloaded = progress.segment_downloaded(segment_index);
            let validator = progress.get_validator(segment_index).cloned();

            tasks.spawn(async move {
                let result = Self::download_segment(
                    &client,
                    &request,
                    &storage,
                    &destination,
                    segment_index,
                    segment_start,
                    segment_end,
                    initial_downloaded,
                    validator,
                    cancelled_flag,
                    &gate,
                    &events,
                )
                .await;
                let _ = events.send(SegmentEvent::Finished(segment_index, result));
            });
        }

        // Close the last sender so an exhausted channel means every task ended.
        drop(events);

        let mut completed = vec![false; segment_count];

        let mut live_downloaded = progress.total_downloaded();
        let mut failure: Option<TransportError> = None;
        let mut last_save = Instant::now();
        // The UI sees at most one update per interval, exactly like the single
        // stream. Segment tasks report every chunk, so this is where the burst
        // is coalesced instead of making the egui loop repaint per chunk.
        let mut progress_report = ProgressThrottle::new(PROGRESS_INTERVAL);
        let mut ticker = tokio::time::interval(POLL_INTERVAL);
        loop {
            // Observe user cancellation here and publish it for the segment tasks.
            if cancelled() {
                cancelled_flag.store(true, Ordering::SeqCst);
            }
            let event = tokio::select! {
                event = received.recv() => Some(event),
                _ = ticker.tick() => None,
            };
            match event {
                Some(Some(SegmentEvent::Progress(segment_index, downloaded))) => {
                    progress.update_segment(segment_index, downloaded);
                    live_downloaded = progress.total_downloaded();
                    report_slice_progress(
                        &mut progress_report,
                        Instant::now(),
                        live_downloaded,
                        Some(total_size),
                        on_progress,
                    );
                }
                Some(Some(SegmentEvent::Finished(segment_index, result))) => match result {
                    Ok((downloaded, validator)) => {
                        progress.update_segment(segment_index, downloaded);
                        if let Some(validator) = validator {
                            progress.set_validator(segment_index, validator);
                        }
                        if let Some(done) = completed.get_mut(segment_index) {
                            *done = true;
                        }
                        live_downloaded = progress.total_downloaded();
                        report_slice_progress(
                            &mut progress_report,
                            Instant::now(),
                            live_downloaded,
                            Some(total_size),
                            on_progress,
                        );
                    }
                    Err(e) => {
                        cancelled_flag.store(true, Ordering::SeqCst);
                        failure = Some(e);
                        break;
                    }
                },
                // The channel closed, so every task has ended.
                Some(None) => break,
                // Idle poll: report the bytes already on disk, still throttled.
                None => report_slice_progress(
                    &mut progress_report,
                    Instant::now(),
                    live_downloaded,
                    Some(total_size),
                    on_progress,
                ),
            }

            // Persist recent per-segment progress on a timer, never on channel
            // idleness. A busy transfer emits an event every chunk, so a check
            // tied to the timer arm would almost never run.
            if last_save.elapsed() >= PROGRESS_INTERVAL {
                if let Err(error) = save_progress(&progress, &progress_path) {
                    cancelled_flag.store(true, Ordering::SeqCst);
                    failure = Some(error);
                    break;
                }
                last_save = Instant::now();
            }
        }
        // Stop every segment task before deciding the outcome. Each one writes
        // inline, so an aborted task can never land bytes after this returns,
        // which the single-stream fallback counts on when it resets the file.
        let workers = stop_segment_tasks(&mut tasks).await;
        // Drain any queued events so a late result is not mistaken for progress.
        while received.try_recv().is_ok() {}

        // Save on every exit path: success, failure, cancellation or a dropped
        // channel. Skipping it loses every in-memory counter on pause or crash.
        let final_save = save_progress(&progress, &progress_path);

        if let Some(error) = failure {
            return Err(error);
        }
        final_save?;
        workers?;
        if cancelled() {
            return Err(TransportError::Cancelled);
        }

        // Every segment must report a result and reach its expected size before
        // the zero-filled preallocation is published as a finished file.
        verify_segments(&progress, &completed, &expected_segments)?;

        // Verify integrity
        if let Some(expected_hash) = &progress.expected_hash {
            let actual_hash = compute_sha256(&request.destination)?;
            if actual_hash != *expected_hash {
                return Err(TransportError::Network(
                    "integrity check failed: hash mismatch".to_owned(),
                ));
            }
        }
        on_progress(total_size, Some(total_size));
        // The parts are already in place in one file; publish it now so the
        // application sees a finished file at the destination.
        self.publish_completed_file(
            &request,
            total_size,
            Some(total_size),
            probe.extension.clone(),
            PartialLayout::RandomAccess,
        )
    }

    /// Downloads one segment into its own slice of the preallocated file.
    ///
    /// Writes stay inline instead of going through `spawn_blocking`: a future is
    /// only dropped at an await point, so aborting the task can never leave half
    /// a chunk written after the caller was told the transfer stopped.
    #[allow(clippy::too_many_arguments)]
    async fn download_segment(
        client: &Client,
        request: &TransferRequest,
        storage: &Arc<dyn DownloadStorage>,
        destination: &Path,
        segment_index: usize,
        segment_start: u64,
        segment_end: u64,
        initial_downloaded: u64,
        initial_validator: Option<String>,
        cancelled: Arc<AtomicBool>,
        gate: &Arc<RetryGate>,
        events: &tokio::sync::mpsc::UnboundedSender<SegmentEvent>,
    ) -> Result<(u64, Option<String>), TransportError> {
        let segment_size = segment_len(segment_start, segment_end);
        if segment_size == 0 {
            return Ok((0, initial_validator));
        }
        let mut downloaded = initial_downloaded;
        let mut validator = initial_validator;

        if downloaded >= segment_size {
            return Ok((downloaded, validator));
        }

        // Each segment owns its own handle, so segments write at the same time.
        let mut writer = storage
            .preallocate(destination, segment_end + 1)
            .map_err(|error| {
                TransportError::Network(format!(
                    "the partial file could not be opened for segment {segment_index}: {error}"
                ))
            })?;

        let mut retries = 0;
        loop {
            if cancelled.load(Ordering::SeqCst) {
                let _ = writer.finish();
                return Err(TransportError::Cancelled);
            }
            // Another segment may have earned this transfer a cooldown.
            if !gate.wait(&cancelled).await {
                let _ = writer.finish();
                return Err(TransportError::Cancelled);
            }

            let range_start = segment_start + downloaded;
            let range_header = format!("bytes={}-{}", range_start, segment_end);

            let mut builder = client.get(&request.url).header(RANGE, &range_header);
            if let Some(current) = &validator {
                builder = builder.header(IF_RANGE, current.as_str());
            }

            let mut response = match builder.send().await {
                Ok(response) => response,
                Err(error) => {
                    let detail = describe_request_failure(&error);
                    let attempt = retries + 1;
                    if is_retryable_request_error(&error) && retries < MAX_RETRIES {
                        let wait = retry_delay(attempt);
                        tracing::warn!(
                            download_id = request.download_id.as_str(),
                            segment = segment_index,
                            attempt,
                            range = %range_header,
                            wait_ms = wait.as_millis() as u64,
                            error = %detail,
                            "retrying a segment after a transport failure"
                        );
                        retries += 1;
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    let _ = writer.finish();
                    return Err(TransportError::Network(format!(
                        "{} could not send its request on attempt {attempt}: {detail}",
                        describe_segment(segment_index, &range_header, downloaded, segment_size)
                    )));
                }
            };
            let status = response.status();

            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                if downloaded >= segment_size {
                    let _ = writer.finish();
                    return Ok((downloaded, validator));
                }
                tracing::warn!(
                    download_id = request.download_id.as_str(),
                    segment = segment_index,
                    range = %range_header,
                    downloaded,
                    segment_size,
                    "a segment was rejected as out of range"
                );
                let _ = writer.finish();
                return Err(TransportError::HttpStatus(status.as_u16()));
            }

            // A rate limit is about pace, not about this segment. Waiting here and
            // holding the other segments back is what lets the transfer finish;
            // resetting to one stream would just send the same burst again.
            if status == StatusCode::TOO_MANY_REQUESTS {
                let wait =
                    retry_after(response.headers()).unwrap_or_else(|| retry_delay(retries + 1));
                tracing::warn!(
                    download_id = request.download_id.as_str(),
                    segment = segment_index,
                    attempt = retries + 1,
                    range = %range_header,
                    wait_ms = wait.as_millis() as u64,
                    "the server is rate limiting; pausing every segment"
                );
                if retries >= MAX_RATE_LIMIT_RETRIES {
                    let _ = writer.finish();
                    return Err(TransportError::RateLimited);
                }
                retries += 1;
                gate.back_off(wait);
                continue;
            }

            if !status.is_success() {
                if retries < MAX_RETRIES {
                    let wait = retry_delay(retries + 1);
                    tracing::warn!(
                        download_id = request.download_id.as_str(),
                        segment = segment_index,
                        attempt = retries + 1,
                        range = %range_header,
                        status = status.as_u16(),
                        wait_ms = wait.as_millis() as u64,
                        "retrying a segment the server refused"
                    );
                    retries += 1;
                    tokio::time::sleep(wait).await;
                    continue;
                }
                tracing::warn!(
                    download_id = request.download_id.as_str(),
                    segment = segment_index,
                    range = %range_header,
                    status = status.as_u16(),
                    "a segment was refused for good"
                );
                let _ = writer.finish();
                return Err(TransportError::HttpStatus(status.as_u16()));
            }

            // A 200 response to a ranged request means the server ignored the
            // range or the validator no longer matches. Writing it here would
            // overwrite the neighbouring segments.
            if status == StatusCode::OK {
                let _ = writer.finish();
                return Err(TransportError::RangeIgnored);
            }

            // Only a 206 whose Content-Range matches the requested bytes may
            // reach the file. Anything else would land outside this segment.
            let served_range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range_bounds);
            let range_matches = served_range.is_some_and(|(start, end)| {
                start == range_start && end >= start && end <= segment_end
            });
            if status != StatusCode::PARTIAL_CONTENT || !range_matches {
                let _ = writer.finish();
                return Err(TransportError::RangeMismatch);
            }

            if let Some(current) = validator_from_headers(response.headers()) {
                validator = Some(current);
            }

            request.bandwidth.begin(&request.download_id);
            let _bandwidth =
                BandwidthGuard::new(request.bandwidth.clone(), request.download_id.clone());

            // Absolute file position of the next byte of this response. The body
            // may arrive in several reads, so the position must carry across
            // reads, not restart at zero for every chunk.
            let mut position = range_start;
            loop {
                if cancelled.load(Ordering::SeqCst) {
                    let _ = writer.finish();
                    return Err(TransportError::Cancelled);
                }

                let Some(chunk) = response.chunk().await.map_err(|error| {
                    TransportError::Network(format!(
                        "{} failed while receiving: {}",
                        describe_segment(
                            segment_index,
                            &format!("bytes={position}-{segment_end}"),
                            downloaded,
                            segment_size
                        ),
                        describe_request_failure(&error)
                    ))
                })?
                else {
                    break;
                };
                // A body may overrun the range asked for; never write past it.
                let limit = segment_read_limit(position, segment_end, chunk.len());
                let available = &chunk[..limit];
                if available.is_empty() {
                    break;
                }

                let mut consumed = 0;
                while consumed < available.len() {
                    let slice = transfer_slice(
                        request.bandwidth.share(&request.download_id),
                        available.len() - consumed,
                    );
                    if !acquire_bandwidth(
                        request.bandwidth.clone(),
                        request.download_id.clone(),
                        slice as u64,
                        cancelled.clone(),
                    )
                    .await?
                    {
                        let _ = writer.finish();
                        return Err(TransportError::Cancelled);
                    }

                    writer
                        .write_at(
                            position + consumed as u64,
                            &available[consumed..consumed + slice],
                        )
                        .map_err(|error| {
                            TransportError::Network(format!(
                                "{} could not be written to disk at byte {}: {error}",
                                describe_segment(
                                    segment_index,
                                    &range_header,
                                    downloaded,
                                    segment_size
                                ),
                                position + consumed as u64
                            ))
                        })?;

                    consumed += slice;
                }
                position += available.len() as u64;
                downloaded += available.len() as u64;

                // Publish the in-place byte count so the caller persists the
                // part it has written so far.
                let _ = events.send(SegmentEvent::Progress(segment_index, downloaded));
            }

            if downloaded >= segment_size {
                break;
            }

            if retries < MAX_RETRIES {
                tracing::warn!(
                    download_id = request.download_id.as_str(),
                    segment = segment_index,
                    attempt = retries + 1,
                    range = %range_header,
                    downloaded,
                    segment_size,
                    "retrying a segment that ended early"
                );
                retries += 1;
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }

            let _ = writer.finish();
            return Err(TransportError::Network(format!(
                "{} stayed incomplete after {} attempts: {downloaded} of {segment_size} bytes",
                describe_segment(segment_index, &range_header, downloaded, segment_size),
                retries + 1
            )));
        }

        writer
            .finish()
            .map_err(|e| TransportError::Network(e.to_string()))?;
        Ok((downloaded, validator))
    }

    /// Fallback single-stream download (similar to HttpTransport).
    async fn download_single(
        &self,
        request: &TransferRequest,
        _probe: &ProbeResult,
        on_progress: &mut dyn FnMut(u64, Option<u64>),
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TransferOutcome, TransportError> {
        // Read the resume state before dropping the segment manifest. The
        // manifest, and any preallocated partial beside it, marks bytes that the
        // append layout must not resume; removing it first would hide that.
        let progress_path = self
            .storage
            .progress_path(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        let resume = self.resolve_resume(&request.destination)?;
        // Single-stream mode never resumes from segment progress; clear it so a
        // later parallel attempt does not trust stale offsets.
        SegmentProgress::remove(&progress_path).ok();
        let response = self
            .build_resume_request(request, &resume)
            .send()
            .await
            .map_err(|error| {
                TransportError::Network(format!(
                    "the request failed: {}",
                    describe_request_failure(&error)
                ))
            })?;

        let validated = match self.validate_response(request, response, &resume)? {
            Validated::Complete(outcome) => return Ok(outcome),
            Validated::Stream(validated) => validated,
        };

        self.persist_response_validator(&request.destination, validated.validator.as_deref())?;
        self.stream_body(request, validated, on_progress, cancelled)
            .await
    }

    /// Resolves the resume state from the partial file.
    fn resolve_resume(&self, destination: &Path) -> Result<Resume, TransportError> {
        let existing = self
            .storage
            .existing_len(destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        let validator = if existing > 0 {
            self.storage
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
        &self,
        request: &TransferRequest,
        resume: &Resume,
    ) -> reqwest::RequestBuilder {
        let mut builder = self.client.get(&request.url);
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
        &self,
        request: &TransferRequest,
        response: reqwest::Response,
        resume: &Resume,
    ) -> Result<Validated, TransportError> {
        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE && resume.existing > 0 {
            let current_validator = validator_from_headers(response.headers());
            if validators_conflict(resume.validator.as_deref(), current_validator.as_deref()) {
                self.storage
                    .reset(&request.destination)
                    .map_err(|e| TransportError::Network(e.to_string()))?;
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
                    PartialLayout::Append,
                )?;
                return Ok(Validated::Complete(outcome));
            }
            self.storage
                .reset(&request.destination)
                .map_err(|e| TransportError::Network(e.to_string()))?;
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
                .map_err(|e| TransportError::Network(e.to_string()))?;
            return Err(TransportError::Network(
                "remote file changed since the partial download started".to_owned(),
            ));
        }
        let header_extension = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(crate::application::media::content_type_extension)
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
                    .map_err(|e| TransportError::Network(e.to_string()))?;
                return Err(TransportError::Network(
                    "resume response does not start at the requested offset".to_owned(),
                ));
            }
            Ok(resume.existing)
        } else {
            self.storage
                .reset(&request.destination)
                .map_err(|e| TransportError::Network(e.to_string()))?;
            Ok(0)
        }
    }

    /// Persists the response validator for the next resume.
    fn persist_response_validator(
        &self,
        destination: &Path,
        validator: Option<&str>,
    ) -> Result<(), TransportError> {
        self.storage
            .save_resume_validator(destination, validator)
            .map_err(|e| TransportError::Network(e.to_string()))
    }

    /// Streams the body into the partial file.
    async fn stream_body(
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
        let mut writer = self
            .storage
            .open_writer(&request.destination)
            .map_err(|e| TransportError::Network(e.to_string()))?;
        let mut throttle = ProgressThrottle::new(PROGRESS_INTERVAL);
        request.bandwidth.begin(&request.download_id);
        let _bandwidth =
            BandwidthGuard::new(request.bandwidth.clone(), request.download_id.clone());
        // The caller's closure is not `Send`; a local flag lets a blocking
        // bandwidth wait run off the worker. A slice already granted finishes
        // first, which bounds pause latency to one limiter window.
        let stopped = Arc::new(AtomicBool::new(false));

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
            self.publish_completed_file(
                request,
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
    fn publish_completed_file(
        &self,
        request: &TransferRequest,
        downloaded: u64,
        total: Option<u64>,
        extension: Option<String>,
        layout: PartialLayout,
    ) -> Result<TransferOutcome, TransportError> {
        let destination = self
            .storage
            .finalize(&request.destination, layout)
            .map_err(|e| TransportError::Network(e.to_string()))?;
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

/// A response accepted for streaming.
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
    Stream(ValidatedResponse),
    Complete(TransferOutcome),
}

/// Ends bandwidth sharing when the transfer finishes.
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

/// Splits `total_size` bytes into at most `segment_count` inclusive ranges.
///
/// Every byte of the file belongs to exactly one range, so the parts can be
/// written straight into one preallocated file with no merge step.
fn segment_ranges(total_size: u64, segment_count: usize) -> Vec<(u64, u64)> {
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
fn segment_len(start: u64, end: u64) -> u64 {
    if end < start {
        return 0;
    }
    end - start + 1
}

/// Pause that rate limiting imposes on every segment of one transfer.
///
/// One segment seeing `429` must hold back the others too: sixteen segments each
/// retrying on their own would keep the burst that caused the refusal.
struct RetryGate {
    until: std::sync::Mutex<Option<Instant>>,
}

impl RetryGate {
    fn shared() -> Arc<Self> {
        Arc::new(Self {
            until: std::sync::Mutex::new(None),
        })
    }

    /// Holds every segment back until the wait ends, or returns false when the
    /// transfer was cancelled while waiting.
    async fn wait(&self, cancelled: &AtomicBool) -> bool {
        loop {
            let deadline = *self
                .until
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(deadline) = deadline else {
                return true;
            };
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            if cancelled.load(Ordering::SeqCst) {
                return false;
            }
            tokio::time::sleep((deadline - now).min(POLL_INTERVAL)).await;
        }
    }

    /// Makes every segment wait at least `wait` from now.
    fn back_off(&self, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut until = self
            .until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if until.is_none_or(|current| current < deadline) {
            *until = Some(deadline);
        }
    }
}

/// Reads `Retry-After` as whole seconds.
///
/// The HTTP-date form is ignored on purpose: the local backoff already covers it
/// and parsing dates would add a dependency for a rare header shape.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// Delay before retry number `attempt` (1-based), doubling and then capped.
fn retry_delay(attempt: usize) -> Duration {
    let doublings = attempt.saturating_sub(1).min(4) as u32;
    RETRY_DELAY
        .saturating_mul(1 << doublings)
        .min(MAX_RETRY_DELAY)
}

/// Returns true for request failures worth another attempt.
///
/// A reset, a refused connect or a timeout says nothing about the file, so the
/// segment keeps its bytes and tries again. A builder or decode error is not
/// transient and fails at once.
fn is_retryable_request_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_request() || error.is_timeout() || error.is_body()
}

/// Persists the segment manifest, surfacing a failed write instead of ignoring it.
fn save_progress(progress: &SegmentProgress, path: &Path) -> Result<(), TransportError> {
    progress.save(path).map_err(TransportError::from)
}

/// Names one segment in a message: index, requested range and progress.
fn describe_segment(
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

/// Stops and joins every segment task, reporting a panic as a transport error.
///
/// The coordinator aborts before returning on every path so no segment can keep
/// writing after the caller saw the result.
async fn stop_segment_tasks(tasks: &mut JoinSet<()>) -> Result<(), TransportError> {
    tasks.abort_all();
    let mut panicked = false;
    while let Some(joined) = tasks.join_next().await {
        if joined.is_err_and(|error| error.is_panic()) {
            panicked = true;
        }
    }
    if panicked {
        return Err(TransportError::Network(
            "a download worker terminated unexpectedly".to_owned(),
        ));
    }
    Ok(())
}

/// Waits for `bytes` of bandwidth without parking a runtime worker.
///
/// The limiter blocks its caller, so it runs on the blocking pool while a limit
/// is set. With no limit it acquires without locking and needs no offload.
async fn acquire_bandwidth(
    limiter: Arc<dyn BandwidthLimiter>,
    download: DownloadId,
    bytes: u64,
    cancelled: Arc<AtomicBool>,
) -> Result<bool, TransportError> {
    if limiter.share(&download) == 0 {
        return Ok(!cancelled.load(Ordering::SeqCst));
    }
    tokio::task::spawn_blocking(move || {
        limiter.acquire(&download, bytes, &|| cancelled.load(Ordering::SeqCst))
    })
    .await
    .map_err(|error| TransportError::Network(format!("bandwidth limiter stopped: {error}")))
}

/// Worker threads driving every socket in this transport.
fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map_or(MAX_WORKER_THREADS, |count| {
            count.get().min(MAX_WORKER_THREADS)
        })
        .max(2)
}

/// Rejects a result set unless every segment reported and reached its size.
fn verify_segments(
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

/// Returns true when a failed parallel transfer may safely restart as one stream.
///
/// Only a server that refuses or mis-serves byte ranges makes the parallel
/// strategy unusable. Any other failure keeps the partial file and its manifest,
/// so a later attempt resumes the same parallel session from its bytes.
fn fallback_is_safe(error: &TransportError) -> bool {
    match error {
        TransportError::RangeIgnored | TransportError::RangeMismatch => true,
        // A 4xx on a ranged request, including 416 when the validator or the
        // size changed, means the server will not serve the parts asked for.
        // A rate limit or a request timeout says the opposite: the parts are
        // fine, the server wants a slower pace, so the parallel session and its
        // manifest survive instead of becoming one more request burst.
        TransportError::HttpStatus(status) => {
            (400..500).contains(status) && !RETRYABLE_STATUSES.contains(status)
        }
        TransportError::Network(_) | TransportError::Cancelled | TransportError::RateLimited => {
            false
        }
    }
}

/// Returns true when a source is safe to split into parallel parts.
fn should_use_parallel(size: Option<u64>, supports_ranges: bool, segment_count: usize) -> bool {
    supports_ranges && segment_count > 1 && size.is_some_and(|size| size > 1024 * 1024)
}

fn transfer_slice(share: u64, remaining: usize) -> usize {
    const MAX_SLICE: usize = 16 * 1024;
    if share == 0 {
        return remaining.min(MAX_SLICE);
    }
    remaining.min(MAX_SLICE).min(share as usize).max(1)
}

fn resume_is_complete(headers: &reqwest::header::HeaderMap, existing: u64) -> bool {
    existing > 0
        && headers
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(|v| parse_content_range_total(Some(v)))
            == Some(existing)
}

fn validators_conflict(previous: Option<&str>, current: Option<&str>) -> bool {
    matches!((previous, current), (Some(previous), Some(current)) if previous != current)
}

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
    parse_content_range_bounds(value).map(|(start, _)| start)
}

/// Parses the served bounds from a `Content-Range: bytes <start>-<end>/<total>`.
fn parse_content_range_bounds(value: &str) -> Option<(u64, u64)> {
    let (unit, range) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (start, rest) = range.split_once('-')?;
    let (end, _) = rest.split_once('/')?;
    Some((start.trim().parse().ok()?, end.trim().parse().ok()?))
}

/// Caps one response read so it never crosses the end of this segment.
fn segment_read_limit(position: u64, segment_end: u64, buffer_len: usize) -> usize {
    let owed = (segment_end + 1).saturating_sub(position);
    owed.min(buffer_len as u64) as usize
}

fn parse_content_range_total(value: Option<&str>) -> Option<u64> {
    value.and_then(|v| {
        let (_, total) = v.rsplit_once('/')?;
        total.trim().parse().ok()
    })
}

fn response_total(headers: &reqwest::header::HeaderMap, offset: u64) -> Option<u64> {
    if let Some(value) = headers
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|v| parse_content_range_total(Some(v)))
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

fn metadata_from_headers(headers: &reqwest::header::HeaderMap) -> SourceMetadata {
    SourceMetadata {
        size_bytes: None,
        file_name: headers
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok())
            .and_then(content_disposition_file_name),
        extension: headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(crate::application::media::content_type_extension)
            .map(str::to_owned),
    }
}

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
                let decoded =
                    percent_encoding::percent_decode_str(encoded_value).decode_utf8_lossy();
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

fn extract_hash(headers: &reqwest::header::HeaderMap) -> Option<String> {
    // Try to extract hash from Content-SHA256 or similar headers
    headers
        .get("content-sha256")
        .or_else(|| headers.get("x-content-sha256"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

impl ParallelHttpTransport {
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
        let probe = self.probe(&request.url).await?;

        // Parallel mode needs range support, a reported size, more than one part
        // and a file large enough to be worth splitting.
        if !should_use_parallel(probe.size, probe.supports_ranges, request.segment_count) {
            return self
                .download_single(request, &probe, on_progress, cancelled)
                .await;
        }

        match self
            .download_parallel(request, &probe, on_progress, cancelled)
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) if fallback_is_safe(&error) => {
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
                self.download_single(request, &probe, on_progress, cancelled)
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
        let probe = self.runtime.block_on(self.probe(url))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FsStorage;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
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
    fn worker_panic_is_reported_instead_of_success() {
        let runtime = test_runtime();
        let mut tasks: JoinSet<()> = JoinSet::new();

        let result = runtime.block_on(async {
            tasks.spawn(async { panic!("worker failure") });
            // Let the task run so its panic is recorded before the drain.
            tokio::time::sleep(Duration::from_millis(10)).await;
            stop_segment_tasks(&mut tasks).await
        });

        assert!(result.is_err());
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime")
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
        assert!(should_use_parallel(Some(2 * 1024 * 1024), true, 4));
        assert!(!should_use_parallel(Some(2 * 1024 * 1024), false, 4));
        assert!(!should_use_parallel(None, true, 4));
        assert!(!should_use_parallel(Some(2 * 1024 * 1024), true, 1));
        assert!(!should_use_parallel(Some(1024), true, 4));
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
        let mut progress = SegmentProgress::new(body.len() as u64, 4);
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
        let mut progress = SegmentProgress::new(body.len() as u64, 4);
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
        let mut progress = SegmentProgress::new(1000, 4);
        progress.update_segment(0, 250);
        progress.update_segment(1, 100);
        let path = FsStorage::progress_path(&destination).expect("progress path");
        progress.save(&path).expect("save");

        let loaded = SegmentProgress::load(&path)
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
        let saved =
            SegmentProgress::load(&FsStorage::progress_path(&destination).expect("progress path"))
                .expect("load")
                .expect("manifest saved on the cancel path");
        assert!(saved.total_downloaded() > 0);
        assert!(saved.total_downloaded() < body.len() as u64);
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
    fn segment_request_rejects_a_full_body_response() {
        let body = vec![7_u8; 64];
        let server = RangeServer::start(body, false, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("partial.bin");

        let result = download_one_segment(&server, &destination, (0, 9));

        // The whole body must never be written at the segment offset.
        assert_eq!(result, Err(TransportError::RangeIgnored));
    }

    #[test]
    fn segment_request_rejects_a_range_that_extends_past_the_segment() {
        let body: Vec<u8> = (0..64).map(|i| i as u8).collect();
        let server = RangeServer::start_overlong(body);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("partial.bin");

        let result = download_one_segment(&server, &destination, (0, 9));

        assert_eq!(result, Err(TransportError::RangeMismatch));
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
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
    }

    #[test]
    fn a_retryable_segment_failure_keeps_its_progress_for_resume() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start_truncating(body.clone());
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("truncated.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let result = transport.download(&request, &mut |_, _| {}, &|| false);

        // The transient failure is the real one, not a fallback's second error.
        match result {
            Err(TransportError::Network(message)) => {
                assert!(message.contains("segment "), "{message}");
                assert!(message.contains("failed while receiving"), "{message}");
            }
            other => panic!("expected a network failure, got {other:?}"),
        }
        let progress_path = FsStorage::progress_path(&destination).expect("progress path");
        let saved = SegmentProgress::load(&progress_path)
            .expect("load")
            .expect("manifest kept for the next attempt");
        assert!(saved.total_downloaded() > 0);
        assert!(saved.total_downloaded() < body.len() as u64);
        assert!(FsStorage::random_access_path(&destination)
            .expect("random access path")
            .exists());
    }

    #[test]
    fn a_rate_limited_segment_backs_off_and_finishes_the_download() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let hits = Arc::new(Mutex::new(Vec::new()));
        // Two parts are refused once each with `Retry-After: 0`, so the retry is
        // immediate and the transfer still finishes inside the retry budget.
        let server =
            RangeServer::start_refusing(body.clone(), vec![429, 429], Some("0"), Arc::clone(&hits));
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("rate-limited.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let outcome = transport
            .download(&request, &mut |_, _| {}, &|| false)
            .expect("the retry should finish the download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
        // The refused parts were asked for again.
        let retried: Vec<(u64, u64)> = server
            .hits()
            .into_iter()
            .filter(|(start, _)| *start > 0)
            .collect();
        assert!(!retried.is_empty(), "a part was retried");
    }

    #[test]
    fn a_persistent_rate_limit_is_reported_without_resetting_the_parts() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let server =
            RangeServer::start_refusing(body.clone(), vec![429; 40], Some("0"), Arc::clone(&hits));
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("persistent.bin");
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 4);

        let result = transport.download(&request, &mut |_, _| {}, &|| false);

        assert_eq!(result, Err(TransportError::RateLimited));
        // The manifest survives, so the next attempt resumes the same session.
        let progress_path = FsStorage::progress_path(&destination).expect("progress path");
        assert!(SegmentProgress::load(&progress_path)
            .expect("load")
            .is_some());
    }

    #[test]
    fn retry_after_reads_only_whole_seconds() {
        assert_eq!(
            retry_after(&headers(&[("retry-after", "5")])),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            retry_after(&headers(&[("retry-after", "0")])),
            Some(Duration::ZERO)
        );
        // The HTTP-date form is deliberately ignored.
        assert_eq!(
            retry_after(&headers(&[(
                "retry-after",
                "Wed, 21 Oct 2015 07:28:00 GMT"
            )])),
            None
        );
        assert_eq!(retry_after(&headers(&[])), None);
    }

    #[test]
    fn retry_delay_doubles_and_then_stops_growing() {
        assert_eq!(retry_delay(1), RETRY_DELAY);
        assert_eq!(retry_delay(2), Duration::from_secs(4));
        assert_eq!(retry_delay(3), Duration::from_secs(8));
        assert_eq!(retry_delay(99), MAX_RETRY_DELAY);
    }

    #[test]
    fn a_cooldown_holds_a_segment_until_the_deadline() {
        let runtime = test_runtime();
        let gate = RetryGate::shared();
        gate.back_off(Duration::from_millis(20));
        let started = Instant::now();

        let allowed = runtime.block_on(gate.wait(&AtomicBool::new(false)));

        assert!(allowed);
        assert!(started.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn a_cancelled_segment_leaves_the_cooldown_at_once() {
        let runtime = test_runtime();
        let gate = RetryGate::shared();
        gate.back_off(Duration::from_secs(30));
        let started = Instant::now();

        let allowed = runtime.block_on(gate.wait(&AtomicBool::new(true)));

        assert!(!allowed);
        assert!(started.elapsed() < Duration::from_secs(5));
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
        assert_eq!(parse_content_range_bounds("bytes 10-19/60"), Some((10, 19)));
        assert_eq!(parse_content_range_bounds("bytes */60"), None);
    }

    /// Runs one segment request directly against a local server.
    fn download_one_segment(
        server: &RangeServer,
        destination: &Path,
        segment: (u64, u64),
    ) -> Result<(u64, Option<String>), TransportError> {
        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, destination, 4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
        transport
            .runtime
            .block_on(ParallelHttpTransport::download_segment(
                &transport.client,
                &request,
                &storage,
                destination,
                0,
                segment.0,
                segment.1,
                0,
                None,
                cancelled,
                &RetryGate::shared(),
                &events,
            ))
    }

    /// Serves a body over HTTP/1.1, optionally honouring byte ranges.
    struct RangeServer {
        url: String,
        stop: Arc<AtomicBool>,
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
            let stop = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stop);
            let body = Arc::new(body);
            let hits_for_thread = Arc::clone(&hits);
            let plan_for_thread = Arc::clone(&plan);
            let handle = std::thread::spawn(move || {
                while !flag.load(Ordering::SeqCst) {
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
            self.stop.store(true, Ordering::SeqCst);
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

    #[test]
    fn preallocated_file_is_written_at_absolute_offsets() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("offset.bin");
        let storage = FsStorage;
        {
            let mut writer = storage.preallocate(&destination, 8).expect("preallocate");
            writer.write_at(4, b"bbbb").expect("write second half");
            writer.write_at(0, b"aaaa").expect("write first half");
            writer.finish().expect("finish");
        }
        let partial = FsStorage::random_access_path(&destination).expect("partial");
        let contents = std::fs::read(partial).expect("read");
        assert_eq!(contents, b"aaaabbbb");
    }

    #[test]
    fn single_stream_never_resumes_a_preallocated_partial() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("legacy.bin");

        // A paused parallel download from an older build left a sparse `.part`
        // at its full size and the manifest that describes it.
        std::fs::write(
            FsStorage::partial_path(&destination).expect("partial"),
            vec![0_u8; body.len()],
        )
        .expect("sparse partial");
        let mut progress = SegmentProgress::new(body.len() as u64, 4);
        progress.update_segment(0, (body.len() / 4) as u64);
        progress
            .save(&FsStorage::progress_path(&destination).expect("progress path"))
            .expect("save");

        let transport = ParallelHttpTransport::new(Arc::new(FsStorage)).expect("transport");
        let request = test_request(&server.url, &destination, 1);
        let probe = ProbeResult {
            size: Some(body.len() as u64),
            supports_ranges: true,
            file_name: None,
            extension: None,
            expected_hash: None,
        };

        let outcome = transport
            .runtime
            .block_on(transport.download_single(&request, &probe, &mut |_, _| {}, &|| false))
            .expect("download");

        // Still a 416-triggered publish would rename the sparse file and report
        // success, so the bytes themselves must match the source.
        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(std::fs::read(&destination).expect("read"), body);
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
            parse_content_range_total(headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok())),
            Some(2048)
        );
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
    fn stopping_segment_tasks_ends_every_writer() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("stopped.bin");
        std::fs::write(&destination, b"").expect("create");
        let runtime = test_runtime();
        let mut tasks: JoinSet<()> = JoinSet::new();
        let path = destination.clone();

        runtime.block_on(async {
            tasks.spawn(async move {
                // One write, then an await point an abort can reach. A task that
                // survived the drain would write again after the caller returned.
                std::fs::write(&path, b"one").expect("write");
                tokio::time::sleep(Duration::from_secs(60)).await;
                std::fs::write(&path, b"two").expect("write");
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            stop_segment_tasks(&mut tasks).await.expect("stop");
        });

        assert_eq!(std::fs::read(&destination).expect("read"), b"one");
    }

    #[test]
    fn worker_count_stays_within_the_parallel_bounds() {
        assert!((2..=MAX_WORKER_THREADS).contains(&worker_count()));
    }

    #[test]
    fn unlimited_bandwidth_skips_the_limiter() {
        let runtime = test_runtime();
        let calls = Arc::new(Mutex::new(0));
        let limiter = Arc::new(FixedShareLimiter {
            share: 0,
            grant: false,
            calls: Arc::clone(&calls),
        });

        let granted = runtime
            .block_on(acquire_bandwidth(
                limiter,
                DownloadId::from_generated("limiter-test"),
                1024,
                Arc::new(AtomicBool::new(false)),
            ))
            .expect("acquire");

        assert!(granted);
        assert_eq!(*calls.lock().expect("calls"), 0);
    }

    #[test]
    fn limited_bandwidth_waits_off_the_worker_and_reports_a_denial() {
        let runtime = test_runtime();
        let calls = Arc::new(Mutex::new(0));
        let limiter = Arc::new(FixedShareLimiter {
            share: 4096,
            grant: false,
            calls: Arc::clone(&calls),
        });

        let granted = runtime
            .block_on(acquire_bandwidth(
                limiter,
                DownloadId::from_generated("limiter-test"),
                1024,
                Arc::new(AtomicBool::new(false)),
            ))
            .expect("acquire");

        assert!(!granted);
        assert_eq!(*calls.lock().expect("calls"), 1);
    }

    #[test]
    fn limited_bandwidth_reports_a_grant() {
        let runtime = test_runtime();
        let calls = Arc::new(Mutex::new(0));
        let limiter = Arc::new(FixedShareLimiter {
            share: 4096,
            grant: true,
            calls: Arc::clone(&calls),
        });

        let granted = runtime
            .block_on(acquire_bandwidth(
                limiter,
                DownloadId::from_generated("limiter-test"),
                1024,
                Arc::new(AtomicBool::new(false)),
            ))
            .expect("acquire");

        assert!(granted);
        assert_eq!(*calls.lock().expect("calls"), 1);
    }

    /// Limiter that reports a fixed share and records how often it was asked.
    struct FixedShareLimiter {
        share: u64,
        grant: bool,
        calls: Arc<Mutex<u32>>,
    }

    impl BandwidthLimiter for FixedShareLimiter {
        fn begin(&self, _: &DownloadId) {}
        fn end(&self, _: &DownloadId) {}
        fn share(&self, _: &DownloadId) -> u64 {
            self.share
        }
        fn acquire(&self, _: &DownloadId, _: u64, _: &dyn Fn() -> bool) -> bool {
            *self.calls.lock().expect("calls") += 1;
            self.grant
        }
        fn set_limit(&self, _: u64) {}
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

    #[allow(dead_code)]
    fn destination_in(directory: &tempfile::TempDir) -> PathBuf {
        directory.path().join("file.bin")
    }
}
