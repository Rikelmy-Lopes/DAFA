//! Theme resolution from the user preference and the operating system.

use crate::application::config::ThemePreference;

/// Returns true when the theme should use the dark palette.
pub fn prefers_dark(theme: ThemePreference, system_dark: bool) -> bool {
    match theme {
        ThemePreference::System => system_dark,
        ThemePreference::Light => false,
        ThemePreference::Dark => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::config::Config;

    #[test]
    fn system_theme_follows_the_operating_system() {
        assert!(prefers_dark(ThemePreference::System, true));
        assert!(!prefers_dark(ThemePreference::System, false));
    }

    #[test]
    fn explicit_theme_ignores_the_operating_system() {
        assert!(prefers_dark(ThemePreference::Dark, false));
        assert!(!prefers_dark(ThemePreference::Light, true));
    }

    #[test]
    fn theme_preference_is_a_config_field() {
        let config = Config::default();
        assert_eq!(config.theme, ThemePreference::System);
    }
}
