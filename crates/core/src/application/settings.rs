//! Configuration use cases shared by the composition root and commands.

use std::sync::{Arc, RwLock};

use crate::application::config::Config;
use crate::application::errors::ApplicationError;
use crate::application::ports::{ConfigRepository, Logger};

/// Loads, validates and saves user configuration.
pub struct SettingsService {
    repository: Arc<dyn ConfigRepository>,
    logger: Arc<dyn Logger>,
    current: RwLock<Config>,
}

impl SettingsService {
    /// Loads the persisted configuration and keeps a validated in-memory copy.
    pub fn new(
        repository: Arc<dyn ConfigRepository>,
        logger: Arc<dyn Logger>,
    ) -> Result<Self, ApplicationError> {
        let config = repository.load()?.sanitized();
        config.validate()?;
        Ok(Self {
            repository,
            logger,
            current: RwLock::new(config),
        })
    }

    /// Returns a snapshot of the current configuration.
    pub fn current(&self) -> Result<Config, ApplicationError> {
        self.current
            .read()
            .map(|config| config.clone())
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Validates and persists configuration, then updates the in-memory copy.
    pub fn save(&self, config: &Config) -> Result<(), ApplicationError> {
        config.validate()?;
        self.repository.save(config)?;
        let mut current = self
            .current
            .write()
            .map_err(|_| ApplicationError::LockPoisoned)?;
        *current = config.clone();
        self.logger.info("configuration saved");
        Ok(())
    }
}
