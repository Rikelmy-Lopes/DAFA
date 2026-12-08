//! Command that persists user settings.

use crate::application::commands::{Command, CommandContext};
use crate::application::config::Config;
use crate::application::errors::ApplicationError;

/// Saves the edited configuration.
pub struct SaveSettings {
    config: Config,
}

impl SaveSettings {
    /// Creates the command from a validated draft.
    pub fn new(config: Config) -> Self {
        Self { config }
    }
}

impl Command for SaveSettings {
    fn id(&self) -> &'static str {
        "settings.save"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.settings.save(&self.config)?;
        context.downloads.apply_config(&self.config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::fixture;

    #[test]
    fn saves_valid_settings() {
        let test = fixture();
        let config = Config {
            max_concurrent_downloads: 3,
            ..test.config.clone()
        };

        SaveSettings::new(config.clone())
            .execute(&test.context())
            .expect("execute");

        assert_eq!(test.settings.current().expect("current"), config);
    }

    #[test]
    fn rejects_invalid_settings() {
        let test = fixture();
        let config = Config {
            max_concurrent_downloads: 0,
            ..test.config.clone()
        };

        assert!(SaveSettings::new(config).execute(&test.context()).is_err());
    }
}
