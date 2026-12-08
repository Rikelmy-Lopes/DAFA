//! Blocking HTTP transport with range-based resume and cancellation.

use std::io::Read;
use std::sync::Arc;

use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE};
use reqwest::StatusCode;

use crate::application::media::{content_type_extension, sniff_image_extension};
use crate::application::ports::{
    DownloadStorage, DownloadTransport, TransferOutcome, TransferRequest, TransportError,
};

const CHUNK_SIZE: usize = 64 * 1024;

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
        let mut status = response.status();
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

        let total = response_total(&response, offset);
        let mut extension = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(content_type_extension)
            .map(str::to_owned);
        let mut buffer = vec![0_u8; CHUNK_SIZE];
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
            self.storage
                .append(&request.destination, &buffer[..read])
                .map_err(transport_storage)?;
            offset += read as u64;
            on_progress(offset, total);
        }
        status = response.status();
        if status == StatusCode::PARTIAL_CONTENT || status.is_success() {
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

fn response_total(response: &reqwest::blocking::Response, offset: u64) -> Option<u64> {
    if let Some(value) = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range_total)
    {
        return Some(value);
    }
    let length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())?;
    let ranges = response
        .headers()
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
}
