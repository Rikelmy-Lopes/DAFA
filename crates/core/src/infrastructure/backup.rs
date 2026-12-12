//! Best-effort quarantine for persisted files that cannot be read.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const BACKUP_SUFFIX: &str = ".bak";

/// Moves a corrupt file aside and returns a message describing the recovery.
pub(crate) fn quarantine(path: &Path, label: &str, reason: &dyn fmt::Display) -> String {
    match move_to_backup(path) {
        Ok(backup) => format!(
            "{label} is malformed and was moved to {}: {reason}",
            backup.display()
        ),
        Err(error) => format!("{label} is malformed and could not be backed up: {reason}; {error}"),
    }
}

/// Renames `path` to the first free `<path>.bak[.n]` and returns the backup path.
fn move_to_backup(path: &Path) -> io::Result<PathBuf> {
    let backup = backup_path(path);
    fs::rename(path, &backup)?;
    Ok(backup)
}

fn backup_path(path: &Path) -> PathBuf {
    let first = suffixed(path, BACKUP_SUFFIX);
    if !first.exists() {
        return first;
    }
    let mut index = 1u64;
    loop {
        let candidate = suffixed(path, &format!("{BACKUP_SUFFIX}.{index}"));
        if !candidate.exists() {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_backup_uses_the_bak_suffix() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("downloads.json");
        fs::write(&path, "bad").expect("write");

        let backup = move_to_backup(&path).expect("backup");

        assert_eq!(backup, directory.path().join("downloads.json.bak"));
        assert!(!path.exists());
        assert!(backup.exists());
    }

    #[test]
    fn later_backups_keep_earlier_ones() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("downloads.json");
        fs::write(directory.path().join("downloads.json.bak"), "old").expect("write");
        fs::write(&path, "bad").expect("write");

        let backup = move_to_backup(&path).expect("backup");

        assert_eq!(backup, directory.path().join("downloads.json.bak.1"));
        assert!(directory.path().join("downloads.json.bak").exists());
    }

    #[test]
    fn quarantine_mentions_the_backup_path() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("config.json");
        fs::write(&path, "bad").expect("write");

        let message = quarantine(&path, "configuration", &"broken json");

        assert!(message.contains("config.json.bak"));
        assert!(message.contains("broken json"));
    }
}
