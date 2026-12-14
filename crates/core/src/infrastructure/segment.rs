//! Parallel segment download implementation.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_RANGE, IF_RANGE, RANGE};
use reqwest::StatusCode;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::application::ports::{
    DownloadStorage, PartialLayout, TransferOutcome, TransferRequest, TransportError,
};
use crate::infrastructure::progress_throttle::{report_slice_progress, ProgressThrottle};
use crate::infrastructure::segment_progress::{compute_sha256, SegmentProgress};

use super::bandwidth::{acquire_bandwidth, BandwidthGuard};
use super::http_headers::{parse_content_range_bounds, validator_from_headers};
use super::retry::RetryGate;
use super::retry::{is_retryable_request_error, retry_after, retry_delay};
use super::segment_utils::{
    describe_segment, save_progress, segment_len, segment_ranges, verify_segments,
};

const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MAX_RETRIES: usize = 3;
const MAX_RATE_LIMIT_RETRIES: usize = 6;
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// Message sent from a segment task to the coordinating future.
enum SegmentEvent {
    /// Bytes written for one segment so far.
    Progress(usize, u64),
    /// The segment finished, with its final byte count and validator.
    Finished(usize, Result<(u64, Option<String>), TransportError>),
}

/// Downloads using parallel segments.
pub(super) async fn download_parallel(
    client: &reqwest::Client,
    storage: &Arc<dyn DownloadStorage>,
    request: &TransferRequest,
    probe: &super::probe::ProbeResult,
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
    let progress_path = storage
        .progress_path(&request.destination)
        .map_err(|e| TransportError::Network(e.to_string()))?;
    let partial_len = storage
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
        Some(stored) if stored.is_resumable(total_size, &expected_segments, partial_len) => stored,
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
    storage
        .preallocate(&request.destination, total_size)?
        .finish()?;

    // Cancellation reaches the segment tasks as a flag: the caller's closure
    // is not `Send`, so the coordinator observes it and publishes the flag.
    let cancelled_flag = Arc::new(AtomicBool::new(false));
    let gate = RetryGate::shared();
    let request = Arc::new(request.clone());
    // One registration per transfer, not per worker: every segment clones it,
    // and the last owner drops it after the coordinator stops all of them.
    let bandwidth = BandwidthGuard::new(request.bandwidth.clone(), request.download_id.clone());
    let client = client.clone();
    let (events, mut received) = mpsc::unbounded_channel();

    let mut tasks: JoinSet<()> = JoinSet::new();
    for (segment_index, (segment_start, segment_end)) in ranges.into_iter().enumerate() {
        let request = request.clone();
        let client = client.clone();
        let cancelled_flag = cancelled_flag.clone();
        let gate = Arc::clone(&gate);
        let bandwidth = bandwidth.clone();
        let events = events.clone();
        let storage = storage.clone();
        let destination = request.destination.clone();
        let initial_downloaded = progress.segment_downloaded(segment_index);
        let validator = progress.get_validator(segment_index).cloned();

        tasks.spawn(async move {
            // Keep this worker's clone alive for the whole segment. The
            // coordinator's clone ends the registration once every worker stopped.
            let _worker = bandwidth;
            let result = download_segment(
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
    publish_completed_file(
        request,
        Arc::clone(storage),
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
    client: &reqwest::Client,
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
    events: &mpsc::UnboundedSender<SegmentEvent>,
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
                let detail = super::segment_utils::describe_request_failure(&error);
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
            let wait = retry_after(response.headers()).unwrap_or_else(|| retry_delay(retries + 1));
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
        let range_matches = served_range
            .is_some_and(|(start, end)| start == range_start && end >= start && end <= segment_end);
        if status != StatusCode::PARTIAL_CONTENT || !range_matches {
            let _ = writer.finish();
            return Err(TransportError::RangeMismatch);
        }

        if let Some(current) = validator_from_headers(response.headers()) {
            validator = Some(current);
        }

        // The transfer's registration is owned by the coordinator and cloned
        // here. Dropping this worker's guard must not unregister the download
        // while other segments are still writing.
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
                    super::segment_utils::describe_request_failure(&error)
                ))
            })?
            else {
                break;
            };
            // A body may overrun the range asked for; never write past it.
            let limit =
                super::segment_utils::segment_read_limit(position, segment_end, chunk.len());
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

/// Publishes the completed file of the layout that wrote it.
fn publish_completed_file(
    request: Arc<TransferRequest>,
    storage: Arc<dyn DownloadStorage>,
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

/// Caps one write slice so a slow share cannot hold a whole buffer read.
fn transfer_slice(share: u64, remaining: usize) -> usize {
    const MAX_SLICE: usize = 16 * 1024;
    if share == 0 {
        return remaining.min(MAX_SLICE);
    }
    remaining.min(MAX_SLICE).min(share as usize).max(1)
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
    use std::sync::atomic::{AtomicUsize, Ordering};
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
    fn downloads_a_large_file_in_parallel_parts() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("parallel.bin");
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);
        let mut progress = Vec::new();

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_parallel(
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
                    &mut |offset, total| progress.push((offset, total)),
                    &|| false,
                )
                .await
            })
            .expect("download");

        assert_eq!(outcome.downloaded, body.len() as u64);
        assert_eq!(outcome.total, Some(body.len() as u64));
        let written = std::fs::read(&destination).expect("read");
        assert_eq!(written, body);
        assert!(progress
            .iter()
            .any(|(offset, _)| *offset == body.len() as u64));
    }

    /// Counters shared by the counting limiter.
    #[derive(Default)]
    struct Counters {
        begins: AtomicUsize,
        ends: AtomicUsize,
        active: AtomicUsize,
    }

    /// Limiter that counts registrations and still allows every request.
    #[derive(Default)]
    struct CountingBandwidth {
        counters: Arc<Counters>,
    }

    impl CountingBandwidth {
        fn with_counters() -> (Arc<dyn BandwidthLimiter>, Arc<Counters>) {
            let counters = Arc::new(Counters::default());
            let limiter: Arc<dyn BandwidthLimiter> = Arc::new(Self {
                counters: Arc::clone(&counters),
            });
            (limiter, counters)
        }
    }

    impl BandwidthLimiter for CountingBandwidth {
        fn begin(&self, _: &DownloadId) {
            self.counters.begins.fetch_add(1, Ordering::SeqCst);
            self.counters.active.fetch_add(1, Ordering::SeqCst);
        }
        fn end(&self, _: &DownloadId) {
            self.counters.ends.fetch_add(1, Ordering::SeqCst);
            self.counters.active.fetch_sub(1, Ordering::SeqCst);
        }
        fn share(&self, _: &DownloadId) -> u64 {
            0
        }
        fn acquire(&self, _: &DownloadId, _: u64, _: &dyn Fn() -> bool) -> bool {
            true
        }
        fn set_limit(&self, _: u64) {}
    }

    #[test]
    fn parallel_download_registers_the_transfer_once() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("registered.bin");
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let (limiter, counters) = CountingBandwidth::with_counters();
        let request = TransferRequest {
            url: server.url.clone(),
            destination,
            segment_count: 4,
            download_id: DownloadId::from_generated("parallel-register"),
            bandwidth: limiter,
        };

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_parallel(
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
        assert_eq!(
            counters.begins.load(Ordering::SeqCst),
            1,
            "one registration per transfer"
        );
        assert_eq!(counters.ends.load(Ordering::SeqCst), 1, "one release");
        assert_eq!(counters.active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn parallel_progress_updates_are_coalesced() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("coalesced.bin");
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);
        let mut progress = Vec::new();

        let runtime = test_runtime();
        runtime
            .block_on(async {
                super::download_parallel(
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
                    &mut |offset, total| progress.push((offset, total)),
                    &|| false,
                )
                .await
            })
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

        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_parallel(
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

        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_parallel(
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
    fn corrupt_progress_manifest_does_not_block_a_download() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start(body.clone(), true, true);
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("corrupt.bin");
        let progress = FsStorage::progress_path(&destination).expect("progress path");
        std::fs::write(&progress, b"not json").expect("write manifest");

        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_parallel(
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
    fn a_retryable_segment_failure_keeps_its_progress_for_resume() {
        let body: Vec<u8> = (0..(2 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(2654435761) >> 16) as u8)
            .collect();
        let server = RangeServer::start_truncating(body.clone());
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("truncated.bin");
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let result = runtime.block_on(async {
            super::download_parallel(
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
        });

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
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let outcome = runtime
            .block_on(async {
                super::download_parallel(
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
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, &destination, 4);

        let runtime = test_runtime();
        let result = runtime.block_on(async {
            super::download_parallel(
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
        });

        assert_eq!(result, Err(TransportError::RateLimited));
        // The manifest survives, so the next attempt resumes the same session.
        let progress_path = FsStorage::progress_path(&destination).expect("progress path");
        assert!(SegmentProgress::load(&progress_path)
            .expect("load")
            .is_some());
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

    /// Runs one segment request directly against a local server.
    fn download_one_segment(
        server: &RangeServer,
        destination: &Path,
        segment: (u64, u64),
    ) -> Result<(u64, Option<String>), TransportError> {
        let storage: Arc<dyn DownloadStorage> = Arc::new(FsStorage);
        let request = test_request(&server.url, destination, 4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (events, _receiver) = mpsc::unbounded_channel();
        let bandwidth = BandwidthGuard::new(request.bandwidth.clone(), request.download_id.clone());
        test_runtime().block_on(async {
            // Hold this worker's registration for the whole segment.
            let _worker = bandwidth;
            download_segment(
                &reqwest::Client::new(),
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
            )
            .await
        })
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

        #[allow(dead_code)]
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
}
