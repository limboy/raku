//! Shared backup metadata and scheduling. Filesystem work belongs to workers.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const AUTOMATIC_BACKUP_INTERVAL: u64 = 24 * 60 * 60;
pub const BACKUP_DIR_NAME: &str = "Raku Backup";
/// Top-level entries owned by a backup and replaced by a restore.
pub const OWNED: [&str; 6] = [
    "app.db",
    "blobs",
    "attachments",
    "context",
    "composer-drafts.json",
    "preferences",
];

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupInfo {
    pub created_at: u64,
    pub size_bytes: u64,
    pub project_count: usize,
    pub session_count: usize,
}

pub fn is_backup_due(created_at: u64, now: u64, max_age: u64) -> bool {
    now.saturating_sub(created_at) >= max_age
        || created_at.saturating_sub(now) > AUTOMATIC_BACKUP_INTERVAL
}

/// Append instead of replacing an extension: data directories can contain dots.
pub fn sibling(data: &Path, suffix: &str) -> PathBuf {
    let mut name = data
        .file_name()
        .expect("data directory has a name")
        .to_os_string();
    name.push(suffix);
    data.with_file_name(name)
}

/// Opaque to the daemon: each desktop version owns its preference schema.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopBackup {
    pub settings: Value,
    pub state: Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_handles_clock_changes_without_early_daily_copies() {
        let day = AUTOMATIC_BACKUP_INTERVAL;
        assert!(!is_backup_due(day, 2 * day - 1, day));
        assert!(is_backup_due(day, 2 * day, day));
        assert!(!is_backup_due(day, day - 1, day));
        assert!(!is_backup_due(2 * day, day, day));
        assert!(is_backup_due(2 * day + 1, day, day));
    }
}
