# Backups

**Status: Implemented (phases 0–3).** Replaces the previous snapshot-and-journal implementation
(`crates/raku-core/src/backup.rs`, `crates/raku-protocol/src/backup.rs`,
`src/app/backup_settings.rs`, and the restore handoff in
`crates/raku-client/src/persistence.rs`) with a smaller design that keeps the
same user-facing feature. The optional hard-link optimization in phase 4 is
not enabled.

## What the feature is

From the user's side, Settings → Backups does four things:

- **Choose a directory.** Raku then backs up automatically once every 24 hours
  while it is open, or on the next launch if a backup is overdue.
- **Keep one copy.** Only the latest backup exists.
- **Restore** the latest backup and relaunch.
- **Turn off** backups by clearing the directory.

None of that changes. This plan only changes how it is built.

## Why redesign

The current code is about 1,900 lines, and most of it defends against cases
the feature cannot reach:

- **A home-made archive format.** A manifest lists every file with a SHA-256,
  file-count and size limits, path and symlink checks, and project/session
  counts. Every byte is hashed up to four times: when a backup is listed,
  created, staged for restore, and applied. Today that is about 750 MB of
  blobs and attachments plus a 400 MB database, every day.
- **A two-stage restore handoff.** `.pending-restore` is renamed to
  `.ready-restore` on the next desktop launch. The daemon then swaps 8 items
  one by one across two directories, using a journal with `old`/`new` siblings
  and a commit flag. Around that sit a quarantine for failed restores
  (`.failed-restore-*`), an error file for the desktop (`.restore-error.json`),
  a preferences handoff (`.restored-desktop.json`), and a 30-minute daemon
  startup timeout in `crates/raku-client/src/process.rs`. The pending/ready
  split exists only so a daemon restart from the dev watcher cannot apply a
  restore.
- **Scheduling in three places.** `next_automatic_backup_at` is in the
  protocol, the daemon re-checks under `backup_lock`, and the desktop runs a
  loop that lists backups and then creates one, with generation counters,
  busy/dialog interlocks, and retries.
- **Unused surface.** The desktop never sends `CreateBackup` or
  `CancelRestore`. `BackupKind` (Manual/Automatic/Safety), listing, sorting,
  and pruning many backups all exist only to end up with one copy.

## Design

### The backup is a folder that mirrors the data directory

```
<chosen directory>/Raku Backup/
  backup.json            ← header: format version, created at, size, counts
  app.db                 ← VACUUM INTO: consistent, compact, no WAL/SHM
  blobs/                 ← content-addressed, so file names check themselves
  attachments/
  context/
  composer-drafts.json
  preferences/
    desktop.json         ← DesktopBackup { settings, state } from the desktop
    daemon.json          ← DaemonSettings
```

- **A fixed name.** There is exactly one backup, so there is nothing to list,
  sort, or prune. Old-format backups are cleaned up once
  ([Migration](#migration-from-the-old-format)).
- **`backup.json` is a header, not a manifest.** It holds the format
  `version`, `createdAt`, `sizeBytes`, `projectCount`, and `sessionCount`. Its
  presence marks a Raku backup, and it is what the settings page shows. It
  never lists files.
- **Integrity comes from the data itself.** SQLite checks `app.db`
  (`PRAGMA quick_check`). Blob names are content hashes. JSON files are parsed
  when they are restored. Hashing every file again adds cost without adding
  protection.
- **No paths are read from the backup.** Restore copies only the fixed set of
  [owned entries](#what-a-backup-owns), so path traversal and manifest
  validation have nothing to guard. Only regular files and directories are
  copied; symlinks and special files are skipped.
- **Anyone can open it.** It is an ordinary folder in Finder, and restoring it
  by hand is just copying it back.

### What a backup owns

One list, `OWNED`, defines the backup format and the restore swap:

| Entry | Source when backing up | Restored to |
| --- | --- | --- |
| `app.db` | `VACUUM INTO` from the live database | data directory |
| `blobs/`, `attachments/`, `context/` | copied | data directory |
| `composer-drafts.json` | flushed by the desktop, then copied | data directory |
| `preferences/desktop.json` | sent by the desktop in the command | `app.json` + `state.json` through `restore_desktop_documents` |
| `preferences/daemon.json` | daemon's in-memory `DaemonSettings` | `DaemonSettings::default_path()` |

Both preference files live under `preferences/` because their live homes are
outside the data directory or are rewritten, not copied. While a restore is
staged or being finished, that folder sits inside the data directory. Its
names collide with nothing a loader reads: not `settings.json` (the daemon's
legacy fallback path, `task_path.with_file_name("settings.json")` in
`crates/raku-daemon/src/main.rs`, and in debug builds the desktop's legacy
app-settings path), and not the debug daemon settings file
([Debug builds](#debug-builds)). No loader can pick up a half-applied restore.

Everything else in the data directory belongs to the machine, not the backup:
`daemon-connection.log`, `Computer Use/`, `WebView2/`, `updater.json`,
`model-cache/` (debug builds), `usage-model-rates.json`, legacy `*.db` stubs,
legacy `settings.json`, and anything added later. A restore moves those into
the restored data directory ([Applying at launch](#applying-at-launch)).

SQLite sidecars (`app.db-wal`, `app.db-shm`, `app.db-journal`), `state.json`,
and (in debug builds) `app.json` and `daemon-settings.json` also live in the
data directory, but they are **not** machine-local. They belong to the
pre-restore state and stay in `<data>.previous`, so the restored `app.db` is
never paired with pre-restore WAL/SHM files.

Adding a new backed-up data type means one entry in `OWNED` (matched by
top-level entry name, e.g. `preferences` for the `preferences/` directory).

### Creating a backup

There is one daemon entry point, `backup::create(data, directory, desktop,
settings, max_age)`, which runs under the existing `backup_lock`:

1. Recover or clean up `.old`: if `Raku Backup` is missing and
   `Raku Backup.old` exists, an earlier publish was interrupted between its
   two renames, so rename `.old` back first. If both `Raku Backup` and
   `Raku Backup.old` exist, an earlier publish crashed before deleting `.old`,
   so delete `Raku Backup.old` now (otherwise step 5's rename would fail on a
   non-empty target).
2. Read `Raku Backup/backup.json`. If it is valid and
   `!is_backup_due(header.created_at, now, max_age)` (shared via
   `raku-protocol::backup`), return it (`created: false`) without doing
   anything. This is the only duplicate guard, kept in one place under the
   lock so restarts and multiple clients cannot create a second daily copy.
   `is_backup_due` also treats a `createdAt` more than one day in the future
   as stale, so a backup made while the clock was wrong cannot block backups
   until real time catches up; a clock that moves back by less than that
   still cannot cause an early second copy.
3. Build into `Raku Backup.tmp/`, removing any leftover from an earlier run
   first:
   - Open a **dedicated read-only connection** to the live database
     (`SQLITE_OPEN_READ_ONLY`, `busy_timeout` 5 s), the way the current code
     opens its backup source. Never use the daemon's shared write connection:
     a 400 MB `VACUUM INTO` there would block every transcript write for
     seconds. In WAL mode a reader does not block writers.
   - Run parameterized `VACUUM INTO ?1` on that connection (which writes a
     standalone `DELETE`-journal-mode database without `-wal`/`-shm`
     sidecars), `chmod` the output `0600` (SQLite creates it with the process
     umask), and `sync_all()` it (SQLite does not fsync `VACUUM INTO`
     outputs).
   - Copy the owned directories (`blobs/`, `attachments/`, `context/`) and
     `composer-drafts.json` (writing `{}` if absent). Skip symlinks, special
     files, and transient live-write artifacts (`*.partial` in `context/`,
     `.*.tmp` in `attachments/`). Ignore `ErrorKind::NotFound` on entries
     unlinked mid-walk by concurrent session deletion or blob/attachment GC.
   - Write `preferences/desktop.json` and `preferences/daemon.json`.
4. Open the new `app.db` read-only once: verify `PRAGMA journal_mode` is
   `delete`, run `PRAGMA quick_check`, call `validate_backup_schema` (so a
   database with unknown future migration tags is rejected), read
   `projectCount` and `sessionCount`, then write `backup.json` last.
5. Publish: delete any leftover `Raku Backup.old`, rename `Raku Backup` →
   `Raku Backup.old` (if present), rename `Raku Backup.tmp` → `Raku Backup`,
   sync the parent directory, then delete `Raku Backup.old`.

**Sweeps do not race backups.** Both blob and attachment sweeps run inside
`StateStore::blob_sweep()` (`crates/raku-core/src/persistence.rs`), invoked
only by `Command::SweepBlobs` (`crates/raku-core/src/daemon.rs`). Taking
`backup_lock` there (using `try_lock()` and skipping the sweep if a backup is
currently running, so a slow external-drive backup never ties up a daemon
worker thread) guarantees a sweep cannot delete a blob or attachment between
`VACUUM INTO` and the file copy.

The directory must be absolute and outside the data directory, as now
(`outside_data`). `ReadBackup` does not call `create_dir_all`, so an unplugged
external drive never tries to create mountpoint directories. `ReadBackup` does
not take `backup_lock` either, so it can land between the two publish renames
in step 5. When `Raku Backup` is missing, it reads the header from
`Raku Backup.old`. That copy is still valid, and it stops the settings page
from flashing "No backup yet" during a publish. Files are created
`0600` and directories `0700`, as now.

**Optional, phase 4:** blobs and committed `attachments/<uuid>/` trees are
write-once immutable, so step 3 can hard-link each file that already exists
with a matching byte size in `Raku Backup/` instead of copying it. A daily
backup then copies only the database, `context/`, JSON files, and new
blobs/attachments. If linking fails (for example on FAT or some network
volumes), it falls back to copying. Note: verify behavior on cloud-synced
folders (iCloud Drive, Dropbox, OneDrive), where hard links across sibling
directories can confuse sync clients or trigger duplicate uploads.

### Scheduling

The desktop keeps one task, started at launch and whenever the directory
changes, and dropped when backups are turned off. It holds the
`DaemonSupervisor` (calling `.client()` on each iteration rather than
capturing one `DaemonClient`, so it survives daemon restarts):

```
loop {
    ReadBackup { directory } → Option<BackupInfo>
    store the info for the settings page
    if info is missing or is_backup_due(info.created_at, now, 24h) {
        wait while dialog_open or busy
        cancel any in-flight refresh_task
        flush task state and composer drafts
        CreateBackup { directory, desktop, max_age: 24h } → (BackupInfo, created)
        store the info unconditionally (and status message if created)
    }
    sleep until info.created_at + 24h, at most 1h at a time   // clock changes, sleep
}
```

- Because the task reads the header first and shares `is_backup_due` with the
  daemon, the task-state and draft flush happens only when a backup is
  actually due (including when a backup has a clock-skewed future timestamp).
- Keep `dialog_open` (or pause the scheduler while a prompt is open) so a 24h
  tick cannot start overwriting `Raku Backup/` while the user is confirming a
  restore or choosing a new directory.
- If `Choose…` or `Turn off` drops the task while a `CreateBackup` RPC is in
  flight, clear `busy` explicitly so the UI cannot stay stuck.
- Starting a restore drops the task before sending `StageRestore`. Between
  staging and `cx.restart()` the daemon is shut down, so a tick then would
  only fail and show a misleading error. If `StageRestore` or the desktop's
  `preferences/desktop.json` check fails and the app keeps running, restart
  the scheduler task in that error branch so automatic backups are not left
  silently disabled.
- Cancelling `refresh_task` when `CreateBackup` starts/finishes prevents a
  slow `ReadBackup` from overwriting a newer `CreateBackup` result, while
  still allowing `CreateBackup` to replace a future-dated backup and allowing
  `ReadBackup` returning `None` (deleted folder) to clear `latest`.
- On failure it shows the error on the settings page and retries in 5
  minutes, as now.
- Removed: `next_automatic_backup_at`, `AUTOMATIC_BACKUP_LIMIT`, the
  list-then-create round trip, and `automatic_generation`. Dropping the
  `gpui::Task` is enough to cancel.

### Restoring

The heavy work happens while the app is running. The launch step is only
renames and small JSON writes. Sibling paths `<data>.restore`,
`<data>.previous`, and `<data>.trash-<uuid>` are constructed by appending to
`file_name()`, never `Path::with_extension()` (which breaks if a directory
name contains a dot).

**Launch never deletes large folders.** An expired or replaced `previous`, or
a leftover staged folder, can each hold about 1 GB of files. A recursive
delete of that size before the window opens would add seconds to startup. So
launch only renames such a folder to `<data>.trash-<uuid>`, which is
instant. After launch, the desktop removes every `*.trash-*` sibling of the
data directory on the background executor. A crash or quit mid-delete just
leaves a partly deleted trash folder, which the next launch picks up again.
Nothing ever reads from a trash folder.

#### Staging (Restore button)

1. Confirm with the user (same dialog as now, formatting the path as
   `directory.join(BACKUP_DIR_NAME)`).
2. The daemon runs `StageRestore { directory }`. Under `backup_lock`, it
   removes any leftover `<data>.restore/`, validates `backup.json`, and copies
   the owned entries from `<directory>/Raku Backup/` into `<data>.restore/`, a
   sibling of the data directory on the same volume (for example
   `Application Support/Raku.restore`, or `temp.restore` in debug builds). On
   any error, `<data>.restore/` is removed.
3. In that staged copy it runs `PRAGMA quick_check` and calls
   `validate_backup_schema` **before** loading (because `StateStore::load()`
   runs `apply_migrations()`, which ignores unknown future migration tags).
   It then loads the copy with `StateStore::daemon(...).load()` (applying any
   needed migrations) and parses `preferences/daemon.json`,
   `composer-drafts.json` if present, and `preferences/desktop.json` as a
   `DesktopBackup`. Leaving the staged database migrated is fine because
   there are no checksums to keep valid.
4. Write `<data>.restore/.complete` last. A staged folder without it is
   incomplete and is moved to trash at launch.
5. **The desktop checks its own preferences.** The daemon treats
   `DesktopBackup` as opaque, and the `AppSettings`/`AppState` types live in
   `raku-client`. So after `StageRestore` returns, and before shutting
   anything down, the desktop parses
   `<data>.restore/preferences/desktop.json` on the background executor. It
   uses the same parse step as `restore_desktop_documents`, including the
   `APP_STATE_VERSION` check. If
   that fails, the desktop deletes `<data>.restore/`, shows the error, and
   keeps running on the current data. Together, steps 3 and 5 mean a restore
   never shuts down the daemon and relaunches only to fail at startup.
6. The desktop calls `shutdown_for_relaunch()` and then `cx.restart()`, as
   now. `is_restoring()` still skips the quit-time saves, so the old process
   writes nothing after staging.

#### Applying at launch

A new `raku_client::restore::apply_staged()` runs first thing in
`src/lib.rs::run()`, **before `raku_client::legacy_data::migrate()`**. That
matters: `migrate_directory` moves a leftover `Waku` folder into `Raku`
whenever `Raku` is missing. After a crash between the two renames, `Raku` is
missing on purpose, and running the migration first would put stale data in
its place and skip the recovery. Running first also puts it before
`daemon::start_process()`, `load_or_create_app_settings`, spawning the daemon,
and `load_window_state()` reading `state.json`. Only a desktop launch runs
it, so a daemon restart from the dev watcher never applies a restore, with no
pending/ready rename needed.

```
let data = data directory; let staged = data.restore; let previous = data.previous;

// 1. Pre-commit crash recovery: an earlier swap stopped between its two renames.
//    If this rename fails, return a fatal error so startup aborts.
if !data.exists() && previous.exists() { rename(previous, data)? }

// 2. Finish any unfinished old-format journal (passing `~/.raku/settings.json`
//    explicitly; abort with fatal Err if rollback fails), then clean up
//    remaining old-format restore leftovers in `data`.
finish_legacy_journal_if_present(data, legacy_daemon_settings_path)?
remove_legacy_restore_artifacts(data)

// 3. Post-commit crash recovery: an earlier launch crashed after `rename(staged, data)`
//    before finishing preference writes and machine-local moves.
if data.join(".complete").exists() {
    return match finalize_restored_data(data, previous) {
        Ok(()) => Ok(RestoreOutcome::Applied),
        Err(err) => Ok(RestoreOutcome::Failed(err.to_string())), // retry next launch
    }
}

// 4. Nothing staged (or incomplete staging): retire staged and the expired undo folder.
//    `trash(x)` renames x to <data>.trash-<uuid>; deletion happens after launch.
if !staged.join(".complete").exists() {
    trash(staged) if present
    if previous exists {
        if previous/.previous-at is missing { write it = now }   // never keep forever
        else if it is older than 7 days { trash(previous) }
    }
    return Ok(RestoreOutcome::None)
}

// 5. Pre-commit validation (before mutating `data` or `previous`).
let desktop = parse staged/preferences/desktop.json with restore_desktop_documents' checks
let settings = parse staged/preferences/daemon.json
// On any error above: trash(staged), return Ok(RestoreOutcome::Failed(error))

// 6. Atomic-style swap.
trash(previous) if present                  // the older undo copy; instant
rename(data, previous)                      // on error: trash(staged), return Failed
if let Err(err) = rename(staged, data) {    // the commit point
    rename(previous, data)?                 // rollback; if this ALSO fails, return fatal Err!
    trash(staged) if present
    return Ok(RestoreOutcome::Failed(err))
}

// 7. Idempotent post-commit finalization (shared with step 3). Every step
//    may already have run before a crash, so each one checks first:
//    - write previous/.previous-at = now if absent (rename doesn't bump mtime)
//    - move every top-level entry in `previous` into `data` EXCEPT:
//      top-level OWNED (including `preferences`), app.db-wal, app.db-shm,
//      app.db-journal, state.json, app.json, daemon-settings.json,
//      .previous-at, and legacy restore files; skip names already in `data`
//    - if data/preferences/desktop.json exists:
//        read current `backup_directory` from default_app_settings_path()
//        (falling back to previous/app.json in Debug if app.json isn't written yet),
//        write app.json (keeping backup_directory) and state.json from it,
//        then remove it
//    - if data/preferences/daemon.json exists:
//        write DaemonSettings::default_path() atomically (0600) from it,
//        then remove it
//    - remove data/preferences/ (now empty) and data/.complete last
match finalize_restored_data(data, previous) {
    Ok(()) => Ok(RestoreOutcome::Applied),
    Err(err) => Ok(RestoreOutcome::Failed(err.to_string())), // restored DB is live; retry next launch
}
```

- **Two-state recovery plus idempotent finalization, with no journal.**
  - A crash *before* the commit leaves `data` missing and `previous` present;
    step 1 restores `data` on the next launch.
  - A crash *after* the commit leaves `data/.complete` in place. Step 3
    finishes moving machine-local items (including `WebView2/` on Windows)
    and writing whichever preference files were not yet written, so
    preferences are never left stale. Because each preference file is
    removed right after it is applied, a rerun never applies one twice and
    never fails on one that is already gone. An I/O error during post-commit
    finalization returns `RestoreOutcome::Failed` (launching on the restored
    database with a toast) instead of aborting launch, and leaves `.complete`
    so the next launch retries.
- **Fatal vs. recoverable errors are distinct.** `apply_staged` returns
  `anyhow::Result<RestoreOutcome>` (`None | Applied | Failed(String)`):
  - `Ok(RestoreOutcome::Failed(msg))` means `data` is intact (either on the
    original installation after a pre-commit abort, or on the restored
    database after a post-commit finalization error). `run()` continues
    launching and passes the message to `Raku::new`, which shows the toast
    (replacing `.restore-error.json` and `take_restore_error`).
  - `Err(_)` is reserved for unrecoverable swap/recovery failure (where
    `data` is missing and `previous` could not be moved back, or a legacy
    `finish_journal` rollback failed). `run()` aborts launch before the
    legacy migration or the daemon can create or fill an empty `data/`, so
    automatic recovery still works on the next launch.
- **No long launch timeout.** Launch does no copying, so the 30-minute
  `READY_RESTORE` timeout in `process.rs` goes away. Keep the 30-minute RPC
  timeout in `crates/raku-client/src/client.rs` for `CreateBackup` and
  `StageRestore`, which still copy large snapshots.
- **A free undo.** `<data>.previous` holds the pre-restore conversations and
  preferences: `app.db` with its own `-wal`/`-shm`, `blobs/`,
  `attachments/`, `context/`, drafts, `state.json`, and in debug builds
  `app.json` and `daemon-settings.json`. It does not keep the machine-local
  items, which were moved into the restored data directory. Undoing a restore
  by hand therefore means moving the owned entries back, not swapping whole
  folders. The release `~/.raku/app.json` and daemon settings are
  overwritten, not kept. The folder is stamped with `.previous-at` at swap
  time. A launch that finds it without a stamp writes one then, so it can
  never be kept forever. Once it is 7 days old, launch moves it to trash and
  the background cleanup deletes it. It is not shown in the UI. This replaces
  the old `Safety` kind.

### Protocol

| Command | Response |
| --- | --- |
| `ReadBackup { directory }` | `Backup { backup: Option<BackupInfo> }` |
| `CreateBackup { directory, desktop, max_age }` | `BackupCreated { backup: BackupInfo, created: bool }` |
| `StageRestore { directory }` | `RestoreStaged { backup: BackupInfo }` |

- **Removed:** `ListBackups`, `CreateAutomaticBackup`, `CancelRestore`, the
  `Backups` and `AutomaticBackup` responses, `BackupKind`, and the shared file
  names `PENDING_RESTORE`, `READY_RESTORE`, `RESTORED_DESKTOP`, and
  `RESTORE_ERROR`.
- **Kept / added in `raku-protocol::backup`:** `BackupInfo` without `kind` and
  `path`, `DesktopBackup`, `BACKUP_DIR_NAME` (`"Raku Backup"`), `OWNED`, and
  `is_backup_due`.
- Bump the protocol version.

### Settings page

The layout stays the same: directory, Choose…, Show in Finder, Restore, Turn
off, and the latest backup's date, counts, and size. The cached `latest` comes
from the scheduler task's `ReadBackup`/`CreateBackup` results. Opening the
page sends a one-shot `ReadBackup` stored in a cancellable
`refresh_task: Option<gpui::Task<()>>` (dropped on Choose, Turn off, or
re-open) in case the folder changed outside Raku, removing the `generation`
counter without reintroducing stale-response races. Keep `backup.loading` for
the brief window after `Choose…` while `ReadBackup` runs (for example on a
sleeping external drive) so the page does not flash "No backup yet". Keyboard
focus and the `focus_visible` treatment stay as they are.

## Migration from the old format

- **Restore reads only the new format.** Existing backups are temporary
  daily copies, so the first new backup replaces them.
- **One-time cleanup.** After the first new backup is published and checked,
  `create` deletes `Raku-*.raku-backup` and `Waku-*.waku-backup` folders in
  the same directory whose `manifest.json` has the old format, plus any
  leftover `.raku-backup-*.tmp` staging folders. Nothing else in the directory
  is touched. This code can go after a few releases.
- **Leftover restore state.** At launch, `apply_staged` removes old-format
  `.restored-desktop.json` and `.restore-error.json` from the data directory.
  The old folders `.pending-restore`, `.ready-restore`, `.failed-restore-*`,
  and `.restore-stage-*` can each be a full snapshot, so they are moved to
  `<data>.trash-<uuid>` (on the same volume) for the background cleanup
  rather than deleted at launch.
- **Never delete an unfinished old journal.** If `.restore-journal.json`
  exists, an old restore crashed partway. Its `.raku-restore-old-*` siblings
  (in the data directory and next to `~/.raku/settings.json`) may be the
  user's **only** copy of `app.db`, `blobs/`, and the rest. For one release,
  keep the old `finish_journal` rollback and run it first, passing
  `~/.raku/settings.json` explicitly (the old format always targeted
  `~/.raku/settings.json`, even in debug builds, never
  `temp/daemon-settings.json`). It needs only the journal and those siblings,
  not the rest of the old format. Delete the journal and the
  `.raku-restore-*` siblings only after it succeeds. If it fails, leave every
  old file in place and return a fatal `Err` to abort launch (matching the
  current code) so the daemon cannot open a missing `app.db` and create an
  empty database over an unrecovered install. Once `finish_journal` is
  removed in a later release, the rule becomes: if `.restore-journal.json`
  exists, touch nothing old and abort.
- **Git ignore.** Add `/temp.restore/`, `/temp.previous/`, and
  `/temp.trash-*/` to `.gitignore` for debug builds.

## Debug builds

Debug builds keep their data in `temp/`, so a debug restore must not touch
the installed app's files. Today `DaemonSettings::default_path()`
(`crates/raku-protocol/src/settings.rs`) is `~/.raku/settings.json` in every
build. Without a fix, restoring in Raku Debug would overwrite the release
daemon's settings.

- Make `DaemonSettings::default_path()` build-specific, the way
  `StateStore::default_path()` and the debug `app.json` already are:
  `temp/daemon-settings.json` in debug builds, `~/.raku/settings.json` in
  release.
- In debug builds, `open_with_legacy` lists `~/.raku/settings.json` **first**,
  before `temp/settings.json`. The first debug launch then seeds its own file
  from the active shared settings (the existing "copy from legacy if missing"
  behavior), so developers keep their provider configuration rather than
  picking up an older pre-split `temp/settings.json`.
- The staged `preferences/daemon.json` never collides with
  `temp/daemon-settings.json`.

## Phases

### Phase 0: Debug daemon settings

- Make the daemon settings path build-specific ([Debug builds](#debug-builds)).
  This lands first, so no later phase can write the release settings from a
  debug restore.

### Phase 1: Core (`crates/raku-core/src/backup.rs`)

- Rewrite `create`, `read`, and `stage_restore` as above, with `OWNED`,
  `BACKUP_DIR_NAME`, and `is_backup_due` shared through
  `raku-protocol::backup`.
- Delete the manifest, digest, inventory, journal, `restore_on_startup`, and
  their tests.
- Remove the `restore_on_startup` call from `crates/raku-daemon/src/main.rs`.
- Wire the three commands in `crates/raku-core/src/daemon.rs`.
- Take `backup_lock` (`try_lock()`, skipping while a backup is running) in
  `Command::SweepBlobs`, which already performs both blob and attachment
  sweeps.

### Phase 2: Launch swap (`crates/raku-client`)

- Add `restore.rs` with `apply_staged` and `RestoreOutcome`. Reuse the parsing
  and normalization in `restore_desktop_documents`, split into a parse step
  (also used by the desktop's staging check) and a write step.
- Move the old `finish_journal` rollback into `restore.rs` as a one-release
  legacy path ([Migration](#migration-from-the-old-format)).
- Replace `prepare_pending_restore`, `finish_pending_restore`, and
  `take_restore_error`. Delete the restoring timeout in `process.rs` and
  remove `Command::CreateAutomaticBackup` from the long-RPC match in
  `crates/raku-client/src/client.rs`.
- `src/lib.rs::run()` calls `apply_staged` before
  `raku_client::legacy_data::migrate()` and `daemon::start_process()`. It
  panics on `Err` like any other launch failure, and passes a
  `Failed(message)` into `Raku::new`; `src/app.rs` shows the toast from it.
- Add `restore::empty_trash()`, which removes every `*.trash-*` sibling of
  the data directory. `src/app.rs` runs it on the background executor once
  the window is up, alongside the other launch work that waits for the first
  frame.

### Phase 3: Desktop (`src/app/backup_settings.rs`, locales)

- Replace the scheduler with the single task above (holding
  `DaemonSupervisor`, using `is_backup_due`, keeping `dialog_open`, clearing
  `busy` on task drop, dropping it when a restore starts, and restarting it
  if staging fails).
- Replace `generation` with a cancellable `refresh_task: Option<gpui::Task<()>>`
  (cancelled when `CreateBackup` starts/finishes) and drop
  `automatic_generation`.
- After `StageRestore`, parse the staged `preferences/desktop.json` before
  `shutdown_for_relaunch()`, and delete the staged folder and restart the
  scheduler if it fails.
- Remove unused locale key `backup.invalid_response`. Update
  `backup.confirm_detail` to mention that the current data is kept for 7 days.

### Phase 4: Optional

- Hard-link unchanged blobs and committed attachments (when file sizes match)
  from the previous backup, falling back to copying.

## Tests

Core:

- A backup has all owned entries, a header, `0600`/`0700` permissions, and a
  standalone `app.db` that includes rows still sitting in the WAL.
- A second `create` within `max_age` is a no-op (`created: false`); after
  `max_age` it replaces the backup (`created: true`), and exactly one
  `Raku Backup` remains. A header dated more than a day in the future is
  replaced; one dated slightly in the future is not.
- `VACUUM INTO` runs on a read-only connection while another connection holds
  an open write transaction, and the output is in `DELETE` journal mode.
- Symlinks, special files, and transient `*.partial` / `.*.tmp` entries in
  owned directories are skipped without failing the backup.
- If building fails (for example a future migration tag in `app.db`), the
  existing backup is untouched and no `.tmp` remains.
- Interrupted publish recovery: `.old` present with final missing recovers on
  the next `create`; both `.old` and final present cleans up `.old` so the
  next `create` succeeds.
- The backup directory cannot be inside the data directory, and `read` does
  not create a missing directory.
- With `Raku Backup` missing and `Raku Backup.old` present, `read` returns
  the `.old` header instead of `None`.
- Staging rejects a corrupt `app.db`, a future migration tag, a missing
  header, or invalid `preferences/daemon.json`, and leaves live data
  untouched with no `<data>.restore/` left behind.
- `SweepBlobs` skips (does not race) while a backup holds `backup_lock`.
- Old-format backups and `.raku-backup-*.tmp` leftovers are deleted only after
  a new backup succeeds, and unrelated files survive.

Client:

- `apply_staged` swaps the data, keeps machine-local entries, leaves
  `app.db-wal`/`-shm`, `state.json`, and Debug `app.json` +
  `daemon-settings.json` in `previous` (never moving them onto the restored
  DB), writes the preferences, and keeps `backup_directory`.
- Without `.complete`, nothing changes and the staged folder is removed.
- A bad `preferences/desktop.json` or `preferences/daemon.json` aborts before
  the commit, removes `staged`, returns `RestoreOutcome::Failed`, and leaves
  `data` untouched. The desktop's staging check rejects the same bad
  `desktop.json` before any shutdown.
- Pre-commit crash (`data` missing, `previous` present) recovers `data`.
- Post-commit crash (`data/.complete` still present alongside `previous`)
  completes machine-local moves, writes the remaining preferences, and
  removes `preferences/` and `.complete`. This also works when one or both
  preference files were already applied and removed before the crash.
- With an old `.restore-journal.json` and `.raku-restore-old-*` siblings
  present, launch rolls the old restore back (targeting `~/.raku/settings.json`)
  and keeps the original `app.db`. If that rollback fails, every old file is
  left in place and `apply_staged` returns fatal `Err`.
- Debug builds read and write `temp/daemon-settings.json`, seed it once from
  `~/.raku/settings.json` (preferring it over any stale `temp/settings.json`),
  and never write `~/.raku/settings.json`.
- `previous` with `.previous-at` older than 7 days is moved to
  `<data>.trash-<uuid>`. A freshly swapped `previous` whose directory `mtime`
  is old is kept. A `previous` without `.previous-at` is kept and stamped, and
  then expires 7 days later.
- `apply_staged` never deletes a directory recursively: replaced or expired
  `previous`, abandoned staged folders, and old-format snapshot folders all
  end up as `*.trash-*` siblings. `empty_trash` removes them all, including a
  partly deleted one left by an interrupted earlier run.

## Verification

In the debug app run by the dev watcher (data in `temp/`):

1. Choose a backup folder and confirm `Raku Backup/` appears with a header,
   and that the settings page shows its date, counts, and size.
2. Relaunch within 24 hours: no new backup. Move `createdAt` back a day:
   one new backup replaces it.
3. Change a project name, add an image, then Restore: the app relaunches with
   the old name, the image is gone, `daemon-connection.log` is still there,
   and `temp.previous/` holds the pre-restore data.
4. Kill the app between the two renames (with a debug-only pause in
   `apply_staged`): the next launch opens on the original data.
5. Confirm `~/.raku/settings.json` is unchanged after the debug restore.

Estimated size: about 600–800 lines of code plus tests, including the
launch recovery and the one-release legacy rollback, replacing about 1,900.
