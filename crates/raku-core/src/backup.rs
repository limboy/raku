//! Folder backups. All entry points do I/O and run on daemon workers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use raku_protocol::backup::{
    BACKUP_DIR_NAME, BackupInfo, DesktopBackup, OWNED, is_backup_due, sibling,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::persistence::{ComposerDrafts, StateStore};
use crate::settings::DaemonSettings;

const HEADER: &str = "backup.json";
const FORMAT_VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
struct Header {
    version: u32,
    #[serde(flatten)]
    info: BackupInfo,
}

fn private_directory(path: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_json(path: &Path, value: &impl Serialize) -> anyhow::Result<u64> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let mut file = private_file(path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    sync_directory(path.parent().context("file has no parent")?)?;
    Ok(bytes.len() as u64)
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "not a regular file: {}",
        path.display()
    );
    Ok(raku_protocol::persistence::from_persisted_json(&fs::read(
        path,
    )?)?)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// No paths come from metadata. Symlinks, special files, and files still being
/// written are omitted; source entries can disappear during concurrent deletion.
fn copy_tree(source: &Path, destination: &Path, owned: &str) -> anyhow::Result<u64> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    if owned == "context" && name.ends_with(".partial")
        || owned == "attachments" && name.starts_with('.') && name.ends_with(".tmp")
    {
        return Ok(0);
    }
    if metadata.is_dir() {
        let entries = match fs::read_dir(source) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        private_directory(destination)?;
        let mut size = 0;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            size += copy_tree(&entry.path(), &destination.join(entry.file_name()), owned)?;
        }
        sync_directory(destination)?;
        Ok(size)
    } else if metadata.is_file() {
        let mut input = match File::open(source) {
            Ok(input) => input,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let mut output = private_file(destination)?;
        let size = io::copy(&mut input, &mut output)?;
        output.sync_all()?;
        Ok(size)
    } else {
        Ok(0)
    }
}

fn read_header(path: &Path) -> anyhow::Result<BackupInfo> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "not a Raku backup folder"
    );
    let header: Header = read_json(&path.join(HEADER)).context("not a Raku backup")?;
    ensure!(
        header.version == FORMAT_VERSION,
        "unsupported Raku backup version"
    );
    Ok(header.info)
}

/// A header read never creates mountpoint directories or opens the database.
/// The old copy remains readable during the two publish renames.
pub fn read(directory: &Path) -> anyhow::Result<Option<BackupInfo>> {
    ensure!(
        directory.is_absolute(),
        "choose an absolute backup directory"
    );
    let path = directory.join(BACKUP_DIR_NAME);
    let old = sibling(&path, ".old");
    for candidate in [&path, &old, &path] {
        match read_header(candidate) {
            Ok(info) => return Ok(Some(info)),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    ensure!(
        !path.try_exists()? && !old.try_exists()?,
        "backup header is missing"
    );
    Ok(None)
}

fn outside_data(directory: &Path, data: &Path) -> anyhow::Result<PathBuf> {
    ensure!(
        directory.is_absolute(),
        "choose an absolute backup directory"
    );
    // Canonicalize an existing ancestor before creating anything, so a rejected
    // destination inside the live data never leaves directories behind.
    let mut ancestor = directory;
    let mut missing = Vec::new();
    while !ancestor.try_exists()? {
        missing.push(
            ancestor
                .file_name()
                .context("backup directory has no name")?,
        );
        ancestor = ancestor
            .parent()
            .context("backup directory has no parent")?;
    }
    let mut resolved = fs::canonicalize(ancestor)?;
    for name in missing.into_iter().rev() {
        ensure!(name != "..", "invalid backup directory");
        resolved.push(name);
    }
    ensure!(
        !resolved.starts_with(fs::canonicalize(data)?),
        "choose a backup directory outside Raku's data directory"
    );
    if !resolved.try_exists()? {
        private_directory(&resolved)?;
    }
    Ok(resolved)
}

fn check_database(path: &Path) -> anyhow::Result<(usize, usize)> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "backup is missing app.db"
    );
    let database = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    database.busy_timeout(Duration::from_secs(5))?;
    let mode: String = database.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    ensure!(
        mode == "delete",
        "backup database must use DELETE journal mode"
    );
    let check: String = database.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    ensure!(
        check == "ok",
        "backup database failed integrity check: {check}"
    );
    crate::persistence::validate_backup_schema(&database)?;
    Ok((
        database.query_row("SELECT COUNT(*) FROM projects", [], |row| row.get(0))?,
        database.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?,
    ))
}

/// Called under backup_lock. max_age is rechecked here so concurrent clients
/// and daemon restarts share a single duplicate guard.
pub fn create(
    data: &Path,
    directory: &Path,
    desktop: &DesktopBackup,
    settings: &DaemonSettings,
    max_age: u64,
) -> anyhow::Result<(BackupInfo, bool)> {
    create_at(
        data,
        directory,
        desktop,
        settings,
        max_age,
        crate::model::unix_time(),
    )
}

fn create_at(
    data: &Path,
    directory: &Path,
    desktop: &DesktopBackup,
    settings: &DaemonSettings,
    max_age: u64,
    now: u64,
) -> anyhow::Result<(BackupInfo, bool)> {
    let directory = outside_data(directory, data)?;
    let path = directory.join(BACKUP_DIR_NAME);
    let old = sibling(&path, ".old");
    let temporary = sibling(&path, ".tmp");
    if old.try_exists()? {
        if path.try_exists()? {
            remove_if_exists(&old)?;
        } else {
            fs::rename(&old, &path)?;
            sync_directory(&directory)?;
        }
    }
    if let Ok(info) = read_header(&path)
        && !is_backup_due(info.created_at, now, max_age)
    {
        return Ok((info, false));
    }
    remove_if_exists(&temporary)?;
    private_directory(&temporary)?;
    let result = (|| {
        // A private WAL reader never holds the daemon's shared write mutex.
        let source =
            Connection::open_with_flags(data.join("app.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        source.busy_timeout(Duration::from_secs(5))?;
        let database = temporary.join("app.db");
        source.execute(
            "VACUUM INTO ?1",
            [database.to_str().context("backup path is not UTF-8")?],
        )?;
        drop(source);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
        }
        File::open(&database)?.sync_all()?;
        let mut size_bytes = fs::metadata(&database)?.len();
        for name in OWNED {
            match name {
                "app.db" | "preferences" => {}
                "composer-drafts.json" => {
                    size_bytes += copy_tree(&data.join(name), &temporary.join(name), name)?;
                    if !temporary.join(name).try_exists()? {
                        size_bytes +=
                            write_json(&temporary.join(name), &ComposerDrafts::default())?;
                    }
                }
                _ => {
                    size_bytes += copy_tree(&data.join(name), &temporary.join(name), name)?;
                    if !temporary.join(name).try_exists()? {
                        private_directory(&temporary.join(name))?;
                    }
                }
            }
        }
        private_directory(&temporary.join("preferences"))?;
        size_bytes += write_json(&temporary.join("preferences/desktop.json"), desktop)?;
        size_bytes += write_json(&temporary.join("preferences/daemon.json"), settings)?;
        let (project_count, session_count) = check_database(&database)?;
        let info = BackupInfo {
            created_at: now,
            size_bytes,
            project_count,
            session_count,
        };
        write_json(
            &temporary.join(HEADER),
            &Header {
                version: FORMAT_VERSION,
                info: info.clone(),
            },
        )?;
        if path.try_exists()? {
            fs::rename(&path, &old)?;
        }
        fs::rename(&temporary, &path)?;
        sync_directory(&directory)?;
        remove_if_exists(&old)?;
        cleanup_legacy_backups(&directory)?;
        Ok((info, true))
    })();
    if result.is_err() {
        let _ = remove_if_exists(&temporary);
    }
    result
}

/// Stage on the data volume while the app remains usable. Launch only renames.
pub fn stage_restore(data: &Path, directory: &Path) -> anyhow::Result<BackupInfo> {
    ensure!(
        directory.is_absolute(),
        "choose an absolute backup directory"
    );
    let staged = sibling(data, ".restore");
    remove_if_exists(&staged)?;
    let result = (|| {
        let source = directory.join(BACKUP_DIR_NAME);
        let info = read_header(&source)?;
        private_directory(&staged)?;
        for name in OWNED {
            copy_tree(&source.join(name), &staged.join(name), name)?;
        }
        check_database(&staged.join("app.db"))?;
        // Validate future tags before load, which runs migrations. Closing this
        // private store checkpoints any migrated WAL before launch swaps it.
        StateStore::daemon(staged.join("app.db")).load()?;
        let _: DaemonSettings = read_json(&staged.join("preferences/daemon.json"))?;
        if staged.join("composer-drafts.json").try_exists()? {
            let _: ComposerDrafts = read_json(&staged.join("composer-drafts.json"))?;
        }
        let _: DesktopBackup = read_json(&staged.join("preferences/desktop.json"))?;
        private_file(&staged.join(".complete"))?.sync_all()?;
        sync_directory(&staged)?;
        sync_directory(data.parent().context("data directory has no parent")?)?;
        Ok(info)
    })();
    if result.is_err() {
        let _ = remove_if_exists(&staged);
    }
    result
}

/// One-release migration: only recognizable old snapshots and staging names.
fn cleanup_legacy_backups(directory: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let old_name = name.starts_with("Raku-") && name.ends_with(".raku-backup")
            || name.starts_with("Waku-") && name.ends_with(".waku-backup");
        let old_manifest = old_name
            && read_json::<serde_json::Value>(&entry.path().join("manifest.json")).is_ok_and(
                |value| {
                    value["version"] == 1
                        && matches!(
                            value["format"].as_str(),
                            Some("raku-backup" | "waku-backup")
                        )
                },
            );
        if old_manifest || name.starts_with(".raku-backup-") && name.ends_with(".tmp") {
            remove_if_exists(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::PersistedState;
    use raku_protocol::backup::AUTOMATIC_BACKUP_INTERVAL as DAY;
    use serde_json::json;
    use uuid::Uuid;

    struct Fixture {
        root: PathBuf,
        data: PathBuf,
        directory: PathBuf,
        desktop: DesktopBackup,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("raku-backup-{}", Uuid::new_v4()));
            let data = root.join("data.with.dots");
            let directory = root.join("backups");
            fs::create_dir_all(&data).unwrap();
            let mut state = PersistedState::fresh(PathBuf::from("/workspace/example"));
            state.sessions[0].begin_turn("Keep this conversation");
            StateStore::daemon(data.join("app.db"))
                .save(&mut state)
                .unwrap();
            for name in ["blobs", "attachments/id/nested", "context/session"] {
                fs::create_dir_all(data.join(name)).unwrap();
                fs::write(data.join(name).join("keep"), name.as_bytes()).unwrap();
            }
            Self {
                root,
                data,
                directory,
                desktop: DesktopBackup {
                    settings: json!({"theme":"dark"}),
                    state: json!({"app_state_version":1}),
                },
            }
        }
        fn create(&self, now: u64, max_age: u64) -> (BackupInfo, bool) {
            create_at(
                &self.data,
                &self.directory,
                &self.desktop,
                &DaemonSettings::default(),
                max_age,
                now,
            )
            .unwrap()
        }
        fn backup(&self) -> PathBuf {
            self.directory.join(BACKUP_DIR_NAME)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn folder_backup_owns_all_data_and_uses_private_permissions() {
        let f = Fixture::new();
        let (info, created) = f.create(DAY, DAY);
        assert!(created);
        assert_eq!((info.project_count, info.session_count), (1, 1));
        assert_eq!(read(&f.directory).unwrap(), Some(info.clone()));
        assert!(info.size_bytes > 0);
        for entry in OWNED {
            assert!(f.backup().join(entry).exists(), "{entry}");
        }
        assert_eq!(
            fs::read(f.backup().join("composer-drafts.json")).unwrap(),
            b"{}"
        );
        assert_eq!(
            fs::read(f.backup().join("context/session/keep")).unwrap(),
            b"context/session"
        );
        assert!(read_json::<DaemonSettings>(&f.backup().join("preferences/daemon.json")).is_ok());
        let header: serde_json::Value = read_json(&f.backup().join(HEADER)).unwrap();
        assert_eq!(header["version"], FORMAT_VERSION);
        assert_eq!(header["createdAt"], DAY);
        assert!(header.get("files").is_none());
        for sidecar in ["app.db-wal", "app.db-shm", "app.db-journal"] {
            assert!(!f.backup().join(sidecar).exists());
        }
        #[cfg(unix)]
        fn check_permissions(path: &Path) {
            use std::os::unix::fs::PermissionsExt as _;
            let metadata = fs::metadata(path).unwrap();
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                if metadata.is_dir() { 0o700 } else { 0o600 },
                "{}",
                path.display()
            );
            if metadata.is_dir() {
                for entry in fs::read_dir(path).unwrap() {
                    check_permissions(&entry.unwrap().path());
                }
            }
        }
        #[cfg(unix)]
        check_permissions(&f.backup());
    }

    #[test]
    fn daily_guard_replaces_expired_and_far_future_headers() {
        let f = Fixture::new();
        let first = f.create(DAY * 3, DAY).0;
        assert_eq!(f.create(DAY * 4 - 1, DAY), (first.clone(), false));
        assert_eq!(f.create(DAY * 3 - 1, DAY), (first, false));
        let (second, created) = f.create(DAY * 4, DAY);
        assert!(created);
        assert_eq!(second.created_at, DAY * 4);
        assert!(
            f.create(DAY, DAY).1,
            "a far-future header cannot suspend backups"
        );
        assert_eq!(fs::read_dir(&f.directory).unwrap().count(), 1);
    }

    #[test]
    fn vacuum_reader_includes_committed_wal_while_another_writer_is_active() {
        let f = Fixture::new();
        let writer = Connection::open(f.data.join("app.db")).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; UPDATE projects SET name='committed in WAL'; BEGIN IMMEDIATE; UPDATE projects SET name='uncommitted';").unwrap();
        assert!(fs::metadata(f.data.join("app.db-wal")).unwrap().len() > 0);
        f.create(DAY, DAY);
        let backup = Connection::open_with_flags(
            f.backup().join("app.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        assert_eq!(
            backup
                .query_row("SELECT name FROM projects", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "committed in WAL"
        );
        assert_eq!(
            backup
                .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn ignores_transient_files_and_missing_sources() {
        let f = Fixture::new();
        fs::write(
            f.data.join("context/session/in-progress.partial"),
            b"partial",
        )
        .unwrap();
        fs::write(f.data.join("attachments/id/.upload.tmp"), b"partial").unwrap();
        assert_eq!(
            copy_tree(&f.data.join("gone"), &f.root.join("unused"), "blobs").unwrap(),
            0
        );
        f.create(DAY, DAY);
        assert!(
            !f.backup()
                .join("context/session/in-progress.partial")
                .exists()
        );
        assert!(!f.backup().join("attachments/id/.upload.tmp").exists());
        assert!(f.backup().join("attachments/id/nested/keep").exists());
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_and_special_files_instead_of_following_them() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        fs::write(f.root.join("secret"), b"not owned").unwrap();
        symlink(f.root.join("secret"), f.data.join("blobs/symlink")).unwrap();
        symlink(&f.root, f.data.join("attachments/cycle")).unwrap();
        let fifo =
            std::ffi::CString::new(f.data.join("blobs/socket").as_os_str().as_encoded_bytes())
                .unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        f.create(DAY, DAY);
        for path in ["blobs/symlink", "blobs/socket", "attachments/cycle"] {
            assert!(!f.backup().join(path).exists());
        }
    }

    #[test]
    fn failed_build_preserves_previous_and_old_format_snapshots() {
        let f = Fixture::new();
        let first = f.create(DAY, DAY).0;
        let old = f.directory.join("Raku-old.raku-backup");
        fs::create_dir(&old).unwrap();
        fs::write(
            old.join("manifest.json"),
            br#"{"format":"raku-backup","version":1}"#,
        )
        .unwrap();
        let writer = Connection::open(f.data.join("app.db")).unwrap();
        writer
            .execute(
                "INSERT INTO migrations(tag, applied_at) VALUES ('future-unknown', 0)",
                [],
            )
            .unwrap();
        assert!(
            create_at(
                &f.data,
                &f.directory,
                &f.desktop,
                &DaemonSettings::default(),
                0,
                DAY * 2
            )
            .is_err()
        );
        assert_eq!(read(&f.directory).unwrap(), Some(first));
        assert!(old.exists());
        assert!(!sibling(&f.backup(), ".tmp").exists());
    }

    #[test]
    fn recovers_interrupted_publish_and_reads_old_during_the_gap() {
        let f = Fixture::new();
        let first = f.create(DAY, DAY).0;
        let old = sibling(&f.backup(), ".old");
        fs::rename(f.backup(), &old).unwrap();
        assert_eq!(read(&f.directory).unwrap(), Some(first.clone()));
        assert_eq!(f.create(DAY + 1, DAY), (first, false));
        assert!(f.backup().exists());
        assert!(!old.exists());
        fs::create_dir(&old).unwrap();
        fs::write(old.join("leftover"), b"old").unwrap();
        assert!(f.create(DAY * 2, DAY).1);
        assert!(!old.exists());
        assert_eq!(fs::read_dir(&f.directory).unwrap().count(), 1);
    }

    #[test]
    fn rejects_inside_data_and_relative_destinations_without_creating_them() {
        let f = Fixture::new();
        let inside = f.data.join("nested/backups");
        assert!(
            create(
                &f.data,
                &inside,
                &f.desktop,
                &DaemonSettings::default(),
                DAY
            )
            .is_err()
        );
        assert!(!inside.exists());
        assert!(
            create(
                &f.data,
                Path::new("backups"),
                &f.desktop,
                &DaemonSettings::default(),
                DAY
            )
            .is_err()
        );
        let missing = f.root.join("missing/external/drive");
        assert!(read(&missing).unwrap().is_none());
        assert!(!missing.exists());
        #[cfg(unix)]
        {
            let alias = f.root.join("alias");
            std::os::unix::fs::symlink(&f.data, &alias).unwrap();
            assert!(
                create(
                    &f.data,
                    &alias.join("nested"),
                    &f.desktop,
                    &DaemonSettings::default(),
                    DAY
                )
                .is_err()
            );
        }
    }

    #[test]
    fn staging_copies_owned_data_and_finishes_validation_before_complete() {
        let f = Fixture::new();
        let info = f.create(DAY, DAY).0;
        fs::write(f.backup().join("not-owned"), b"skip").unwrap();
        let original = fs::read(f.data.join("app.db")).unwrap();
        assert_eq!(stage_restore(&f.data, &f.directory).unwrap(), info);
        let staged = sibling(&f.data, ".restore");
        assert_eq!(staged.file_name().unwrap(), "data.with.dots.restore");
        assert!(staged.join(".complete").exists());
        assert!(staged.join("context/session/keep").exists());
        assert!(!staged.join("not-owned").exists());
        assert_eq!(
            StateStore::daemon(staged.join("app.db"))
                .load()
                .unwrap()
                .sessions
                .len(),
            1
        );
        assert_eq!(fs::read(f.data.join("app.db")).unwrap(), original);
    }

    #[test]
    fn historical_development_migration_tags_allow_backup_and_restore() {
        let f = Fixture::new();
        let database = Connection::open(f.data.join("app.db")).unwrap();
        for tag in ["0003_model_comparisons", "0006_lazy_enchantress"] {
            database
                .execute(
                    "INSERT INTO migrations(tag, applied_at) VALUES (?1, 0)",
                    [tag],
                )
                .unwrap();
        }
        drop(database);
        let info = f.create(DAY, DAY).0;
        assert_eq!(stage_restore(&f.data, &f.directory).unwrap(), info);
        let restored = StateStore::daemon(sibling(&f.data, ".restore").join("app.db"));
        assert_eq!(restored.load().unwrap().sessions.len(), 1);
    }

    #[test]
    fn staging_rejects_bad_database_schema_header_or_json_without_touching_live_data() {
        for invalid in ["corrupt", "future", "header", "daemon", "desktop", "drafts"] {
            let f = Fixture::new();
            f.create(DAY, DAY);
            let original = fs::read(f.data.join("app.db")).unwrap();
            match invalid {
                "corrupt" => fs::write(f.backup().join("app.db"), b"not SQLite").unwrap(),
                "future" => {
                    Connection::open(f.backup().join("app.db"))
                        .unwrap()
                        .execute(
                            "INSERT INTO migrations(tag, applied_at) VALUES ('future-unknown', 0)",
                            [],
                        )
                        .unwrap();
                }
                "header" => fs::remove_file(f.backup().join(HEADER)).unwrap(),
                "daemon" => fs::write(f.backup().join("preferences/daemon.json"), b"[]").unwrap(),
                "desktop" => fs::write(f.backup().join("preferences/desktop.json"), b"{}").unwrap(),
                "drafts" => fs::write(f.backup().join("composer-drafts.json"), b"invalid").unwrap(),
                _ => unreachable!(),
            }
            assert!(stage_restore(&f.data, &f.directory).is_err(), "{invalid}");
            assert!(!sibling(&f.data, ".restore").exists(), "{invalid}");
            assert_eq!(
                fs::read(f.data.join("app.db")).unwrap(),
                original,
                "{invalid}"
            );
        }
    }

    #[test]
    fn cleanup_only_removes_recognizable_old_snapshots_after_publishing() {
        let f = Fixture::new();
        fs::create_dir_all(&f.directory).unwrap();
        for (name, format) in [
            ("Raku-old.raku-backup", "raku-backup"),
            ("Waku-old.waku-backup", "waku-backup"),
        ] {
            let path = f.directory.join(name);
            fs::create_dir(&path).unwrap();
            fs::write(
                path.join("manifest.json"),
                serde_json::to_vec(&json!({"format":format,"version":1})).unwrap(),
            )
            .unwrap();
        }
        for name in [
            ".raku-backup-leftover.tmp",
            "Raku-unrelated.raku-backup",
            "other.raku-backup",
        ] {
            fs::create_dir(f.directory.join(name)).unwrap();
            fs::write(f.directory.join(name).join("keep"), b"data").unwrap();
        }
        fs::write(f.directory.join("notes.txt"), b"keep").unwrap();
        f.create(DAY, DAY);
        for name in [
            "Raku-old.raku-backup",
            "Waku-old.waku-backup",
            ".raku-backup-leftover.tmp",
        ] {
            assert!(!f.directory.join(name).exists());
        }
        for name in [
            "Raku-unrelated.raku-backup",
            "other.raku-backup",
            "notes.txt",
        ] {
            assert!(f.directory.join(name).exists());
        }
    }
}
