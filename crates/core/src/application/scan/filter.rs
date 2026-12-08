//! File-type filter used by the page scanner.

use std::collections::BTreeSet;

/// A category of file that a page scanner can discover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileType {
    /// Raster and vector images.
    Images,
    /// Video files.
    Videos,
    /// Audio files.
    Audio,
    /// Documents such as PDF and office files.
    Documents,
    /// Archives and compressed files.
    Compressed,
}

impl FileType {
    /// Every selectable file type, in display order.
    pub const ALL: [FileType; 5] = [
        FileType::Images,
        FileType::Videos,
        FileType::Audio,
        FileType::Documents,
        FileType::Compressed,
    ];

    /// Stable identifier exchanged with the page scanners.
    pub fn key(self) -> &'static str {
        match self {
            FileType::Images => "images",
            FileType::Videos => "videos",
            FileType::Audio => "audio",
            FileType::Documents => "documents",
            FileType::Compressed => "compressed",
        }
    }

    /// Catalog key for the type label.
    pub fn label_key(self) -> &'static str {
        match self {
            FileType::Images => "scan.type.images",
            FileType::Videos => "scan.type.videos",
            FileType::Audio => "scan.type.audio",
            FileType::Documents => "scan.type.documents",
            FileType::Compressed => "scan.type.compressed",
        }
    }

    /// Resolves a stable identifier reported by a scanner.
    pub fn from_key(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|file_type| file_type.key() == value)
    }

    /// Returns true when a scanner is wired for this type in this build.
    pub fn is_available(self) -> bool {
        crate::application::scan::scanner::registered(self).is_some()
    }
}

/// The set of file types included in the next scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanFilter {
    enabled: BTreeSet<FileType>,
}

impl ScanFilter {
    /// Starts with every implemented scanner enabled.
    pub fn defaults() -> Self {
        let enabled = FileType::ALL
            .into_iter()
            .filter(|file_type| file_type.is_available())
            .collect();
        Self { enabled }
    }

    /// Returns true when the type is part of scans.
    pub fn is_enabled(&self, file_type: FileType) -> bool {
        self.enabled.contains(&file_type)
    }

    /// Adds or removes one file type.
    pub fn set(&mut self, file_type: FileType, enabled: bool) {
        if enabled {
            self.enabled.insert(file_type);
        } else {
            self.enabled.remove(&file_type);
        }
    }

    /// Inverts one file type.
    pub fn toggle(&mut self, file_type: FileType) {
        self.set(file_type, !self.is_enabled(file_type));
    }

    /// Selects or clears every selectable file type.
    pub fn set_all(&mut self, enabled: bool) {
        if enabled {
            self.enabled = FileType::ALL.into_iter().collect();
        } else {
            self.enabled.clear();
        }
    }

    /// Returns true when every selectable type is enabled.
    pub fn all_enabled(&self) -> bool {
        FileType::ALL
            .into_iter()
            .all(|file_type| self.is_enabled(file_type))
    }

    /// Returns the enabled types as scanner identifiers.
    pub fn enabled_keys(&self) -> Vec<String> {
        self.enabled
            .iter()
            .map(|file_type| file_type.key().to_owned())
            .collect()
    }
}

impl Default for ScanFilter {
    fn default() -> Self {
        Self::defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_implemented_scanners_start_enabled() {
        let filter = ScanFilter::defaults();

        assert!(filter.is_enabled(FileType::Images));
        assert!(!filter.is_enabled(FileType::Videos));
        assert!(!filter.all_enabled());
    }

    #[test]
    fn all_enables_every_type() {
        let mut filter = ScanFilter::defaults();

        filter.set_all(true);

        assert!(filter.all_enabled());
        assert_eq!(filter.enabled_keys().len(), FileType::ALL.len());
    }

    #[test]
    fn clearing_all_removes_every_type() {
        let mut filter = ScanFilter::defaults();

        filter.set_all(false);

        assert!(!filter.all_enabled());
        assert!(filter.enabled_keys().is_empty());
    }

    #[test]
    fn toggle_changes_one_type_only() {
        let mut filter = ScanFilter::defaults();

        filter.toggle(FileType::Videos);

        assert!(filter.is_enabled(FileType::Videos));
        assert!(filter.is_enabled(FileType::Images));
    }

    #[test]
    fn keys_round_trip() {
        for file_type in FileType::ALL {
            assert_eq!(FileType::from_key(file_type.key()), Some(file_type));
        }
        assert_eq!(FileType::from_key("unknown"), None);
    }
}
