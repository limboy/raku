# Backups

**Status: Plan.** Replaces the current snapshot-and-journal implementation
(`crates/raku-core/src/backup.rs`, `crates/raku-protocol/src/backup.rs`,
`src/app/backup_settings.rs`, and the restore handoff in
`crates/raku-client/src/persistence.rs`) with a smaller design that keeps the
same user-facing feature.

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
  desktop.json           ← DesktopBackup { settings, state } from the desktop
  settings.json          ← DaemonSettings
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
| `desktop.json` | sent by the desktop in the command | `app.json` + `state.json` through `restore_desktop_documents` |
| `settings.json` | daemon's in-memory `DaemonSettings` | `~/.raku/settings.json` |

Everything else in the data directory belongs to the machine, not the backup:
`daemon-connection.log`, `WebView2/`, `updater.json`, `model-cache/`,
`usage-model-rates.json`, legacy `*.db` stubs, and anything added later. A
restore keeps those as they are ([Applying at launch](#applying-at-launch)).
SQLite sidecars (`app.db-wal`, `app.db-shm`, `app.db-journal`), `state.json`,
and `app.json` (in debug builds) live in the data directory too, but they are
**not** machine-local: they belong to the pre-restore state and stay behind in
`<data>.previous` so the restored `app.db` is never paired with pre-restore
WAL/SHM files and `<data>.previous` remains an intact undo copy. Adding a new
backed-up data type means one entry in `OWNED`.

### Creating a backup

There is one daemon entry point, `backup::create(data, directory, desktop,
settings, max_age)`, which runs under the existing `backup_lock`:

1. Recover or clean up `.old`: if `Raku Backup` is missing and
   `Raku Backup.old` exists, an earlier publish was interrupted between its
   two renames, so rename `.old` back first. If both `Raku Backup` and
   `Raku Backup.old` exist, an earlier publish crashed before deleting `.old`,
   so delete `Raku Backup.old` now (otherwise step 4's rename would fail on a
   non-empty target).
2. Read `Raku Backup/backup.json`. If it is valid and younger than `max_age`,
   return it (`created: false`) without doing anything. This is the only
   duplicate guard, kept in one place under the lock so restarts and multiple
   clients cannot create a second daily copy.
3. Build into `Raku Backup.tmp/`, removing any leftover from an earlier run
   first:
   - Run parameterized `VACUUM INTO ?1` from the live database, then `chmod`
     the output `0600` (SQLite creates it with the process umask) and
     `sync_all()` it (SQLite does not fsync `VACUUM INTO` outputs).
   - Copy the owned directories (`blobs/`, `attachments/`, `context/`) and
     `composer-drafts.json` (writing `{}` if absent). Skip symlinks, special
     files, and transient live-write artifacts (`*.partial` in `context/`,
     `.*.tmp` in `attachments/`). Ignore `ErrorKind::NotFound` on entries
     unlinked mid-walk by concurrent session deletion or blob/attachment GC.
   - Write `desktop.json` and `settings.json`, then write `backup.json` last.
4. Open the new `app.db`, run `PRAGMA quick_check`, and call
   `validate_backup_schema` (so a database with unknown future migration tags
   is rejected).
5. Publish: delete any leftover `Raku Backup.old`, rename `Raku Backup` →
   `Raku Backup.old` (if present), rename `Raku Backup.tmp` → `Raku Backup`,
   sync the parent directory, then delete `Raku Backup.old`.

The directory must be absolute and outside the data directory, as now
(`outside_data`). `ReadBackup` does not call `create_dir_all`, so an unplugged
external drive never tries to create mountpoint directories. Files are created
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
    if info is missing or older than 24h {
        wait while dialog_open or busy
        flush task state and composer drafts
        CreateBackup { directory, desktop, max_age: 24h } → (BackupInfo, created)
        store the info (and status message if created)
    }
    sleep until info.created_at + 24h, at most 1h at a time   // clock changes, sleep
}
```

- Because the task reads the header first, the task-state and draft flush
  happens only when a backup is actually due.
- Keep `dialog_open` (or pause the scheduler while a prompt is open) so a 24h
  tick cannot start overwriting `Raku Backup/` while the user is confirming a
  restore or choosing a new directory.
- If `Choose…` or `Turn off` drops the task while a `CreateBackup` RPC is in
  flight, clear `busy` explicitly so the UI cannot stay stuck.
- On failure it shows the error on the settings page and retries in 5
  minutes, as now.
- Removed: `next_automatic_backup_at`, `AUTOMATIC_BACKUP_LIMIT`, the
  list-then-create round trip, and `automatic_generation`. Dropping the
  `gpui::Task` is enough to cancel.

### Restoring

The heavy work happens while the app is running. The launch step is only
renames and small JSON writes. Sibling paths `<data>.restore` and
`<data>.previous` are constructed by appending to `file_name()`, never
`Path::with_extension()` (which breaks if a directory name contains a dot).

#### Staging (Restore button)

1. Confirm with the user (same dialog as now, formatting the path as
   `directory.join(BACKUP_DIR_NAME)`).
2. The daemon runs `StageRestore { directory }`. Under `backup_lock`, it
   removes any leftover `<data>.restore/`, validates `backup.json`, and copies
   the owned entries from `<directory>/Raku Backup/` into `<data>.restore/`, a
   sibling of the data directory on the same volume (for example
   `Application Support/Raku.restore`, or `temp.restore` in debug builds). On
   any error, `<data>.restore/` is removed.
3. In that staged copy it runs `PRAGMA quick_check`, calls
   `validate_backup_schema` **before** loading (because `StateStore::load()`
   runs `apply_migrations()`, which ignores unknown future migration tags),
   loads it with `StateStore::daemon(...).load()` (applying any needed
   migrations), and parses `settings.json`, `desktop.json` (valid
   `DesktopBackup` and matching `APP_STATE_VERSION`), and
   `composer-drafts.json` if present. Validating all of these during staging
   prevents shutting down the daemon and relaunching only to fail at startup.
   Leaving the staged database migrated is fine because there are no checksums
   to keep valid.
4. Write `<data>.restore/.complete` last. A staged folder without it is
   incomplete and is deleted at launch.
5. The desktop calls `shutdown_for_relaunch()` and then `cx.restart()`, as
   now. `is_restoring()` still skips the quit-time saves, so the old process
   writes nothing after staging.

#### Applying at launch

A new `raku_client::restore::apply_staged()` runs first thing in
`daemon::start_process()`. That is before `load_or_create_app_settings`,
before the daemon is spawned, and before `load_window_state()` reads
`state.json`. Only a desktop launch runs it, so a daemon restart from the dev
watcher never applies a restore, with no pending/ready rename needed.

```
let data = data directory; let staged = data.restore; let previous = data.previous;

// 1. Pre-commit crash recovery: an earlier swap stopped between its two renames.
//    If this rename fails, return a fatal error so startup aborts.
if !data.exists() && previous.exists() { rename(previous, data)? }

// 2. Clean up any old-format restore leftovers in `data`.
remove_legacy_restore_artifacts(data)

// 3. Post-commit crash recovery: an earlier launch crashed after `rename(staged, data)`
//    before finishing preference writes and machine-local moves.
if data.join(".complete").exists() {
    finalize_restored_data(data, previous)   // idempotent; removes .complete last
    return Ok(RestoreOutcome::Applied)
}

// 4. Nothing staged (or incomplete staging): prune staged and expired undo folder.
if !staged.join(".complete").exists() {
    remove staged if present
    remove previous if previous/.previous-at is older than 7 days
    return Ok(RestoreOutcome::None)
}

// 5. Pre-commit validation (before mutating `data` or `previous`).
let desktop = parse staged/desktop.json with restore_desktop_documents' checks
let settings = parse staged/settings.json
// On any error above: remove staged, return Ok(RestoreOutcome::Failed(error))

// 6. Atomic-style swap.
remove previous if present
rename(data, previous)                      // on error: drop staged, return Failed
if let Err(err) = rename(staged, data) {    // the commit point
    rename(previous, data)?                 // rollback; if this ALSO fails, return fatal Err!
    remove staged if present
    return Ok(RestoreOutcome::Failed(err))
}

// 7. Idempotent post-commit finalization (shared with step 3):
//    - write previous/.previous-at = now if absent (rename doesn't bump mtime)
//    - move every entry in `previous` into `data` EXCEPT:
//      OWNED, app.db-wal, app.db-shm, app.db-journal, state.json, app.json,
//      .previous-at, and legacy restore files
//    - read current `backup_directory` from default_app_settings_path()
//      (falling back to previous/app.json in Debug if app.json isn't written yet)
//    - write app.json (keeping backup_directory) and state.json from data/desktop.json
//    - write ~/.raku/settings.json atomically (0600) from data/settings.json
//    - remove data/desktop.json, data/settings.json, and data/.complete last
finalize_restored_data(data, previous)
```

- **Two-state recovery plus idempotent finalization, with no journal.**
  - A crash *before* the commit leaves `data` missing and `previous` present;
    step 1 restores `data` on the next launch.
  - A crash *after* the commit leaves `data/.complete` in place; step 3
    finishes moving machine-local items (including `WebView2/` on Windows) and
    writing `app.json`, `state.json`, and `~/.raku/settings.json`, so Debug
    builds can never fall back to a stray `temp/settings.json` and preferences
    are never left stale.
- **Fatal vs. recoverable errors are distinct.** `apply_staged` returns
  `anyhow::Result<RestoreOutcome>` (`None | Applied | Failed(String)`):
  - `Ok(RestoreOutcome::Failed(msg))` means `data` is intact on the original
    installation; `start_process()` continues launching the daemon and returns
    `(DaemonSupervisor, Option<String>)` so `src/lib.rs` passes the error to
    `Raku::new` to show the toast (replacing `.restore-error.json` and
    `take_restore_error`).
  - `Err(_)` is reserved for unrecoverable swap/recovery failure (where `data`
    is missing and `previous` could not be moved back); `start_process()`
    aborts launch so the daemon cannot initialize an empty `data/` over
    missing data and break automatic recovery on the next launch.
- **No long launch timeout.** Launch does no copying, so the 30-minute
  `READY_RESTORE` timeout in `process.rs` goes away. Keep the 30-minute RPC
  timeout in `crates/raku-client/src/client.rs` for `CreateBackup` and
  `StageRestore`, which still copy large snapshots.
- **A free undo.** `<data>.previous` is the complete pre-restore state
  (including its own `app.db-wal`/`-shm`, `state.json`, and Debug `app.json`).
  It is stamped with `.previous-at` at swap time and deleted at launch once 7
  days old. It is not shown in the UI but can be recovered in Finder. This
  replaces the old `Safety` kind.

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
  `path`, `DesktopBackup`, `BACKUP_DIR_NAME` (`"Raku Backup"`), and `OWNED`.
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
- **Leftover restore state.** At launch, `apply_staged` deletes old-format
  `.pending-restore`, `.ready-restore`, `.restore-journal.json`,
  `.restored-desktop.json`, `.restore-error.json`, `.failed-restore-*`,
  `.restore-stage-*`, and `.raku-restore-*` from the data directory. An
  in-progress old journal is not resumed: it is only reachable if a restore
  crashed inside the previous release.
- **Git ignore.** Add `/temp.restore/` and `/temp.previous/` to
  `.gitignore` for debug builds.

## Phases

### Phase 1: Core (`crates/raku-core/src/backup.rs`)

- Rewrite `create`, `read`, and `stage_restore` as above, with `OWNED` and
  `BACKUP_DIR_NAME` shared through `raku-protocol::backup`.
- Delete the manifest, digest, inventory, journal, `restore_on_startup`, and
  their tests.
- Remove the `restore_on_startup` call from `crates/raku-daemon/src/main.rs`.
- Wire the three commands in `crates/raku-core/src/daemon.rs`.

### Phase 2: Launch swap (`crates/raku-client`)

- Add `restore.rs` with `apply_staged` and `RestoreOutcome`. Reuse the parsing
  and normalization in `restore_desktop_documents`, split into a parse step
  and a write step.
- Replace `prepare_pending_restore`, `finish_pending_restore`, and
  `take_restore_error`. Delete the restoring timeout in `process.rs` and
  remove `Command::CreateAutomaticBackup` from the long-RPC match in
  `crates/raku-client/src/client.rs`.
- `src/daemon.rs::start_process` calls `apply_staged` first and returns
  `(DaemonSupervisor, Option<String>)`; `src/lib.rs` passes the optional
  restore error into `Raku::new`, and `src/app.rs` shows the toast from it.

### Phase 3: Desktop (`src/app/backup_settings.rs`, locales)

- Replace the scheduler with the single task above (holding
  `DaemonSupervisor`, keeping `dialog_open`, clearing `busy` on task drop).
- Replace `generation` with a cancellable `refresh_task: Option<gpui::Task<()>>`
  and drop `automatic_generation`.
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
  `Raku Backup` remains.
- Symlinks, special files, and transient `*.partial` / `.*.tmp` entries in
  owned directories are skipped without failing the backup.
- If building fails (for example a future migration tag in `app.db`), the
  existing backup is untouched and no `.tmp` remains.
- Interrupted publish recovery: `.old` present with final missing recovers on
  the next `create`; both `.old` and final present cleans up `.old` so the
  next `create` succeeds.
- The backup directory cannot be inside the data directory, and `read` does
  not create a missing directory.
- Staging rejects a corrupt `app.db`, a future migration tag, a missing
  header, or invalid `desktop.json`/`settings.json`, and leaves live data
  untouched with no `<data>.restore/` left behind.
- Old-format backups and `.raku-backup-*.tmp` leftovers are deleted only after
  a new backup succeeds, and unrelated files survive.

Client:

- `apply_staged` swaps the data, keeps machine-local entries, leaves
  `app.db-wal`/`-shm`, `state.json`, and Debug `app.json` in `previous` (never
  moving them onto the restored DB), writes the preferences, and keeps
  `backup_directory`.
- Without `.complete`, nothing changes and the staged folder is removed.
- A bad `desktop.json` or `settings.json` aborts before the commit, removes
  `staged`, returns `RestoreOutcome::Failed`, and leaves `data` untouched.
- Pre-commit crash (`data` missing, `previous` present) recovers `data`.
- Post-commit crash (`data/.complete` still present alongside `previous`)
  completes machine-local moves, writes preferences/settings, and removes
  `desktop.json`, `settings.json`, and `.complete`.
- `previous` with `.previous-at` older than 7 days is removed; a freshly
  swapped `previous` whose directory `mtime` is old is kept.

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

Estimated size: about 350–450 lines of code plus tests, replacing about 1,900.
