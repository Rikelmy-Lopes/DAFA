//! Embedded translation catalog with English fallback.

use std::collections::BTreeMap;

use thiserror::Error;

use crate::application::ports::TranslationProvider;

const ENGLISH_CATALOG: &str = include_str!("../../../../locales/en.json");

/// Catalog parsing failure.
#[derive(Debug, Error)]
pub enum CatalogError {
    /// The embedded JSON is not a map of strings.
    #[error("catalog is invalid: {0}")]
    Invalid(String),
}

/// Translation catalog embedded at build time.
pub struct Catalog {
    locales: BTreeMap<String, BTreeMap<String, String>>,
    fallback: String,
}

impl Catalog {
    /// Parses the embedded English catalog and builds the lookup table.
    pub fn embedded() -> Result<Self, CatalogError> {
        let english: BTreeMap<String, String> = serde_json::from_str(ENGLISH_CATALOG)
            .map_err(|error| CatalogError::Invalid(error.to_string()))?;
        let mut locales = BTreeMap::new();
        locales.insert("en".to_owned(), english);
        Ok(Self {
            locales,
            fallback: "en".to_owned(),
        })
    }

    /// Returns the fallback locale identifier.
    pub fn fallback_locale(&self) -> &str {
        &self.fallback
    }
}

impl TranslationProvider for Catalog {
    fn translate(&self, locale: &str, key: &str) -> String {
        let selected = self.locales.get(locale);
        let fallback = self.locales.get(&self.fallback);
        selected
            .and_then(|catalog| catalog.get(key))
            .or_else(|| fallback.and_then(|catalog| catalog.get(key)))
            .cloned()
            .unwrap_or_else(|| key.to_owned())
    }

    fn locales(&self) -> Vec<String> {
        self.locales.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        Catalog::embedded().expect("catalog")
    }

    #[test]
    fn english_key_resolves() {
        assert_eq!(catalog().translate("en", "app.title"), "DAFA");
    }

    #[test]
    fn queued_state_is_displayed_as_queue() {
        assert_eq!(catalog().translate("en", "downloads.state.queued"), "Queue");
    }

    #[test]
    fn missing_key_falls_back_to_english_for_a_selected_locale() {
        let mut catalog = catalog();
        let mut german = BTreeMap::new();
        german.insert("app.title".to_owned(), "DAFA DE".to_owned());
        catalog.locales.insert("de".to_owned(), german);

        assert_eq!(catalog.translate("de", "app.title"), "DAFA DE");
        assert_eq!(
            catalog.translate("de", "downloads.empty.title"),
            "The queue is empty"
        );
    }

    #[test]
    fn unknown_locale_falls_back_to_english() {
        assert_eq!(catalog().translate("de", "app.title"), "DAFA");
    }

    #[test]
    fn missing_key_returns_the_key() {
        assert_eq!(catalog().translate("en", "missing.key"), "missing.key");
    }

    #[test]
    fn every_required_screen_key_resolves() {
        let catalog = catalog();
        let required = [
            "nav.browser",
            "nav.downloads",
            "nav.settings",
            "browser.url.label",
            "browser.scan_results",
            "scan.filter",
            "scan.filter.all",
            "scan.type.images",
            "downloads.empty.title",
            "downloads.add",
            "downloads.action.pause",
            "downloads.action.resume",
            "downloads.action.cancel",
            "downloads.action.retry",
            "downloads.action.remove",
            "downloads.menu.start",
            "downloads.menu.pause_queue",
            "downloads.menu.pause",
            "downloads.menu.resume",
            "downloads.menu.retry",
            "downloads.menu.cancel",
            "downloads.menu.remove",
            "downloads.elapsed",
            "error.transfer_still_running",
            "error.open",
            "error.download_not_completed",
            "settings.title",
            "settings.download_speed",
            "settings.download_speed_hint",
            "settings.speed_limit.preset_128_kib",
            "settings.speed_limit.preset_256_kib",
            "settings.speed_limit.preset_512_kib",
            "settings.speed_limit.preset_1_mib",
            "settings.speed_limit.preset_2_mib",
            "settings.speed_limit.preset_3_mib",
            "settings.speed_limit.preset_4_mib",
            "settings.speed_limit.preset_5_mib",
            "settings.speed_limit.preset_10_mib",
            "settings.speed_limit.preset_20_mib",
            "settings.speed_limit.preset_25_mib",
            "settings.speed_limit.preset_50_mib",
            "settings.speed_limit.preset_75_mib",
            "settings.speed_limit.preset_100_mib",
            "settings.speed_limit.preset_unlimited",
            "settings.save",
            "settings.theme",
            "settings.log_level",
            "download.dialog.change_folder",
            "download.dialog.copy",
            "download.dialog.loading",
            "download.dialog.extension",
            "download.dialog.start",
            "download.dialog.add",
            "download.dialog.cancel",
            "download.url_dialog.title",
            "download.url_dialog.url",
            "download.url_dialog.placeholder",
            "download.url_dialog.inspecting",
            "download.url_dialog.ok",
            "download.url_dialog.cancel",
            "dialog.confirm",
            "dialog.cancel",
            "error.generic.title",
        ];
        for key in required {
            assert_ne!(catalog.translate("en", key), key, "missing {key}");
        }
    }

    #[test]
    fn only_english_is_shipped() {
        assert_eq!(catalog().locales(), vec!["en".to_owned()]);
    }
}
