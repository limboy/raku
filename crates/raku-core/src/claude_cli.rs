//! Optional Claude CLI flags, probed outside the UI and cached per executable.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Features {
    pub safe_mode: bool,
    pub forward_subagent_text: bool,
    pub prompt_suggestions: bool,
}

impl Features {
    fn from_help(help: &str) -> Self {
        let has = |flag| help.split_whitespace().any(|word| word == flag);
        Self {
            safe_mode: has("--safe-mode"),
            forward_subagent_text: has("--forward-subagent-text"),
            prompt_suggestions: has("--prompt-suggestions"),
        }
    }
}

type ExecutableKey = (PathBuf, Option<SystemTime>, u64);

/// CLI help does not initialize a session or run hooks. Follow symlinks and
/// include the executable's timestamp so a CLI upgrade invalidates the cache.
/// Callers are provider workers, never render or measurement paths.
pub(crate) fn features(binary: &Path) -> Features {
    static CACHE: OnceLock<Mutex<HashMap<ExecutableKey, Features>>> = OnceLock::new();
    let path = std::fs::canonicalize(binary).unwrap_or_else(|_| binary.to_owned());
    let metadata = std::fs::metadata(&path).ok();
    let key = (
        path,
        metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok()),
        metadata.as_ref().map_or(0, |metadata| metadata.len()),
    );
    let cache = CACHE.get_or_init(Default::default);
    if let Some(features) = cache.lock().get(&key).copied() {
        return features;
    }
    let mut command = crate::command_env::command(binary);
    command.arg("--help").current_dir(std::env::temp_dir());
    let Some(features) = crate::git_commit::run_capture(&mut command, Duration::from_secs(5))
        .ok()
        .filter(|output| output.status.success())
        .map(|output| Features::from_help(&String::from_utf8_lossy(&output.stdout)))
    else {
        return Features::default();
    };
    cache.lock().insert(key, features);
    features
}

/// Keep OAuth/keychain authentication while removing customizations from
/// one-shot generation. `--bare` also removes that authentication.
pub(crate) fn isolate_generation(command: &mut Command, features: Features) {
    if features.safe_mode {
        command.arg("--safe-mode");
    } else {
        command.args([
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ]);
        command.env("ENABLE_CLAUDEAI_MCP_SERVERS", "false");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_flags_require_an_exact_help_entry() {
        let old = Features::from_help(
            "--print --safe-mode-extra --no-forward-subagent-text --prompt-suggestions-beta",
        );
        assert!(!old.safe_mode && !old.forward_subagent_text && !old.prompt_suggestions);
        let current = Features::from_help(
            "  --safe-mode  Skip customizations\n  --forward-subagent-text  Forward text\n  --prompt-suggestions  Emit suggestions",
        );
        assert!(
            current.safe_mode && current.forward_subagent_text && current.prompt_suggestions
        );
    }

    #[test]
    fn generation_isolation_keeps_auth_and_has_an_older_cli_fallback() {
        for safe_mode in [false, true] {
            let mut command = Command::new("claude");
            isolate_generation(
                &mut command,
                Features {
                    safe_mode,
                    ..Features::default()
                },
            );
            let args = command
                .get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>();
            assert!(!args.iter().any(|arg| arg == "--bare"));
            if safe_mode {
                assert_eq!(args, ["--safe-mode"]);
            } else {
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--mcp-config", r#"{"mcpServers":{}}"#])
                );
                assert!(
                    args.windows(2)
                        .any(|pair| pair == ["--settings", r#"{"disableAllHooks":true}"#])
                );
            }
        }
    }

    #[test]
    fn failed_help_probe_is_not_cached() {
        use std::os::unix::fs::PermissionsExt as _;
        let directory =
            std::env::temp_dir().join(format!("raku-claude-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let binary = directory.join("claude");
        let marker = directory.join("failed-once");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\nif [ ! -f '{}' ]; then\n  touch '{}'\n  exit 1\nfi\nprintf '%s\\n' '--safe-mode --forward-subagent-text'\n",
                marker.display(),
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let first = features(&binary);
        assert!(!first.safe_mode && !first.forward_subagent_text);
        let second = features(&binary);
        assert!(second.safe_mode && second.forward_subagent_text);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
