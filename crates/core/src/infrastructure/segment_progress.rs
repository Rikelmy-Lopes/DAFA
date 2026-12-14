//! Segment progress tracking for parallel downloads.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::application::ports::StorageError;

/// Tracks download progress for each segment.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SegmentProgress {
    /// Total file size.
    pub total_size: u64,
    /// Progress for each segment (segment_index -> bytes_downloaded).
    pub segments: HashMap<usize, u64>,
    /// Validator for each segment (ETag or Last-Modified).
    pub validators: HashMap<usize, String>,
    /// SHA256 hash of the complete file for integrity verification.
    pub expected_hash: Option<String>,
}

impl SegmentProgress {
    /// Creates a new segment progress tracker.
    pub fn new(total_size: u64, segment_count: usize) -> Self {
        let mut segments = HashMap::new();
        for i in 0..segment_count {
            segments.insert(i, 0);
        }
        Self {
            total_size,
            segments,
            validators: HashMap::new(),
            expected_hash: None,
        }
    }

    /// Returns true when this progress still describes the partial file on disk.
    ///
    /// The manifest names the layout it expects, but it outlives the partial file
    /// whenever cleanup is skipped. Trust it only when the recorded total size and
    /// segment count match this run, no segment claims more than its share, and the
    /// partial file is present at its full preallocated size.
    pub fn is_resumable(&self, total_size: u64, segment_lengths: &[u64], partial_len: u64) -> bool {
        if self.total_size != total_size
            || partial_len != total_size
            || self.segments.len() != segment_lengths.len()
        {
            return false;
        }
        segment_lengths.iter().enumerate().all(|(index, length)| {
            self.segments
                .get(&index)
                .is_some_and(|downloaded| downloaded <= length)
        })
    }

    /// Loads segment progress from disk.
    pub fn load(path: &Path) -> Result<Option<Self>, StorageError> {
        match fs::read_to_string(path) {
            Ok(content) => {
                let progress: Self =
                    serde_json::from_str(&content).map_err(|e| StorageError::Io(e.to_string()))?;
                Ok(Some(progress))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StorageError::Io(e.to_string())),
        }
    }

    /// Saves segment progress to disk.
    pub fn save(&self, path: &Path) -> Result<(), StorageError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| StorageError::Io(e.to_string()))?;
        }
        let content =
            serde_json::to_string_pretty(self).map_err(|e| StorageError::Io(e.to_string()))?;
        fs::write(path, content).map_err(|e| StorageError::Io(e.to_string()))
    }

    /// Removes the segment progress file.
    pub fn remove(path: &Path) -> Result<(), StorageError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StorageError::Io(e.to_string())),
        }
    }

    /// Returns the number of bytes downloaded for a segment.
    pub fn segment_downloaded(&self, segment_index: usize) -> u64 {
        self.segments.get(&segment_index).copied().unwrap_or(0)
    }

    /// Updates the progress for a segment.
    pub fn update_segment(&mut self, segment_index: usize, downloaded: u64) {
        self.segments.insert(segment_index, downloaded);
    }

    /// Returns the total bytes downloaded across all segments.
    pub fn total_downloaded(&self) -> u64 {
        self.segments.values().sum()
    }

    /// Sets the validator for a segment.
    pub fn set_validator(&mut self, segment_index: usize, validator: String) {
        self.validators.insert(segment_index, validator);
    }

    /// Gets the validator for a segment.
    pub fn get_validator(&self, segment_index: usize) -> Option<&String> {
        self.validators.get(&segment_index)
    }

    /// Sets the expected SHA256 hash for integrity verification.
    pub fn set_expected_hash(&mut self, hash: String) {
        self.expected_hash = Some(hash);
    }
}

/// Computes the SHA256 hash of a file.
pub fn compute_sha256(path: &Path) -> Result<String, StorageError> {
    use sha2::{Digest, Sha256};
    let mut file = fs::File::open(path).map_err(|e| StorageError::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 8192];
    loop {
        let n = std::io::Read::read(&mut file, &mut buffer)
            .map_err(|e| StorageError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Computes the SHA256 hash of bytes.
#[cfg(test)]
fn compute_sha256_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::storage::FsStorage;
    use tempfile::tempdir;

    fn progress_path(destination: &Path) -> std::path::PathBuf {
        FsStorage::progress_path(destination).expect("progress path")
    }

    #[test]
    fn segment_progress_round_trip() {
        let dir = tempdir().unwrap();
        let destination = dir.path().join("test.bin");
        let path = progress_path(&destination);

        let mut progress = SegmentProgress::new(1000, 4);
        progress.update_segment(0, 250);
        progress.update_segment(1, 100);
        progress.set_validator(0, "\"etag1\"".to_owned());
        progress.set_expected_hash("abc123".to_owned());

        progress.save(&path).unwrap();

        let loaded = SegmentProgress::load(&path).unwrap().unwrap();
        assert_eq!(loaded.total_size, 1000);
        assert_eq!(loaded.segment_downloaded(0), 250);
        assert_eq!(loaded.segment_downloaded(1), 100);
        assert_eq!(loaded.segment_downloaded(2), 0);
        assert_eq!(loaded.get_validator(0), Some(&"\"etag1\"".to_owned()));
        assert_eq!(loaded.expected_hash, Some("abc123".to_owned()));
    }

    #[test]
    fn segment_progress_remove() {
        let dir = tempdir().unwrap();
        let destination = dir.path().join("test.bin");
        let path = progress_path(&destination);

        let progress = SegmentProgress::new(1000, 4);
        progress.save(&path).unwrap();
        SegmentProgress::remove(&path).unwrap();

        assert!(SegmentProgress::load(&path).unwrap().is_none());
    }

    #[test]
    fn resumable_progress_matches_a_full_partial_file() {
        let mut progress = SegmentProgress::new(1000, 4);
        progress.update_segment(0, 250);

        assert!(progress.is_resumable(1000, &[250, 250, 250, 250], 1000));
    }

    #[test]
    fn progress_is_not_resumable_without_its_partial_file() {
        let mut progress = SegmentProgress::new(1000, 4);
        progress.update_segment(0, 250);

        assert!(!progress.is_resumable(1000, &[250, 250, 250, 250], 0));
    }

    #[test]
    fn progress_is_not_resumable_for_a_different_layout() {
        let progress = SegmentProgress::new(1000, 4);

        assert!(!progress.is_resumable(2000, &[500, 500, 500, 500], 1000));
        assert!(!progress.is_resumable(1000, &[500, 500], 1000));
    }

    #[test]
    fn progress_is_not_resumable_when_a_segment_overclaims_its_bytes() {
        let mut progress = SegmentProgress::new(1000, 4);
        progress.update_segment(0, 251);

        assert!(!progress.is_resumable(1000, &[250, 250, 250, 250], 1000));
    }

    #[test]
    fn compute_sha256_bytes_known_value() {
        let hash = compute_sha256_bytes(b"hello world");
        assert_eq!(
            hash,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
    }
}
