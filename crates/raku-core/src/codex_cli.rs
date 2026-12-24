//! Probing Codex CLI flags before passing optional isolation arguments.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CodexExecFeatures {
    pub(crate) ignore_rules: bool,
    pub(crate) disable_feature: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CodexAppServerFeatures {
    pub(crate) disable_feature: bool,
}

type CacheKey = (PathBuf, Option<SystemTime>, u64);

static EXEC_FEATURES_CACHE: OnceLock<Mutex<HashMap<CacheKey, CodexExecFeatures>>> = OnceLock::new();
static APP_SERVER_FEATURES_CACHE: OnceLock<Mutex<HashMap<CacheKey, CodexAppServerFeatures>>> =
    OnceLock::new();

pub(crate) fn exec_features(binary: &Path) -> CodexExecFeatures {
    cached_probe(
        binary,
        "exec",
        EXEC_FEATURES_CACHE.get_or_init(|| Mutex::new(HashMap::new())),
        parse_exec_help,
    )
}

pub(crate) fn app_server_features(binary: &Path) -> CodexAppServerFeatures {
    cached_probe(
        binary,
        "app-server",
        APP_SERVER_FEATURES_CACHE.get_or_init(|| Mutex::new(HashMap::new())),
        parse_app_server_help,
    )
}

fn cached_probe<T: Copy + Default>(
    binary: &Path,
    subcommand: &str,
    cache: &Mutex<HashMap<CacheKey, T>>,
    parse: fn(&str) -> T,
) -> T {
    let key = cache_key(binary);
    if let Some(ref key) = key
        && let Some(cached) = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(key)
            .copied()
    {
        return cached;
    }

    let Some(help) = probe_help(binary, subcommand) else {
        return T::default();
    };
    let parsed = parse(&help);
    if let Some(key) = key {
        cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, parsed);
    }
    parsed
}

fn cache_key(binary: &Path) -> Option<CacheKey> {
    let canonical = std::fs::canonicalize(binary).ok()?;
    let metadata = std::fs::metadata(&canonical).ok()?;
    Some((canonical, metadata.modified().ok(), metadata.len()))
}

fn probe_help(binary: &Path, subcommand: &str) -> Option<String> {
    let output = crate::command_env::command(binary)
        .args([subcommand, "--help"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) fn parse_exec_help(output: &str) -> CodexExecFeatures {
    CodexExecFeatures {
        ignore_rules: has_flag(output, "--ignore-rules"),
        disable_feature: has_flag(output, "--disable"),
    }
}

pub(crate) fn parse_app_server_help(output: &str) -> CodexAppServerFeatures {
    CodexAppServerFeatures {
        disable_feature: has_flag(output, "--disable"),
    }
}

fn has_flag(help: &str, flag: &str) -> bool {
    help.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | '[' | ']' | '(' | ')'))
        .any(|token| token == flag)
}

fn disable_feature_args(disable_feature: bool) -> &'static [&'static str] {
    if disable_feature {
        &[
            "--disable",
            "hooks",
            "--disable",
            "apps",
            "--disable",
            "plugins",
        ]
    } else {
        &[]
    }
}

/// Inject isolation flags into `codex exec` arguments right after `"exec"`,
/// before options and the trailing positional prompt. Deliberately never passes
/// `--ignore-user-config` because that would discard user `model_provider` /
/// gateway settings.
pub(crate) fn insert_exec_isolation(args: &mut Vec<OsString>, features: CodexExecFeatures) {
    if args.first().and_then(|arg| arg.to_str()) != Some("exec") {
        return;
    }
    let mut flags = Vec::new();
    if features.ignore_rules {
        flags.push(OsString::from("--ignore-rules"));
    }
    flags.extend(
        disable_feature_args(features.disable_feature)
            .iter()
            .map(OsString::from),
    );
    if !flags.is_empty() {
        args.splice(1..1, flags);
    }
}

pub(crate) fn isolate_app_server(command: &mut Command, features: CodexAppServerFeatures) {
    let flags = disable_feature_args(features.disable_feature);
    if !flags.is_empty() {
        command.args(flags);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn parses_exec_and_app_server_flags_from_help_output() {
        let modern_exec =
            "Usage: codex exec [OPTIONS] [PROMPT]\n  --disable <FEATURE>\n  --ignore-rules\n";
        assert_eq!(
            parse_exec_help(modern_exec),
            CodexExecFeatures {
                ignore_rules: true,
                disable_feature: true,
            }
        );

        let older_exec = "Usage: codex exec [OPTIONS] [PROMPT]\n  --sandbox <SANDBOX_MODE>\n";
        assert_eq!(parse_exec_help(older_exec), CodexExecFeatures::default());

        let modern_app_server = "Usage: codex app-server [OPTIONS]\n  --disable <FEATURE>\n";
        assert_eq!(
            parse_app_server_help(modern_app_server),
            CodexAppServerFeatures {
                disable_feature: true,
            }
        );
    }

    #[test]
    fn insert_exec_isolation_places_flags_before_prompt_without_ignoring_user_config() {
        let mut args = vec![
            OsString::from("exec"),
            OsString::from("--sandbox"),
            OsString::from("read-only"),
            OsString::from("my prompt"),
        ];
        insert_exec_isolation(
            &mut args,
            CodexExecFeatures {
                ignore_rules: true,
                disable_feature: true,
            },
        );
        assert_eq!(
            args,
            vec![
                "exec",
                "--ignore-rules",
                "--disable",
                "hooks",
                "--disable",
                "apps",
                "--disable",
                "plugins",
                "--sandbox",
                "read-only",
                "my prompt",
            ]
            .into_iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
        );
        assert!(!args.iter().any(|arg| arg == "--ignore-user-config"));
    }

    #[test]
    fn exec_features_does_not_cache_failed_probes_and_refreshes_after_binary_changes() {
        let dir = std::env::temp_dir().join(format!("raku-codex-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("codex");
        fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        assert_eq!(exec_features(&script), CodexExecFeatures::default());

        fs::write(
            &script,
            "#!/bin/sh\necho '--ignore-rules'\necho '--disable <FEATURE>'\n",
        )
        .unwrap();
        assert_eq!(
            exec_features(&script),
            CodexExecFeatures {
                ignore_rules: true,
                disable_feature: true,
            }
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
