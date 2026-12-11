//! File-backed download list, stored apart from the configuration.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::application::ports::{DownloadRepository, DownloadRepositoryError, LoadReport};
use crate::domain::download::{DownloadId, DownloadSnapshot, DownloadState};
use crate::infrastructure::backup::quarantine;

const DOWNLOADS_FILE_NAME: &str = "downloads.json";
const TEMP_SUFFIX: &str = ".tmp";
const FILE_VERSION: u64 = 1;
const FILE_LABEL: &str = "downloads file";

/// Reads and writes `downloads.json` atomically.
pub struct JsonDownloadRepository {
    directory: PathBuf,
}

impl JsonDownloadRepository {
    /// Creates a repository rooted at the application state directory.
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// Returns the download file path.
    pub fn file_path(&self) -> PathBuf {
        self.directory.join(DOWNLOADS_FILE_NAME)
    }
}

#[derive(Debug, Serialize)]
struct DownloadsFile {
    version: u64,
    downloads: Vec<DownloadRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DownloadRecord {
    id: String,
    url: String,
    destination: PathBuf,
    state: String,
    downloaded: u64,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    elapsed_millis: u64,
}

impl DownloadRecord {
    fn from_snapshot(snapshot: &DownloadSnapshot) -> Self {
        Self {
            id: snapshot.id.as_str().to_owned(),
            url: snapshot.url.clone(),
            destination: snapshot.destination.clone(),
            state: state_name(snapshot.state).to_owned(),
            downloaded: snapshot.downloaded,
            total: snapshot.total,
            last_error: snapshot.last_error.clone(),
            elapsed_millis: u64::try_from(snapshot.elapsed.as_millis()).unwrap_or(u64::MAX),
        }
    }

    fn into_snapshot(self) -> Result<DownloadSnapshot, DownloadRepositoryError> {
        let id = DownloadId::new(self.id.clone())
            .map_err(|error| DownloadRepositoryError::Malformed(format!("{error}: {}", self.id)))?;
        let state = parse_state(&self.state).ok_or_else(|| {
            DownloadRepositoryError::Malformed(format!("unknown state: {}", self.state))
        })?;
        Ok(DownloadSnapshot {
            id,
            url: self.url,
            destination: self.destination,
            state,
            downloaded: self.downloaded,
            total: self.total,
            last_error: self.last_error,
            elapsed: Duration::from_millis(self.elapsed_millis),
        })
    }
}

fn recover_records(records: &[Value]) -> LoadReport<Vec<DownloadSnapshot>> {
    let mut downloads = Vec::with_capacity(records.len());
    let mut warnings = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let recovered = serde_json::from_value::<DownloadRecord>(record.clone())
            .map_err(|error| error.to_string())
            .and_then(|record| record.into_snapshot().map_err(|error| error.to_string()));
        match recovered {
            Ok(snapshot) => downloads.push(snapshot),
            Err(reason) => warnings.push(format!("skipped download record {index}: {reason}")),
        }
    }
    LoadReport {
        value: downloads,
        warnings,
    }
}

fn state_name(state: DownloadState) -> &'static str {
    match state {
        // Queue membership only lives in memory: never write it to disk.
        DownloadState::Added => "added",
        DownloadState::Queued => "paused",
        DownloadState::Running => "running",
        DownloadState::Paused => "paused",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Cancelled => "cancelled",
    }
}

fn parse_state(value: &str) -> Option<DownloadState> {
    match value {
        // Older files may contain "queued"; restore it as paused.
        "queued" => Some(DownloadState::Paused),
        "added" => Some(DownloadState::Added),
        "running" => Some(DownloadState::Running),
        "paused" => Some(DownloadState::Paused),
        "completed" => Some(DownloadState::Completed),
        "failed" => Some(DownloadState::Failed),
        "cancelled" => Some(DownloadState::Cancelled),
        _ => None,
    }
}

impl DownloadRepository for JsonDownloadRepository {
    fn load(&self) -> Result<LoadReport<Vec<DownloadSnapshot>>, DownloadRepositoryError> {
        let path = self.file_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LoadReport::clean(Vec::new()));
            }
            Err(error) => return Err(DownloadRepositoryError::Read(error.to_string())),
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                let warning = quarantine(&path, FILE_LABEL, &error);
                return Ok(LoadReport::with_warning(Vec::new(), warning));
            }
        };
        let version = value.get("version").and_then(Value::as_u64);
        if version != Some(FILE_VERSION) {
            let reason = format!("unsupported version: {:?}", version);
            let warning = quarantine(&path, FILE_LABEL, &reason);
            return Ok(LoadReport::with_warning(Vec::new(), warning));
        }
        let Some(records) = value.get("downloads").and_then(Value::as_array) else {
            let warning = quarantine(&path, FILE_LABEL, &"missing downloads array");
            return Ok(LoadReport::with_warning(Vec::new(), warning));
        };
        Ok(recover_records(records))
    }

    fn save(&self, downloads: &[DownloadSnapshot]) -> Result<(), DownloadRepositoryError> {
        fs::create_dir_all(&self.directory)
            .map_err(|error| DownloadRepositoryError::Write(error.to_string()))?;
        let file = DownloadsFile {
            version: FILE_VERSION,
            downloads: downloads
                .iter()
                .map(DownloadRecord::from_snapshot)
                .collect(),
        };
        let text = serde_json::to_string_pretty(&file)
            .map_err(|error| DownloadRepositoryError::Write(error.to_string()))?;
        let temporary = temporary_path(&self.file_path());
        write_synced(&temporary, text.as_bytes())?;
        fs::rename(&temporary, self.file_path())
            .map_err(|error| DownloadRepositoryError::Write(error.to_string()))?;
        Ok(())
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(TEMP_SUFFIX);
    PathBuf::from(name)
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), DownloadRepositoryError> {
    let mut file = fs::File::create(path)
        .map_err(|error| DownloadRepositoryError::Write(error.to_string()))?;
    file.write_all(bytes)
        .map_err(|error| DownloadRepositoryError::Write(error.to_string()))?;
    file.sync_all()
        .map_err(|error| DownloadRepositoryError::Write(error.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> (tempfile::TempDir, JsonDownloadRepository) {
        let directory = tempfile::tempdir().expect("tempdir");
        let repository = JsonDownloadRepository::new(directory.path().to_path_buf());
        (directory, repository)
    }

    fn snapshot() -> DownloadSnapshot {
        DownloadSnapshot {
            id: DownloadId::new("dl-1").expect("valid id"),
            url: "https://example.test/a.bin".to_owned(),
            destination: PathBuf::from("a.bin"),
            state: DownloadState::Paused,
            downloaded: 4,
            total: Some(10),
            last_error: None,
            elapsed: Duration::from_millis(1_500),
        }
    }

    #[test]
    fn missing_file_loads_an_empty_list() {
        let (_directory, repository) = repository();

        let report = repository.load().expect("load");

        assert!(report.value.is_empty());
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn saved_downloads_round_trip() {
        let (_directory, repository) = repository();
        let expected = vec![snapshot()];

        repository.save(&expected).expect("save");
        let report = repository.load().expect("load");

        assert_eq!(report.value, expected);
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn queued_download_is_written_as_paused() {
        let (_directory, repository) = repository();
        let mut queued = snapshot();
        queued.state = DownloadState::Queued;

        repository.save(&[queued]).expect("save");

        let text = fs::read_to_string(repository.file_path()).expect("read");
        assert!(text.contains("\"state\": \"paused\""));
        assert!(!text.contains("queued"));
    }

    #[test]
    fn added_download_round_trips() {
        let (_directory, repository) = repository();
        let mut added = snapshot();
        added.state = DownloadState::Added;
        added.downloaded = 0;
        added.total = None;

        repository.save(&[added.clone()]).expect("save");
        let report = repository.load().expect("load");

        assert_eq!(report.value, vec![added]);
    }

    #[test]
    fn legacy_queued_state_loads_as_paused() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"version":1,"downloads":[{"id":"dl-1","url":"https://example.test/a.bin","destination":"a.bin","state":"queued","downloaded":0}]}"#,
        )
        .expect("write");

        let report = repository.load().expect("load");

        assert_eq!(report.value[0].state, DownloadState::Paused);
    }

    #[test]
    fn malformed_file_is_backed_up_and_reported() {
        let (directory, repository) = repository();
        fs::write(repository.file_path(), "not json").expect("write");

        let report = repository.load().expect("load");

        assert!(report.value.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("downloads.json.bak"));
        assert!(!repository.file_path().exists());
        assert!(directory.path().join("downloads.json.bak").exists());
    }

    #[test]
    fn unsupported_version_is_backed_up_and_reported() {
        let (directory, repository) = repository();
        fs::write(repository.file_path(), r#"{"version":99,"downloads":[]}"#).expect("write");

        let report = repository.load().expect("load");

        assert!(report.value.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("unsupported version"));
        assert!(directory.path().join("downloads.json.bak").exists());
    }

    #[test]
    fn valid_records_survive_an_unknown_state() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"version":1,"downloads":[{"id":"dl-1","url":"https://example.test/a.bin","destination":"a.bin","state":"sleeping","downloaded":0},{"id":"dl-2","url":"https://example.test/b.bin","destination":"b.bin","state":"paused","downloaded":0}]}"#,
        )
        .expect("write");

        let report = repository.load().expect("load");

        assert_eq!(report.value.len(), 1);
        assert_eq!(report.value[0].id.as_str(), "dl-2");
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("skipped download record 0"));
    }

    #[test]
    fn structurally_broken_record_is_skipped() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"version":1,"downloads":[{"id":42},{"id":"dl-2","url":"https://example.test/b.bin","destination":"b.bin","state":"paused","downloaded":0}]}"#,
        )
        .expect("write");

        let report = repository.load().expect("load");

        assert_eq!(report.value.len(), 1);
        assert_eq!(report.value[0].id.as_str(), "dl-2");
        assert_eq!(report.warnings.len(), 1);
    }
}
