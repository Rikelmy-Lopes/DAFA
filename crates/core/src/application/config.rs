//! User configuration model and its validation rules.

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
        if self.max_concurrent_downloads == 0 {
            self.max_concurrent_downloads = Self::default().max_concurrent_downloads;
        }
        if self.segment_count == 0 {
            self.segment_count = Self::default().segment_count;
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
    /// The download limit is zero.
    #[error("max_concurrent_downloads must be positive")]
    ZeroConcurrency,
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
