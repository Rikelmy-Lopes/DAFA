//! File-backed configuration with field-level recovery.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::application::config::{Config, ConfigError, LogLevel, ThemePreference};
use crate::application::ports::ConfigRepository;

const CONFIG_FILE_NAME: &str = "config.json";
const TEMP_SUFFIX: &str = ".tmp";

/// Reads and writes `config.json` atomically.
pub struct JsonConfigRepository {
    directory: PathBuf,
}

impl JsonConfigRepository {
    /// Creates a repository rooted at the application configuration directory.
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    /// Returns the configuration file path.
    pub fn file_path(&self) -> PathBuf {
        self.directory.join(CONFIG_FILE_NAME)
    }

    fn load_value(&self) -> Option<Value> {
        let text = fs::read_to_string(self.file_path()).ok()?;
        serde_json::from_str(&text).ok()
    }
}

impl ConfigRepository for JsonConfigRepository {
    fn load(&self) -> Result<Config, ConfigError> {
        if !self.file_path().exists() {
            let config = Config::default();
            self.save(&config)?;
            return Ok(config);
        }
        match self.load_value() {
            Some(value) => Ok(config_from_value(&value)),
            None => Ok(Config::default()),
        }
    }

    fn save(&self, config: &Config) -> Result<(), ConfigError> {
        fs::create_dir_all(&self.directory)
            .map_err(|error| ConfigError::Write(error.to_string()))?;
        let text = serde_json::to_string_pretty(config)
            .map_err(|error| ConfigError::Write(error.to_string()))?;
        let temporary = temporary_path(&self.file_path());
        write_synced(&temporary, text.as_bytes())?;
        fs::rename(&temporary, self.file_path())
            .map_err(|error| ConfigError::Write(error.to_string()))?;
        Ok(())
    }
}

fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(TEMP_SUFFIX);
    PathBuf::from(name)
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let mut file = fs::File::create(path).map_err(|error| ConfigError::Write(error.to_string()))?;
    file.write_all(bytes)
        .map_err(|error| ConfigError::Write(error.to_string()))?;
    file.sync_all()
        .map_err(|error| ConfigError::Write(error.to_string()))?;
    Ok(())
}

fn config_from_value(value: &Value) -> Config {
    let defaults = Config::default();
    let locale = value
        .get("locale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|locale| !locale.is_empty())
        .map(str::to_owned)
        .unwrap_or(defaults.locale);
    let theme = value
        .get("theme")
        .and_then(|theme| serde_json::from_value::<ThemePreference>(theme.clone()).ok())
        .unwrap_or(defaults.theme);
    let max_concurrent_downloads = positive_integer(value.get("max_concurrent_downloads"))
        .unwrap_or(defaults.max_concurrent_downloads);
    let segment_count =
        positive_integer(value.get("segment_count")).unwrap_or(defaults.segment_count);
    let webview_enabled = value
        .get("webview_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(defaults.webview_enabled);
    let log_level = value
        .get("log_level")
        .and_then(|level| serde_json::from_value::<LogLevel>(level.clone()).ok())
        .unwrap_or(defaults.log_level);
    let download_speed_limit = value
        .get("download_speed_limit")
        .and_then(Value::as_u64)
        .unwrap_or(defaults.download_speed_limit);

    Config {
        locale,
        theme,
        max_concurrent_downloads,
        segment_count,
        webview_enabled,
        download_speed_limit,
        log_level,
    }
    .sanitized()
}

fn positive_integer(value: Option<&Value>) -> Option<usize> {
    let number = value?.as_u64()?;
    if number == 0 {
        return None;
    }
    usize::try_from(number).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> (tempfile::TempDir, JsonConfigRepository) {
        let directory = tempfile::tempdir().expect("tempdir");
        let repository = JsonConfigRepository::new(directory.path().to_path_buf());
        (directory, repository)
    }

    #[test]
    fn missing_file_is_created_with_defaults() {
        let (_directory, repository) = repository();

        let config = repository.load().expect("load");

        assert_eq!(config, Config::default());
        assert!(repository.file_path().exists());
    }

    #[test]
    fn saved_configuration_round_trips() {
        let (_directory, repository) = repository();
        let config = Config {
            locale: "en".to_owned(),
            theme: ThemePreference::Dark,
            max_concurrent_downloads: 5,
            segment_count: 8,
            webview_enabled: false,
            download_speed_limit: 1024 * 1024,
            log_level: LogLevel::Debug,
        };

        repository.save(&config).expect("save");
        let loaded = repository.load().expect("load");

        assert_eq!(loaded, config);
    }

    #[test]
    fn invalid_known_fields_fall_back_individually() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"locale":"de","theme":"neon","max_concurrent_downloads":0,"segment_count":6}"#,
        )
        .expect("write");

        let config = repository.load().expect("load");

        assert_eq!(config.locale, "de");
        assert_eq!(config.theme, ThemePreference::System);
        assert_eq!(config.max_concurrent_downloads, 2);
        assert_eq!(config.segment_count, 6);
    }

    #[test]
    fn missing_speed_limit_defaults_to_unlimited() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"locale":"en","theme":"dark","max_concurrent_downloads":3,"segment_count":6,"webview_enabled":false,"log_level":"debug"}"#,
        )
        .expect("write");

        let config = repository.load().expect("load");

        assert_eq!(config.download_speed_limit, 0);
    }

    #[test]
    fn non_preset_speed_limit_snaps_to_nearest_preset() {
        let (_directory, repository) = repository();
        fs::write(repository.file_path(), r#"{"download_speed_limit":12345}"#).expect("write");

        let config = repository.load().expect("load");

        assert_eq!(config.download_speed_limit, 128 * 1024);
    }

    #[test]
    fn preset_speed_limit_loads() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"download_speed_limit":104857600}"#,
        )
        .expect("write");

        let config = repository.load().expect("load");

        assert_eq!(config.download_speed_limit, 100 * 1024 * 1024);
    }

    #[test]
    fn malformed_file_falls_back_to_defaults() {
        let (_directory, repository) = repository();
        fs::write(repository.file_path(), "not json").expect("write");

        assert_eq!(repository.load().expect("load"), Config::default());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let (_directory, repository) = repository();
        fs::write(
            repository.file_path(),
            r#"{"locale":"en","future_field":42}"#,
        )
        .expect("write");

        assert_eq!(repository.load().expect("load"), Config::default());
    }
}
