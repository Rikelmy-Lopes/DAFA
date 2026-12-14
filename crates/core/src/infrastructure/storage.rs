//! Filesystem partial files with resume and atomic publication.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::application::ports::{DownloadStorage, PartialWriter, RandomAccessWriter, StorageError};

const PARTIAL_SUFFIX: &str = ".part";
const VALIDATOR_SUFFIX: &str = ".validator";
const PROGRESS_SUFFIX: &str = ".segments.json";

/// Open append handle for one partial file.
struct FsPartialWriter {
    file: File,
}

impl PartialWriter for FsPartialWriter {
    fn append(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.file
            .write_all(bytes)
            .map_err(|error| StorageError::Io(error.to_string()))
    }

    fn finish(mut self: Box<Self>) -> Result<(), StorageError> {
        self.file
            .flush()
            .map_err(|error| StorageError::Io(error.to_string()))
    }
}

/// Random-access writer for a preallocated file.
struct FsRandomAccessWriter {
    file: File,
}

impl RandomAccessWriter for FsRandomAccessWriter {
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|error| StorageError::Io(error.to_string()))?;
        self.file
            .write_all(bytes)
            .map_err(|error| StorageError::Io(error.to_string()))
    }

    fn finish(mut self: Box<Self>) -> Result<(), StorageError> {
        self.file
            .flush()
            .map_err(|error| StorageError::Io(error.to_string()))
    }
}

/// Filesystem storage that writes to a sibling `.part` file.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsStorage;

impl FsStorage {
    /// Returns the partial path used for a destination.
    pub fn partial_path(destination: &Path) -> Result<PathBuf, StorageError> {
        Self::sidecar_path(destination, PARTIAL_SUFFIX)
    }

    /// Returns the sidecar path that stores the resume validator.
    fn validator_path(destination: &Path) -> Result<PathBuf, StorageError> {
        Self::sidecar_path(&Self::partial_path(destination)?, VALIDATOR_SUFFIX)
    }

    /// Returns the sidecar path that stores segment progress.
    pub fn progress_path(destination: &Path) -> Result<PathBuf, StorageError> {
        Self::sidecar_path(destination, PROGRESS_SUFFIX)
    }

    /// Appends a suffix to the last path segment of `base`.
    fn sidecar_path(base: &Path, suffix: &str) -> Result<PathBuf, StorageError> {
        let file_name = base.file_name().ok_or(StorageError::MissingFileName)?;
        let mut name = file_name.to_os_string();
        name.push(suffix);
        Ok(base.with_file_name(name))
    }

    fn remove_file(path: &Path) -> Result<(), StorageError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorageError::Io(error.to_string())),
        }
    }

    /// Removes the partial file and every sidecar that describes it.
    fn remove_sidecars(destination: &Path) -> Result<(), StorageError> {
        for path in [
            Self::partial_path(destination)?,
            Self::validator_path(destination)?,
            Self::progress_path(destination)?,
        ] {
            Self::remove_file(&path)?;
        }
        Ok(())
    }
}

impl DownloadStorage for FsStorage {
    fn existing_len(&self, destination: &Path) -> Result<u64, StorageError> {
        let partial = Self::partial_path(destination)?;
        match fs::metadata(partial) {
            Ok(metadata) => Ok(metadata.len()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(StorageError::Io(error.to_string())),
        }
    }

    fn progress_path(&self, destination: &Path) -> Result<PathBuf, StorageError> {
        Self::progress_path(destination)
    }

    fn reset(&self, destination: &Path) -> Result<(), StorageError> {
        Self::remove_sidecars(destination)
    }

    fn open_writer(&self, destination: &Path) -> Result<Box<dyn PartialWriter>, StorageError> {
        let partial = Self::partial_path(destination)?;
        if let Some(parent) = partial.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(partial)
            .map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(Box::new(FsPartialWriter { file }))
    }

    fn preallocate(
        &self,
        destination: &Path,
        size: u64,
    ) -> Result<Box<dyn RandomAccessWriter>, StorageError> {
        let partial = Self::partial_path(destination)?;
        if let Some(parent) = partial.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&partial)
            .map_err(|error| StorageError::Io(error.to_string()))?;
        // Only grow the file. Several segment writers open the same partial file
        // at once, so shrinking it to a smaller segment size would erase bytes a
        // neighbouring segment just wrote.
        let current = file
            .metadata()
            .map_err(|error| StorageError::Io(error.to_string()))?
            .len();
        if current < size {
            file.set_len(size)
                .map_err(|error| StorageError::Io(error.to_string()))?;
        }
        Ok(Box::new(FsRandomAccessWriter { file }))
    }

    fn resume_validator(&self, destination: &Path) -> Result<Option<String>, StorageError> {
        let path = Self::validator_path(destination)?;
        match fs::read_to_string(path) {
            Ok(value) => {
                let value = value.trim();
                Ok((!value.is_empty()).then(|| value.to_owned()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(StorageError::Io(error.to_string())),
        }
    }

    fn save_resume_validator(
        &self,
        destination: &Path,
        validator: Option<&str>,
    ) -> Result<(), StorageError> {
        let path = Self::validator_path(destination)?;
        match validator {
            Some(value) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|error| StorageError::Io(error.to_string()))?;
                }
                fs::write(path, value).map_err(|error| StorageError::Io(error.to_string()))
            }
            None => Self::remove_file(&path),
        }
    }

    fn finalize(&self, destination: &Path) -> Result<PathBuf, StorageError> {
        let partial = Self::partial_path(destination)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        Self::remove_file(&Self::validator_path(destination)?)?;
        Self::remove_file(&Self::progress_path(destination)?)?;
        // A file created after the queue check must survive: publish beside it
        // under the next free name instead of replacing it.
        let target =
            crate::application::naming::unique_path(destination, |candidate| !candidate.exists());
        fs::rename(&partial, &target).map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(target)
    }

    fn discard(&self, destination: &Path) -> Result<(), StorageError> {
        Self::remove_sidecars(destination)?;
        Self::remove_file(destination)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<PathBuf, StorageError> {
        let target = crate::application::naming::unique_path(to, |candidate| !candidate.exists());
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        fs::rename(from, &target).map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(target)
    }

    /// Returns a destination that is free on disk and not already reserved.
    fn unique_destination(
        &self,
        destination: &Path,
        reserved: &[PathBuf],
    ) -> Result<PathBuf, StorageError> {
        Ok(crate::application::naming::unique_path(
            destination,
            |candidate| !candidate.exists() && !reserved.iter().any(|taken| taken == candidate),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::segment_progress::SegmentProgress;

    fn append(storage: &FsStorage, destination: &Path, bytes: &[u8]) {
        let mut writer = storage.open_writer(destination).expect("open writer");
        writer.append(bytes).expect("append");
        writer.finish().expect("finish");
    }

    #[test]
    fn append_prepare_and_publish() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;

        append(&storage, &destination, b"hello ");
        append(&storage, &destination, b"world");
        assert_eq!(storage.existing_len(&destination).expect("len"), 11);
        storage.finalize(&destination).expect("finalize");

        assert_eq!(fs::read(&destination).expect("read"), b"hello world");
        assert!(!FsStorage::partial_path(&destination)
            .expect("partial")
            .exists());
    }

    #[test]
    fn finalize_does_not_replace_a_file_created_after_the_queue_check() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        append(&storage, &destination, b"server");
        fs::write(&destination, b"user").expect("write existing");

        let published = storage.finalize(&destination).expect("finalize");

        assert_eq!(published, directory.path().join("file-1.bin"));
        assert_eq!(fs::read(&destination).expect("read existing"), b"user");
        assert_eq!(fs::read(&published).expect("read published"), b"server");
    }

    #[test]
    fn one_writer_appends_multiple_chunks() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        let mut writer = storage.open_writer(&destination).expect("open writer");

        writer.append(b"hello ").expect("first");
        writer.append(b"world").expect("second");
        writer.finish().expect("finish");

        let partial = FsStorage::partial_path(&destination).expect("partial");
        assert_eq!(fs::read(partial).expect("read"), b"hello world");
    }

    #[test]
    fn resume_validator_round_trips() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;

        storage
            .save_resume_validator(&destination, Some("\"abc\""))
            .expect("save");
        assert_eq!(
            storage.resume_validator(&destination).expect("read"),
            Some("\"abc\"".to_owned())
        );

        storage
            .save_resume_validator(&destination, None)
            .expect("clear");
        assert_eq!(storage.resume_validator(&destination).expect("read"), None);
    }

    #[test]
    fn reset_removes_the_resume_validator() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        storage
            .save_resume_validator(&destination, Some("\"abc\""))
            .expect("save");

        storage.reset(&destination).expect("reset");

        assert_eq!(storage.resume_validator(&destination).expect("read"), None);
    }

    #[test]
    fn finalize_removes_the_resume_validator() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        append(&storage, &destination, b"data");
        storage
            .save_resume_validator(&destination, Some("\"abc\""))
            .expect("save");

        storage.finalize(&destination).expect("finalize");

        assert_eq!(storage.resume_validator(&destination).expect("read"), None);
    }

    #[test]
    fn discard_removes_the_resume_validator() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        append(&storage, &destination, b"data");
        storage
            .save_resume_validator(&destination, Some("\"abc\""))
            .expect("save");

        storage.discard(&destination).expect("discard");

        assert_eq!(storage.resume_validator(&destination).expect("read"), None);
    }

    #[test]
    fn discard_removes_the_segment_progress() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        let progress = FsStorage::progress_path(&destination).expect("progress path");
        SegmentProgress::new(1000, 4)
            .save(&progress)
            .expect("save progress");
        append(&storage, &destination, b"data");

        storage.discard(&destination).expect("discard");

        assert!(!progress.exists());
    }

    #[test]
    fn reset_removes_the_segment_progress() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        let progress = FsStorage::progress_path(&destination).expect("progress path");
        SegmentProgress::new(1000, 4)
            .save(&progress)
            .expect("save progress");

        storage.reset(&destination).expect("reset");

        assert!(!progress.exists());
    }

    #[test]
    fn finalize_removes_the_segment_progress() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        let progress = FsStorage::progress_path(&destination).expect("progress path");
        SegmentProgress::new(1000, 4)
            .save(&progress)
            .expect("save progress");
        append(&storage, &destination, b"data");

        storage.finalize(&destination).expect("finalize");

        assert!(!progress.exists());
    }

    #[test]
    fn discard_removes_partial_and_final_files() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        append(&storage, &destination, b"data");
        storage.finalize(&destination).expect("finalize");

        storage.discard(&destination).expect("discard");

        assert!(!destination.exists());
    }

    #[test]
    fn missing_file_name_is_rejected() {
        let storage = FsStorage;
        assert_eq!(
            storage.existing_len(Path::new("")),
            Err(StorageError::MissingFileName)
        );
    }

    #[test]
    fn rename_uses_the_requested_extension() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("image.img");
        let target = directory.path().join("image.jpg");
        fs::write(&source, b"data").expect("write");

        let renamed = FsStorage.rename(&source, &target).expect("rename");

        assert_eq!(renamed, target);
        assert!(!source.exists());
        assert_eq!(fs::read(&target).expect("read"), b"data");
    }

    #[test]
    fn rename_avoids_overwriting_an_existing_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        let source = directory.path().join("image.img");
        let target = directory.path().join("image.jpg");
        fs::write(&source, b"new").expect("write source");
        fs::write(&target, b"old").expect("write target");

        let renamed = FsStorage.rename(&source, &target).expect("rename");

        assert_eq!(renamed, directory.path().join("image-1.jpg"));
        assert_eq!(fs::read(&target).expect("read old"), b"old");
        assert_eq!(fs::read(&renamed).expect("read new"), b"new");
    }

    #[test]
    fn unique_destination_skips_an_existing_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        fs::write(&destination, b"old").expect("write");

        let available = FsStorage
            .unique_destination(&destination, &[])
            .expect("unique destination");

        assert_eq!(available, directory.path().join("file-1.bin"));
        assert_eq!(fs::read(&destination).expect("read"), b"old");
    }

    #[test]
    fn unique_destination_skips_reserved_paths() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let reserved = vec![directory.path().join("file.bin")];

        let available = FsStorage
            .unique_destination(&destination, &reserved)
            .expect("unique destination");

        assert_eq!(available, directory.path().join("file-1.bin"));
    }
}
