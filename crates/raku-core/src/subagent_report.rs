//! Files holding the subagent reports that are too long to hand back whole.
//!
//! They live in the task's workspace, where every provider may read under
//! every access mode, in a directory that ignores itself: no Git status,
//! commit, or checkpoint sees it, and a rewind's `git clean` leaves it alone.
//! A file is only a copy; the subagent's own session keeps the report.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use parking_lot::Mutex;
use uuid::Uuid;

/// Keeps a removal from taking away the directory a store is writing into.
static REPORTS: Mutex<()> = Mutex::new(());

/// `.raku` and `.raku/reports` under `root`.
fn directories(root: &Path) -> [PathBuf; 2] {
    let raku = root.join(".raku");
    let reports = raku.join("reports");
    [raku, reports]
}

/// Whether `path` is a real directory. A link is refused rather than
/// followed: a repository could ship one that leads out of the workspace.
fn is_plain_directory(path: &Path) -> anyhow::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => bail!("{} is not a directory", path.display()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Write `text` to a file that did not exist, so no link is written through.
/// A write that fails partway leaves no file behind.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes()).inspect_err(|_| {
        fs::remove_file(path).ok();
    })
}

/// Ignores everything beside it, itself included.
const IGNORE_ALL: &str = "*\n";

/// Whether `path` is a file as [`store`] writes it. A repository could ship
/// another one, which would let reports into Git and is not ours to delete.
fn ignores_all(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() == IGNORE_ALL.len() as u64)
        && fs::read(path).is_ok_and(|text| text == IGNORE_ALL.as_bytes())
}

/// Store the report of `child`'s turn number `turn` and return its path.
pub fn store(root: &Path, child: Uuid, turn: usize, report: &str) -> anyhow::Result<PathBuf> {
    let _guard = REPORTS.lock();
    let directories = directories(root);
    for directory in &directories {
        if !is_plain_directory(directory)? {
            fs::create_dir(directory)
                .with_context(|| format!("could not create {}", directory.display()))?;
        }
    }
    let [_, reports] = directories;
    let ignore = reports.join(".gitignore");
    match write_new(&ignore, IGNORE_ALL) {
        Ok(()) => {}
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error.into()),
        Err(_) if ignores_all(&ignore) => {}
        Err(_) => bail!("{} does not keep reports out of Git", ignore.display()),
    }
    let path = reports.join(format!("{child}-{turn}.md"));
    match fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    write_new(&path, report).with_context(|| format!("could not write {}", path.display()))?;
    Ok(path)
}

/// Delete every report of `child`, and the directories once they are unused.
pub fn remove(root: &Path, child: Uuid) -> anyhow::Result<()> {
    let _guard = REPORTS.lock();
    let [raku, reports] = directories(root);
    if !is_plain_directory(&raku)? || !is_plain_directory(&reports)? {
        return Ok(());
    }
    let prefix = format!("{child}-");
    let mut in_use = false;
    for entry in fs::read_dir(&reports)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) && name.ends_with(".md") {
            fs::remove_file(entry.path())?;
        } else if name != ".gitignore" {
            in_use = true;
        }
    }
    let ignore = reports.join(".gitignore");
    if !in_use && ignores_all(&ignore) {
        fs::remove_file(ignore).ok();
        // Neither call removes a directory that still holds something.
        fs::remove_dir(&reports).ok();
        fs::remove_dir(&raku).ok();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn workspace() -> PathBuf {
        let root = std::env::temp_dir().join(format!("raku-report-test-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        root
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    fn a_report_stays_out_of_git_and_survives_a_rewind() {
        let root = workspace();
        git(&root, &["init", "-q"]);
        let child = Uuid::new_v4();
        let path = store(&root, child, 1, "first").unwrap();
        assert!(path.starts_with(root.join(".raku/reports")));
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        git(&root, &["add", "-A", "--", "."]);
        assert_eq!(git(&root, &["ls-files"]), "");
        git(&root, &["clean", "-fd", "--", "."]);
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
        // The same turn stored again replaces its report.
        assert_eq!(store(&root, child, 1, "second").unwrap(), path);
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn removal_takes_one_childs_reports_and_then_the_empty_directories() {
        let root = workspace();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        store(&root, first, 1, "a").unwrap();
        store(&root, first, 2, "b").unwrap();
        let kept = store(&root, second, 1, "c").unwrap();
        remove(&root, first).unwrap();
        assert!(kept.exists());
        assert_eq!(fs::read_dir(root.join(".raku/reports")).unwrap().count(), 2);
        remove(&root, second).unwrap();
        assert!(!root.join(".raku").exists());
        remove(&root, second).unwrap();

        // What the project keeps in `.raku` is not ours to delete.
        store(&root, first, 1, "a").unwrap();
        fs::write(root.join(".raku/notes.txt"), "mine").unwrap();
        remove(&root, first).unwrap();
        assert!(root.join(".raku/notes.txt").exists());
        assert!(!root.join(".raku/reports").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_gitignore_the_repository_ships_is_neither_trusted_nor_deleted() {
        use std::os::unix::fs::symlink;
        let root = workspace();
        let child = Uuid::new_v4();
        let reports = root.join(".raku/reports");
        let ignore = reports.join(".gitignore");
        fs::create_dir_all(&reports).unwrap();
        for shipped in ["", "!*.md\n", "*\n!*.md\n"] {
            fs::write(&ignore, shipped).unwrap();
            assert!(store(&root, child, 1, "report").is_err(), "{shipped:?}");
            assert_eq!(fs::read_dir(&reports).unwrap().count(), 1);
            remove(&root, child).unwrap();
            assert_eq!(fs::read_to_string(&ignore).unwrap(), shipped);
        }

        // A link is not trusted even when what it leads to would do.
        fs::remove_file(&ignore).unwrap();
        let target = root.join("shared-ignore");
        fs::write(&target, IGNORE_ALL).unwrap();
        symlink(&target, &ignore).unwrap();
        assert!(store(&root, child, 1, "report").is_err());
        remove(&root, child).unwrap();
        assert!(fs::symlink_metadata(&ignore).unwrap().is_symlink());

        // One that says the same as ours is fine.
        fs::remove_file(&ignore).unwrap();
        fs::write(&ignore, IGNORE_ALL).unwrap();
        store(&root, child, 1, "report").unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_linked_directory_or_file_is_never_written_through() {
        use std::os::unix::fs::symlink;
        let (root, outside) = (workspace(), workspace());
        let child = Uuid::new_v4();
        symlink(&outside, root.join(".raku")).unwrap();
        assert!(store(&root, child, 1, "report").is_err());
        assert!(remove(&root, child).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        fs::remove_file(root.join(".raku")).unwrap();
        let victim = outside.join("victim");
        fs::write(&victim, "safe").unwrap();
        fs::create_dir_all(root.join(".raku/reports")).unwrap();
        symlink(&victim, root.join(format!(".raku/reports/{child}-1.md"))).unwrap();
        let path = store(&root, child, 1, "report").unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), "report");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "safe");
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
}
