//! Client-host shell selection for the desktop's local terminal surface.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr, OsString};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

pub fn executable_search_path() -> Option<OsString> {
    let mut directories = std::env::var_os("PATH")
        .as_deref()
        .map(std::env::split_paths)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    if let Some(home) = dirs::home_dir() {
        directories.extend(user_tool_directories(&home));
    }
    directories.extend(system_tool_directories());
    let mut seen = HashSet::new();
    directories.retain(|directory| seen.insert(directory.clone()));
    std::env::join_paths(directories).ok()
}

/// Where per-user package managers put the provider CLIs, in case the
/// inherited `PATH` predates the install.
fn user_tool_directories(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".local/bin"),
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        home.join(".local/share/mise/shims"),
        home.join(".volta/bin"),
    ]
}

fn system_tool_directories() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/sbin"),
        PathBuf::from("/sbin"),
    ]
}

pub fn default_terminal_shell() -> PathBuf {
    let candidates = terminal_shell_candidates(
        account_default_shell(),
        std::env::var_os("SHELL").as_deref(),
    );

    candidates
        .into_iter()
        .find(|shell| shell.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

/// The account's login shell first, then `SHELL`.
///
/// `SHELL` describes whatever launched Raku — a desktop session, the dev
/// watcher, a terminal profile pinned to a different shell — and on macOS it
/// keeps the value the login session started with, so it goes stale the moment
/// someone runs `chsh`. The passwd entry is the shell the user actually chose,
/// which is what a terminal opened inside the app should be. `SHELL` still
/// wins over the platform fallback, so an explicitly exported one is honored
/// when the passwd entry is missing or points at something unusable.
fn terminal_shell_candidates(
    account_shell: Option<PathBuf>,
    shell_environment: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    candidates.extend(account_shell);
    candidates.extend(
        shell_environment
            .filter(|shell| !shell.is_empty())
            .map(PathBuf::from),
    );
    candidates.push(PathBuf::from("/bin/zsh"));
    candidates
}

fn account_default_shell() -> Option<PathBuf> {
    let suggested_size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buffer_size = if suggested_size > 0 {
        suggested_size as usize
    } else {
        16 * 1024
    };
    loop {
        let mut passwd = MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let mut buffer = vec![0_u8; buffer_size];
        let status = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                passwd.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer_size < 1024 * 1024 {
            buffer_size *= 2;
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }
        let shell = unsafe { (*result).pw_shell };
        if shell.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(shell) }.to_bytes();
        return (!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes.to_vec())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_accounts_login_shell_outranks_an_inherited_shell_variable() {
        let candidates = terminal_shell_candidates(
            Some(PathBuf::from("/opt/homebrew/bin/fish")),
            Some(OsStr::new("/bin/zsh")),
        );

        assert_eq!(candidates[0], PathBuf::from("/opt/homebrew/bin/fish"));
        assert_eq!(candidates[1], PathBuf::from("/bin/zsh"));
    }

    #[test]
    fn an_exported_shell_is_still_used_when_the_account_has_none() {
        let candidates = terminal_shell_candidates(None, Some(OsStr::new("/bin/bash")));

        assert_eq!(candidates[0], PathBuf::from("/bin/bash"));
    }

    #[test]
    fn an_empty_shell_variable_falls_back_to_zsh() {
        let candidates = terminal_shell_candidates(None, Some(OsStr::new("")));

        assert_eq!(candidates, [PathBuf::from("/bin/zsh")]);
    }
}
