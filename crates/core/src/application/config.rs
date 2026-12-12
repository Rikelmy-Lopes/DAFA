//! User configuration model and its validation rules.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::application::rate_limiter::{
    nearest_speed_preset_index, speed_preset_index, SPEED_PRESETS,
};
use crate::domain::queue::MAX_CONCURRENT_DOWNLOADS;

/// Colour theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    /// Follow the operating system.
    System,
    /// Always use the light palette.
    Light,
    /// Always use the dark palette.
    Dark,
}

/// Minimum log level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Normal lifecycle messages.
    Info,
    /// Flow details.
    Debug,
    /// Transport details.
    Trace,
}

/// Persisted user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Interface language.
    pub locale: String,
    /// Colour theme preference.
    pub theme: ThemePreference,
    /// Maximum number of simultaneous downloads.
    pub max_concurrent_downloads: usize,
    /// Segments requested per transfer.
    pub segment_count: usize,
    /// Whether the embedded browser is visible.
    pub webview_enabled: bool,
    /// Global download cap in bytes per second; zero means unlimited.
    /// The value is one of `SPEED_PRESETS` in a valid configuration.
    #[serde(default)]
    pub download_speed_limit: u64,
    /// Minimum log level.
    pub log_level: LogLevel,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            locale: "en".to_owned(),
            theme: ThemePreference::System,
            max_concurrent_downloads: 2,
            segment_count: 4,
            webview_enabled: true,
            download_speed_limit: 0,
            log_level: LogLevel::Info,
        }
    }
}

impl Config {
    /// Validates every known field and returns the first failure.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.locale.trim().is_empty() {
            return Err(ConfigError::EmptyLocale);
        }
        if self.max_concurrent_downloads == 0 {
            return Err(ConfigError::ZeroConcurrency);
        }
        if self.max_concurrent_downloads > MAX_CONCURRENT_DOWNLOADS {
            return Err(ConfigError::ConcurrencyTooLarge {
                maximum: MAX_CONCURRENT_DOWNLOADS,
            });
        }
        if self.segment_count == 0 {
            return Err(ConfigError::ZeroSegments);
        }
        Ok(())
    }

    /// Replaces invalid fields with their defaults while keeping valid ones.
    pub fn sanitized(mut self) -> Self {
        if self.locale.trim().is_empty() {
            self.locale = Self::default().locale;
        }
        if self.max_concurrent_downloads == 0
            || self.max_concurrent_downloads > MAX_CONCURRENT_DOWNLOADS
        {
            self.max_concurrent_downloads = Self::default().max_concurrent_downloads;
        }
        if self.segment_count == 0 {
            self.segment_count = Self::default().segment_count;
        }
        if self.download_speed_limit != 0 && speed_preset_index(self.download_speed_limit).is_none()
        {
            self.download_speed_limit =
                SPEED_PRESETS[nearest_speed_preset_index(self.download_speed_limit)];
        }
        self
    }
}

/// Configuration validation failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// The locale is blank.
    #[error("locale must not be empty")]
    EmptyLocale,
    /// The concurrency limit is zero.
    #[error("max_concurrent_downloads must be positive")]
    ZeroConcurrency,
    /// The concurrency limit is above the supported maximum.
    #[error("max_concurrent_downloads must not exceed {maximum}")]
    ConcurrencyTooLarge {
        /// Largest accepted concurrency.
        maximum: usize,
    },
    /// The segment count is zero.
    #[error("segment_count must be positive")]
    ZeroSegments,
    /// The file could not be read.
    #[error("cannot read configuration: {0}")]
    Read(String),
    /// The file could not be written.
    #[error("cannot write configuration: {0}")]
    Write(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        assert!(Config::default().validate().is_ok());
        assert_eq!(Config::default().download_speed_limit, 0);
    }

    #[test]
    fn unknown_speed_limit_snaps_to_nearest_preset() {
        let config = Config {
            download_speed_limit: 12345,
            ..Config::default()
        };

        let sanitized = config.sanitized();

        assert_eq!(sanitized.download_speed_limit, 128 * 1024);
    }

    #[test]
    fn zero_limits_are_rejected() {
        let config = Config {
            max_concurrent_downloads: 0,
            ..Config::default()
        };

        assert_eq!(config.validate(), Err(ConfigError::ZeroConcurrency));
    }

    #[test]
    fn concurrency_above_maximum_is_rejected() {
        let config = Config {
            max_concurrent_downloads: MAX_CONCURRENT_DOWNLOADS + 1,
            ..Config::default()
        };

        assert_eq!(
            config.validate(),
            Err(ConfigError::ConcurrencyTooLarge {
                maximum: MAX_CONCURRENT_DOWNLOADS,
            })
        );
    }

    #[test]
    fn sanitized_restores_concurrency_above_maximum() {
        let config = Config {
            max_concurrent_downloads: 1024,
            ..Config::default()
        };

        let sanitized = config.sanitized();

        assert_eq!(sanitized.max_concurrent_downloads, 2);
    }

    #[test]
    fn sanitized_restores_only_invalid_fields() {
        let config = Config {
            locale: "de".to_owned(),
            max_concurrent_downloads: 0,
            segment_count: 0,
            ..Config::default()
        };

        let sanitized = config.sanitized();

        assert_eq!(sanitized.locale, "de");
        assert_eq!(sanitized.max_concurrent_downloads, 2);
        assert_eq!(sanitized.segment_count, 4);
    }
}
