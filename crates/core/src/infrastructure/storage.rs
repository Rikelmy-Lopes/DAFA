//! Filesystem partial files with resume and atomic publication.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::application::ports::{DownloadStorage, StorageError};

const PARTIAL_SUFFIX: &str = ".part";

/// Filesystem storage that writes to a sibling `.part` file.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsStorage;

impl FsStorage {
    /// Returns the partial path used for a destination.
    pub fn partial_path(destination: &Path) -> Result<PathBuf, StorageError> {
        let file_name = destination
            .file_name()
            .ok_or(StorageError::MissingFileName)?;
        let mut partial_name = file_name.to_os_string();
        partial_name.push(PARTIAL_SUFFIX);
        Ok(destination.with_file_name(partial_name))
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

    fn reset(&self, destination: &Path) -> Result<(), StorageError> {
        let partial = Self::partial_path(destination)?;
        match fs::remove_file(partial) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorageError::Io(error.to_string())),
        }
    }

    fn append(&self, destination: &Path, bytes: &[u8]) -> Result<(), StorageError> {
        let partial = Self::partial_path(destination)?;
        if let Some(parent) = partial.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(partial)
            .map_err(|error| StorageError::Io(error.to_string()))?;
        file.write_all(bytes)
            .map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(())
    }

    fn finalize(&self, destination: &Path) -> Result<(), StorageError> {
        let partial = Self::partial_path(destination)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        fs::rename(partial, destination).map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(())
    }

    fn discard(&self, destination: &Path) -> Result<(), StorageError> {
        for path in [Self::partial_path(destination)?, destination.to_path_buf()] {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(StorageError::Io(error.to_string())),
            }
        }
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<PathBuf, StorageError> {
        let target = unique_path(to);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| StorageError::Io(error.to_string()))?;
        }
        fs::rename(from, &target).map_err(|error| StorageError::Io(error.to_string()))?;
        Ok(target)
    }
}

/// Returns a free path, adding a numeric suffix when the name is taken.
fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned());
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    for index in 1..=9999 {
        let candidate_name = match &extension {
            Some(extension) => format!("{stem}-{index}.{extension}"),
            None => format!("{stem}-{index}"),
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_prepare_and_publish() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;

        storage.append(&destination, b"hello ").expect("append");
        storage.append(&destination, b"world").expect("append");
        assert_eq!(storage.existing_len(&destination).expect("len"), 11);
        storage.finalize(&destination).expect("finalize");

        assert_eq!(fs::read(&destination).expect("read"), b"hello world");
        assert!(!FsStorage::partial_path(&destination)
            .expect("partial")
            .exists());
    }

    #[test]
    fn discard_removes_partial_and_final_files() {
        let directory = tempfile::tempdir().expect("tempdir");
        let destination = directory.path().join("file.bin");
        let storage = FsStorage;
        storage.append(&destination, b"data").expect("append");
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
}
