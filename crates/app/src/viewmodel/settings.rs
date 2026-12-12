//! Settings tab state and commands.

use dafa_core::{ApplyDownloadSpeed, Config, SaveSettings, SPEED_PRESETS};

use super::ViewModel;

impl ViewModel {
    /// Returns the draft configuration being edited.
    pub fn draft_config(&self) -> &Config {
        &self.draft_config
    }

    /// Returns mutable access to the draft configuration.
    pub fn draft_config_mut(&mut self) -> &mut Config {
        &mut self.draft_config
    }

    /// Returns the configuration currently applied.
    pub fn current_config(&self) -> &Config {
        &self.current_config
    }

    /// Saves the edited configuration.
    pub fn save_settings(&mut self) {
        let config = self.draft_config.clone();
        self.dispatch(
            Box::new(SaveSettings::new(config.clone())),
            Some("settings.saved"),
            Some(config),
        );
    }

    /// Applies a speed-limit preset to the draft and to running transfers now.
    pub fn set_draft_speed_limit(&mut self, preset: usize) {
        let Some(&bytes_per_second) = SPEED_PRESETS.get(preset) else {
            return;
        };
        self.draft_config.download_speed_limit = bytes_per_second;
        self.dispatch(
            Box::new(ApplyDownloadSpeed::new(bytes_per_second)),
            None,
            None,
        );
    }

    /// Resets the draft to the applied configuration and reverts an unsaved
    /// speed preview so the running transfers match the saved configuration.
    pub fn reset_draft(&mut self) {
        let preview = self.draft_config.download_speed_limit;
        self.draft_config = self.current_config.clone();
        if preview != self.current_config.download_speed_limit {
            let saved = self.current_config.download_speed_limit;
            self.dispatch(Box::new(ApplyDownloadSpeed::new(saved)), None, None);
        }
    }
}
