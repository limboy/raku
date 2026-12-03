//! Desktop-launch restore swap. Large folders are only renamed here; deletion
//! runs after the first frame. A daemon restart never reaches this module.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, ensure};
use raku_protocol::backup::{OWNED, sibling};
use raku_protocol::persistence::from_persisted_json;
use serde::Deserialize;
use uuid::Uuid;

use crate::DaemonSettings;
use crate::persistence::{
    StateStore, default_app_settings_path, default_app_state_path, parse_desktop_documents,
    restore_desktop_documents, write_json_atomically,
};

const COMPLETE: &str = ".complete";
const PREVIOUS_AT: &str = ".previous-at";
const PREVIOUS_LIFETIME: u64 = 7 * 24 * 60 * 60;
const LEGACY_JOURNAL: &str = ".restore-journal.json";

#[derive(Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    None,
    Applied,
    Failed(String),
}

pub fn staged_directory() -> PathBuf {
    sibling(StateStore::default_path().parent().unwrap(), ".restore")
}

/// The same parser used at launch, called on a worker before daemon shutdown.
pub fn validate_staged() -> anyhow::Result<()> {
    validate_desktop(&staged_directory())
}

fn validate_desktop(staged: &Path) -> anyhow::Result<()> {
    parse_desktop_documents(&fs::read(staged.join("preferences/desktop.json"))?)?;
    Ok(())
}

pub fn apply_staged() -> anyhow::Result<RestoreOutcome> {
    let data = StateStore::default_path().parent().unwrap().to_owned();
    apply_at(
        &data,
        &default_app_settings_path(),
        &default_app_state_path(),
        &DaemonSettings::default_path(),
        &DaemonSettings::legacy_path(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
}

fn failed(error: anyhow::Error) -> RestoreOutcome {
    RestoreOutcome::Failed(format!("{error:#}"))
}

fn sync_parent(path: &Path) -> io::Result<()> {
    sync_directory(path.parent().unwrap())
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Never recursively delete at launch, even for abandoned legacy snapshots.
fn trash(data: &Path, path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let destination = sibling(data, &format!(".trash-{}", Uuid::new_v4().simple()));
            fs::rename(path, &destination)?;
            sync_parent(path)?;
            sync_parent(&destination)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn stamp_previous(previous: &Path, now: u64) -> anyhow::Result<()> {
    if previous.try_exists()? && !previous.join(PREVIOUS_AT).try_exists()? {
        write_json_atomically(&previous.join(PREVIOUS_AT), &now)?;
        sync_directory(previous)?;
    }
    Ok(())
}

fn apply_at(
    data: &Path,
    app_settings: &Path,
    app_state: &Path,
    daemon_settings: &Path,
    legacy_daemon_settings: &Path,
    now: u64,
) -> anyhow::Result<RestoreOutcome> {
    let staged = sibling(data, ".restore");
    let previous = sibling(data, ".previous");
    // Fatal failures leave data missing. Abort before any loader can create an
    // empty installation in its place; the next launch can retry this rename.
    if !data.try_exists()? && previous.try_exists()? {
        fs::rename(&previous, data).context("could not recover pre-restore data")?;
        sync_parent(data)?;
    }
    finish_legacy_journal(data, legacy_daemon_settings)?;
    if let Err(error) = remove_legacy_artifacts(data) {
        return Ok(failed(error));
    }
    if data.join(COMPLETE).try_exists()? {
        return Ok(
            match finalize(
                data,
                &previous,
                app_settings,
                app_state,
                daemon_settings,
                now,
            ) {
                Ok(()) => RestoreOutcome::Applied,
                Err(error) => failed(error),
            },
        );
    }
    if !staged.join(COMPLETE).try_exists()? {
        let cleanup = (|| {
            trash(data, &staged)?;
            stamp_previous(&previous, now)?;
            if previous.try_exists()? {
                let stamp: u64 = from_persisted_json(&fs::read(previous.join(PREVIOUS_AT))?)?;
                if now.saturating_sub(stamp) >= PREVIOUS_LIFETIME {
                    trash(data, &previous)?;
                }
            }
            Ok::<_, anyhow::Error>(())
        })();
        return Ok(match cleanup {
            Ok(()) => RestoreOutcome::None,
            Err(error) => failed(error),
        });
    }
    let validation = (|| {
        validate_desktop(&staged)?;
        let _: DaemonSettings =
            from_persisted_json(&fs::read(staged.join("preferences/daemon.json"))?)?;
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(error) = validation {
        let retired = trash(data, &staged);
        return Ok(failed(retired.err().unwrap_or(error)));
    }
    if let Err(error) = trash(data, &previous) {
        return Ok(failed(error));
    }
    if let Err(error) = fs::rename(data, &previous) {
        let _ = trash(data, &staged);
        return Ok(failed(error.into()));
    }
    if let Err(error) = fs::rename(&staged, data) {
        // If rollback also fails, preserve staged/previous and abort launch.
        fs::rename(&previous, data)
            .context("restore swap failed and original data could not be recovered")?;
        sync_parent(data)?;
        let _ = trash(data, &staged);
        return Ok(failed(error.into()));
    }
    // From this commit point the restored DB is live. Retain .complete on any
    // failure, so preferences and local moves finish idempotently next launch.
    let result = sync_parent(data)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            finalize(
                data,
                &previous,
                app_settings,
                app_state,
                daemon_settings,
                now,
            )
        });
    Ok(match result {
        Ok(()) => RestoreOutcome::Applied,
        Err(error) => failed(error),
    })
}

fn legacy_name(name: &str) -> bool {
    matches!(
        name,
        ".pending-restore"
            | ".ready-restore"
            | ".restored-desktop.json"
            | ".restore-error.json"
            | LEGACY_JOURNAL
    ) || name.starts_with(".failed-restore-")
        || name.starts_with(".restore-stage-")
        || name.starts_with(".raku-restore-")
}

fn finalize(
    data: &Path,
    previous: &Path,
    app_settings: &Path,
    app_state: &Path,
    daemon_settings: &Path,
    now: u64,
) -> anyhow::Result<()> {
    stamp_previous(previous, now)?;
    if previous.try_exists()? {
        for entry in fs::read_dir(previous)? {
            let entry = entry?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if OWNED.contains(&text.as_ref())
                || legacy_name(&text)
                || matches!(
                    text.as_ref(),
                    "app.db-wal"
                        | "app.db-shm"
                        | "app.db-journal"
                        | "state.json"
                        | "app.json"
                        | "daemon-settings.json"
                        | PREVIOUS_AT
                )
                || data.join(&name).try_exists()?
            {
                continue;
            }
            fs::rename(entry.path(), data.join(name))?;
        }
        sync_directory(previous)?;
    }
    sync_directory(data)?;
    let preferences = data.join("preferences");
    let desktop = preferences.join("desktop.json");
    if desktop.try_exists()? {
        let fallback = previous.join("app.json");
        restore_desktop_documents(
            app_settings,
            app_state,
            &fs::read(&desktop)?,
            cfg!(debug_assertions).then_some(fallback.as_path()),
        )?;
        sync_parent(app_settings)?;
        sync_parent(app_state)?;
        fs::remove_file(&desktop)?;
        sync_parent(&desktop)?;
    }
    let daemon = preferences.join("daemon.json");
    if daemon.try_exists()? {
        let settings: DaemonSettings = from_persisted_json(&fs::read(&daemon)?)?;
        write_json_atomically(daemon_settings, &settings)?;
        sync_parent(daemon_settings)?;
        fs::remove_file(&daemon)?;
        sync_parent(&daemon)?;
    }
    if preferences.try_exists()? {
        fs::remove_dir(&preferences)?;
    }
    fs::remove_file(data.join(COMPLETE))?;
    sync_parent(&data.join(COMPLETE))?;
    Ok(())
}

/// Run after the first frame on the background executor. Interrupted deletion
/// is harmless: remaining siblings are picked up on the next desktop launch.
pub fn empty_trash() -> anyhow::Result<()> {
    empty_trash_at(StateStore::default_path().parent().unwrap())
}

fn empty_trash_at(data: &Path) -> anyhow::Result<()> {
    let mut prefix = data.file_name().unwrap().to_os_string();
    prefix.push(".trash-");
    let entries = match fs::read_dir(data.parent().context("data directory has no parent")?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut failure = None;
    for entry in entries {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(prefix.as_encoded_bytes())
        {
            let result = if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())
            } else {
                fs::remove_file(entry.path())
            };
            if let Err(error) = result
                && error.kind() != io::ErrorKind::NotFound
            {
                failure = Some(error);
            }
        }
    }
    failure.map_or(Ok(()), |error| Err(error.into()))
}

fn remove_legacy_artifacts(data: &Path) -> anyhow::Result<()> {
    if !data.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(data)? {
        let entry = entry?;
        if legacy_name(&entry.file_name().to_string_lossy()) {
            if entry.file_type()?.is_dir() {
                trash(data, &entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

// One-release compatibility: old journals always targeted ~/.raku/settings.json,
// even in Debug. Keep rollback until all existing journals can be recovered.
#[derive(Deserialize)]
struct LegacyJournal {
    id: Uuid,
    committed: bool,
    entries: Vec<LegacyEntry>,
}

#[derive(Deserialize)]
struct LegacyEntry {
    name: String,
    existed: bool,
}

fn legacy_sibling(path: &Path, id: Uuid, kind: &str) -> PathBuf {
    path.with_file_name(format!(
        ".raku-restore-{kind}-{}-{}",
        id.simple(),
        path.file_name().unwrap().to_string_lossy()
    ))
}

fn retire_legacy(data: &Path, path: &Path) -> anyhow::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => trash(data, path),
        Ok(_) => Ok(fs::remove_file(path)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn finish_legacy_journal(data: &Path, settings: &Path) -> anyhow::Result<()> {
    let path = data.join(LEGACY_JOURNAL);
    if !path.try_exists()? {
        return Ok(());
    }
    let journal: LegacyJournal = serde_json::from_slice(&fs::read(&path)?)?;
    let mut names = HashSet::new();
    // Validate every target before touching a single old file.
    for entry in &journal.entries {
        ensure!(
            matches!(
                entry.name.as_str(),
                "app.db"
                    | "app.db-wal"
                    | "app.db-shm"
                    | "blobs"
                    | "attachments"
                    | "composer-drafts.json"
                    | "settings.json"
                    | ".restored-desktop.json"
            ) && names.insert(&entry.name),
            "invalid legacy restore journal entry"
        );
    }
    for entry in &journal.entries {
        let target = if entry.name == "settings.json" {
            settings.to_owned()
        } else {
            data.join(&entry.name)
        };
        let old = legacy_sibling(&target, journal.id, "old");
        let incoming = legacy_sibling(&target, journal.id, "new");
        if journal.committed {
            retire_legacy(data, &old)?;
        } else if old.try_exists()? {
            retire_legacy(data, &target)?;
            fs::rename(&old, &target)?;
        } else if !entry.existed {
            retire_legacy(data, &target)?;
        }
        retire_legacy(data, &incoming)?;
        sync_parent(&target)?;
    }
    if journal.committed {
        trash(data, &data.join(".ready-restore"))?;
    }
    fs::remove_file(&path)?;
    sync_parent(&path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::{AppSettings, PersistedState};
    use raku_protocol::backup::DesktopBackup;
    use raku_protocol::theme::ThemePreference;
    use serde_json::json;

    const NOW: u64 = 2_000_000;

    struct Fixture {
        root: PathBuf,
        data: PathBuf,
        app_settings: PathBuf,
        app_state: PathBuf,
        daemon_settings: PathBuf,
        legacy_settings: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("raku-restore-{}", Uuid::new_v4()));
            let data = root.join("data.with.dots");
            let f = Self {
                app_settings: data.join("app.json"),
                app_state: data.join("state.json"),
                daemon_settings: data.join("daemon-settings.json"),
                legacy_settings: root.join("release/settings.json"),
                root,
                data,
            };
            fs::create_dir_all(&f.data).unwrap();
            fs::write(f.data.join("app.db"), b"original database").unwrap();
            for name in [
                "app.db-wal",
                "app.db-shm",
                "app.db-journal",
                "state.json",
                "composer-drafts.json",
            ] {
                fs::write(f.data.join(name), format!("original {name}")).unwrap();
            }
            for name in [
                "blobs",
                "attachments",
                "context",
                "WebView2",
                "Computer Use",
                "model-cache",
            ] {
                fs::create_dir(f.data.join(name)).unwrap();
                fs::write(f.data.join(name).join("original"), name).unwrap();
            }
            for name in [
                "daemon-connection.log",
                "updater.json",
                "usage-model-rates.json",
                "settings.json",
                "old.db",
                "future-machine-local",
            ] {
                fs::write(f.data.join(name), name).unwrap();
            }
            let settings = AppSettings {
                backup_directory: Some(f.root.join("selected-backups")),
                ..AppSettings::default()
            };
            write_json_atomically(&f.app_settings, &settings).unwrap();
            write_json_atomically(&f.daemon_settings, &json!({"marker":"original debug"})).unwrap();
            write_json_atomically(&f.legacy_settings, &json!({"marker":"release untouched"}))
                .unwrap();
            f
        }
        fn staged(&self) -> PathBuf {
            sibling(&self.data, ".restore")
        }
        fn previous(&self) -> PathBuf {
            sibling(&self.data, ".previous")
        }
        fn stage(&self) {
            let staged = self.staged();
            fs::create_dir_all(staged.join("preferences")).unwrap();
            fs::write(staged.join("app.db"), b"restored database").unwrap();
            for name in ["blobs", "attachments", "context"] {
                fs::create_dir(staged.join(name)).unwrap();
                fs::write(staged.join(name).join("restored"), name).unwrap();
            }
            fs::write(staged.join("composer-drafts.json"), b"{}").unwrap();
            let mut state = PersistedState::empty();
            state.theme = ThemePreference::Dark;
            state.backup_directory = Some(PathBuf::from("/old-machine/backups"));
            write_json_atomically(
                &staged.join("preferences/desktop.json"),
                &state.desktop_backup().unwrap(),
            )
            .unwrap();
            write_json_atomically(
                &staged.join("preferences/daemon.json"),
                &json!({"marker":"restored daemon"}),
            )
            .unwrap();
            fs::write(staged.join(COMPLETE), b"").unwrap();
        }
        fn apply(&self, now: u64) -> anyhow::Result<RestoreOutcome> {
            apply_at(
                &self.data,
                &self.app_settings,
                &self.app_state,
                &self.daemon_settings,
                &self.legacy_settings,
                now,
            )
        }
        fn trash_paths(&self) -> Vec<PathBuf> {
            fs::read_dir(&self.root)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with("data.with.dots.trash-")
                })
                .collect()
        }
        fn assert_restored(&self) {
            assert_eq!(
                fs::read(self.data.join("app.db")).unwrap(),
                b"restored database"
            );
            assert_eq!(
                fs::read(self.previous().join("app.db")).unwrap(),
                b"original database"
            );
            for name in ["app.db-wal", "app.db-shm", "app.db-journal"] {
                assert!(!self.data.join(name).exists(), "old sidecar: {name}");
                assert!(self.previous().join(name).exists());
            }
            for name in [
                "WebView2",
                "Computer Use",
                "model-cache",
                "daemon-connection.log",
                "updater.json",
                "usage-model-rates.json",
                "settings.json",
                "old.db",
                "future-machine-local",
            ] {
                assert!(self.data.join(name).exists(), "{name}");
                assert!(!self.previous().join(name).exists(), "{name}");
            }
            for name in ["blobs", "attachments", "context"] {
                assert!(self.data.join(name).join("restored").exists());
                assert!(self.previous().join(name).join("original").exists());
                assert!(!self.data.join(name).join("original").exists());
            }
            assert!(!self.data.join(COMPLETE).exists());
            assert!(!self.data.join("preferences").exists());
            let settings: AppSettings =
                from_persisted_json(&fs::read(&self.app_settings).unwrap()).unwrap();
            assert_eq!(
                settings.backup_directory,
                Some(self.root.join("selected-backups"))
            );
            assert_eq!(settings.theme, ThemePreference::Dark);
            let daemon: DaemonSettings =
                from_persisted_json(&fs::read(&self.daemon_settings).unwrap()).unwrap();
            assert_eq!(daemon.extra["marker"], "restored daemon");
            assert_eq!(
                fs::read(self.previous().join("state.json")).unwrap(),
                b"original state.json"
            );
            assert!(self.previous().join("app.json").exists());
            assert!(self.previous().join("daemon-settings.json").exists());
            let release: serde_json::Value =
                serde_json::from_slice(&fs::read(&self.legacy_settings).unwrap()).unwrap();
            assert_eq!(release["marker"], "release untouched");
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn swaps_owned_data_keeps_machine_files_and_preserves_local_backup_directory() {
        let f = Fixture::new();
        f.stage();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::Applied);
        f.assert_restored();
        assert!(!f.staged().exists());
        assert_eq!(f.apply(NOW + 1).unwrap(), RestoreOutcome::None);
        assert_eq!(
            from_persisted_json::<u64>(&fs::read(f.previous().join(PREVIOUS_AT)).unwrap()).unwrap(),
            NOW
        );
    }

    #[test]
    fn missing_complete_retires_staging_without_changing_live_data() {
        let f = Fixture::new();
        f.stage();
        fs::remove_file(f.staged().join(COMPLETE)).unwrap();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::None);
        assert_eq!(
            fs::read(f.data.join("app.db")).unwrap(),
            b"original database"
        );
        assert!(!f.previous().exists());
        assert!(!f.staged().exists());
        assert_eq!(f.trash_paths().len(), 1);
        assert!(
            f.trash_paths()[0].join("app.db").exists(),
            "launch must only rename the large staged folder"
        );
    }

    #[test]
    fn invalid_preferences_fail_before_swap_and_desktop_check_rejects_future_versions() {
        for invalid in ["desktop", "future-state", "daemon"] {
            let f = Fixture::new();
            f.stage();
            fs::create_dir(f.previous()).unwrap();
            fs::write(f.previous().join("older-undo"), b"keep").unwrap();
            match invalid {
                "desktop" => {
                    fs::write(f.staged().join("preferences/desktop.json"), b"invalid JSON").unwrap()
                }
                "future-state" => {
                    let path = f.staged().join("preferences/desktop.json");
                    let mut desktop: DesktopBackup =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    desktop.state["app_state_version"] = json!(999);
                    write_json_atomically(&path, &desktop).unwrap();
                }
                "daemon" => {
                    fs::write(f.staged().join("preferences/daemon.json"), b"invalid JSON").unwrap()
                }
                _ => unreachable!(),
            }
            if invalid != "daemon" {
                assert!(validate_desktop(&f.staged()).is_err());
            }
            assert!(
                matches!(f.apply(NOW).unwrap(), RestoreOutcome::Failed(_)),
                "{invalid}"
            );
            assert!(!f.staged().exists());
            assert_eq!(
                fs::read(f.data.join("app.db")).unwrap(),
                b"original database"
            );
            assert!(f.previous().join("older-undo").exists());
            assert_eq!(f.trash_paths().len(), 1);
        }
    }

    #[test]
    fn precommit_crash_recovers_original_before_any_loader_can_create_data() {
        let f = Fixture::new();
        fs::rename(&f.data, f.previous()).unwrap();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::None);
        assert_eq!(
            fs::read(f.data.join("app.db")).unwrap(),
            b"original database"
        );
        assert!(!f.previous().exists());
    }

    #[cfg(unix)]
    #[test]
    fn unrecoverable_rename_aborts_and_leaves_original_previous_intact() {
        let f = Fixture::new();
        fs::rename(&f.data, f.previous()).unwrap();
        std::os::unix::fs::symlink(f.root.join("missing"), &f.data).unwrap();
        assert!(f.apply(NOW).is_err());
        assert_eq!(
            fs::read(f.previous().join("app.db")).unwrap(),
            b"original database"
        );
        assert!(!f.data.join("app.db").exists());
    }

    #[test]
    fn postcommit_recovery_finishes_with_either_preference_already_applied() {
        for applied in 0..=3 {
            let f = Fixture::new();
            f.stage();
            fs::rename(&f.data, f.previous()).unwrap();
            fs::rename(f.staged(), &f.data).unwrap();
            if applied & 1 != 0 {
                let path = f.data.join("preferences/desktop.json");
                restore_desktop_documents(
                    &f.app_settings,
                    &f.app_state,
                    &fs::read(&path).unwrap(),
                    Some(&f.previous().join("app.json")),
                )
                .unwrap();
                fs::remove_file(path).unwrap();
            }
            if applied & 2 != 0 {
                let path = f.data.join("preferences/daemon.json");
                let value: DaemonSettings = from_persisted_json(&fs::read(&path).unwrap()).unwrap();
                write_json_atomically(&f.daemon_settings, &value).unwrap();
                fs::remove_file(path).unwrap();
            }
            assert_eq!(
                f.apply(NOW).unwrap(),
                RestoreOutcome::Applied,
                "already applied: {applied}"
            );
            f.assert_restored();
        }
    }

    #[test]
    fn finalization_io_failure_keeps_commit_marker_and_retries_on_next_launch() {
        let mut f = Fixture::new();
        f.stage();
        let blocked = f.root.join("blocked");
        fs::write(&blocked, b"not a directory").unwrap();
        f.app_state = blocked.join("state.json");
        assert!(matches!(f.apply(NOW).unwrap(), RestoreOutcome::Failed(_)));
        assert_eq!(
            fs::read(f.data.join("app.db")).unwrap(),
            b"restored database"
        );
        assert!(f.data.join(COMPLETE).exists());
        assert!(f.data.join("preferences/desktop.json").exists());
        fs::remove_file(&blocked).unwrap();
        assert_eq!(f.apply(NOW + 1).unwrap(), RestoreOutcome::Applied);
        f.assert_restored();
    }

    #[test]
    fn release_preferences_keep_the_current_external_backup_directory() {
        let mut f = Fixture::new();
        let external = f.root.join("configuration/app.json");
        fs::create_dir_all(external.parent().unwrap()).unwrap();
        fs::rename(&f.app_settings, &external).unwrap();
        f.app_settings = external;
        f.daemon_settings = f.root.join("configuration/settings.json");
        f.stage();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::Applied);
        let settings: AppSettings =
            from_persisted_json(&fs::read(&f.app_settings).unwrap()).unwrap();
        assert_eq!(
            settings.backup_directory,
            Some(f.root.join("selected-backups"))
        );
    }

    #[test]
    fn previous_uses_a_swap_stamp_instead_of_directory_mtime_and_expires_in_seven_days() {
        let f = Fixture::new();
        f.stage();
        fs::File::open(&f.data)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH))
            .unwrap();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::Applied);
        assert_eq!(
            f.apply(NOW + PREVIOUS_LIFETIME - 1).unwrap(),
            RestoreOutcome::None
        );
        assert!(f.previous().exists());
        assert_eq!(
            f.apply(NOW + PREVIOUS_LIFETIME).unwrap(),
            RestoreOutcome::None
        );
        assert!(!f.previous().exists());
        assert!(
            f.trash_paths()
                .iter()
                .any(|path| path.join("app.db").exists())
        );
    }

    #[test]
    fn unstamped_previous_is_kept_and_stamped_so_it_cannot_live_forever() {
        let f = Fixture::new();
        fs::create_dir(f.previous()).unwrap();
        fs::write(f.previous().join("app.db"), b"undo").unwrap();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::None);
        assert!(f.previous().join(PREVIOUS_AT).exists());
        assert_eq!(
            f.apply(NOW + PREVIOUS_LIFETIME).unwrap(),
            RestoreOutcome::None
        );
        assert!(!f.previous().exists());
        assert_eq!(
            fs::read(f.trash_paths()[0].join("app.db")).unwrap(),
            b"undo"
        );
    }

    #[test]
    fn replaced_previous_legacy_snapshots_and_abandoned_staging_are_only_renamed_at_launch() {
        let f = Fixture::new();
        fs::create_dir(f.previous()).unwrap();
        fs::write(
            f.previous().join("older-undo"),
            b"keep until background cleanup",
        )
        .unwrap();
        for name in [
            ".pending-restore",
            ".ready-restore",
            ".failed-restore-id",
            ".restore-stage-id",
        ] {
            fs::create_dir(f.data.join(name)).unwrap();
            fs::write(f.data.join(name).join("snapshot"), name).unwrap();
        }
        for name in [".restored-desktop.json", ".restore-error.json"] {
            fs::write(f.data.join(name), b"legacy").unwrap();
        }
        f.stage();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::Applied);
        assert_eq!(f.trash_paths().len(), 5);
        assert!(
            f.trash_paths()
                .iter()
                .all(|path| fs::read_dir(path).unwrap().count() > 0)
        );
        for entry in fs::read_dir(&f.data).unwrap() {
            assert!(!legacy_name(&entry.unwrap().file_name().to_string_lossy()));
        }
        // A partly deleted trash directory and unrelated sibling must be handled.
        let partial = sibling(&f.data, ".trash-partially-deleted");
        fs::create_dir_all(partial.join("remaining")).unwrap();
        let unrelated = f.root.join("someone-else.trash-folder");
        fs::create_dir(&unrelated).unwrap();
        empty_trash_at(&f.data).unwrap();
        assert!(f.trash_paths().is_empty());
        assert!(unrelated.exists());
        assert!(f.previous().exists());
    }

    #[test]
    fn uncommitted_legacy_journal_rolls_back_the_original_database_and_shared_settings() {
        let f = Fixture::new();
        let id = Uuid::new_v4();
        for path in [
            f.data.join("app.db"),
            f.data.join("blobs"),
            f.legacy_settings.clone(),
        ] {
            fs::rename(&path, legacy_sibling(&path, id, "old")).unwrap();
            fs::write(&path, b"partial old-format restore").unwrap();
            fs::write(legacy_sibling(&path, id, "new"), b"incoming").unwrap();
        }
        write_json_atomically(&f.data.join(LEGACY_JOURNAL), &json!({"id":id, "committed":false, "entries":[
            {"name":"app.db","existed":true}, {"name":"blobs","existed":true}, {"name":"settings.json","existed":true}
        ]})).unwrap();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::None);
        assert_eq!(
            fs::read(f.data.join("app.db")).unwrap(),
            b"original database"
        );
        assert!(f.data.join("blobs/original").exists());
        let release: serde_json::Value =
            serde_json::from_slice(&fs::read(&f.legacy_settings).unwrap()).unwrap();
        assert_eq!(release["marker"], "release untouched");
        assert!(!f.data.join(LEGACY_JOURNAL).exists());
        let debug: serde_json::Value =
            serde_json::from_slice(&fs::read(&f.daemon_settings).unwrap()).unwrap();
        assert_eq!(debug["marker"], "original debug");
    }

    #[test]
    fn invalid_legacy_journal_aborts_without_deleting_any_old_file() {
        let f = Fixture::new();
        let id = Uuid::new_v4();
        let old = legacy_sibling(&f.data.join("app.db"), id, "old");
        fs::rename(f.data.join("app.db"), &old).unwrap();
        let journal = f.data.join(LEGACY_JOURNAL);
        write_json_atomically(
            &journal,
            &json!({"id":id,"committed":false,"entries":[
                {"name":"app.db","existed":true},{"name":"../outside","existed":false}
            ]}),
        )
        .unwrap();
        assert!(f.apply(NOW).is_err());
        assert!(journal.exists());
        assert_eq!(fs::read(&old).unwrap(), b"original database");
        assert!(!f.data.join("app.db").exists());
        assert!(f.trash_paths().is_empty());
    }

    #[test]
    fn committed_legacy_journal_keeps_restored_database_and_retires_old_trees() {
        let f = Fixture::new();
        let id = Uuid::new_v4();
        let old = legacy_sibling(&f.data.join("blobs"), id, "old");
        fs::create_dir(&old).unwrap();
        fs::write(old.join("old-blob"), b"old").unwrap();
        write_json_atomically(
            &f.data.join(LEGACY_JOURNAL),
            &json!({"id":id,"committed":true,"entries":[{"name":"blobs","existed":true}]}),
        )
        .unwrap();
        assert_eq!(f.apply(NOW).unwrap(), RestoreOutcome::None);
        assert!(f.data.join("blobs/original").exists());
        assert!(!old.exists());
        assert!(
            f.trash_paths()
                .iter()
                .any(|path| path.join("old-blob").exists())
        );
    }

    #[test]
    fn debug_daemon_settings_share_the_debug_data_directory() {
        if cfg!(debug_assertions) {
            assert_eq!(
                DaemonSettings::default_path(),
                StateStore::default_path().with_file_name("daemon-settings.json")
            );
            assert_ne!(
                DaemonSettings::default_path(),
                DaemonSettings::legacy_path()
            );
        } else {
            assert_eq!(
                DaemonSettings::default_path(),
                DaemonSettings::legacy_path()
            );
        }
    }
}
