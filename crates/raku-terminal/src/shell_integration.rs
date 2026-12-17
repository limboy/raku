use std::collections::HashMap;
use std::path::{Path, PathBuf};

const ZSH_ENV: &str = include_str!("../../../resources/shell/zsh/.zshenv");
const ZSH_PROFILE: &str = include_str!("../../../resources/shell/zsh/.zprofile");
const ZSH_RC: &str = include_str!("../../../resources/shell/zsh/.zshrc");
const ZSH_LOGIN: &str = include_str!("../../../resources/shell/zsh/.zlogin");
const BASH_SH: &str = include_str!("../../../resources/shell/bash.sh");
const FISH_FISH: &str = include_str!("../../../resources/shell/fish.fish");

const EMBEDDED_FILES: &[(&str, &str)] = &[
    ("zsh/.zshenv", ZSH_ENV),
    ("zsh/.zprofile", ZSH_PROFILE),
    ("zsh/.zshrc", ZSH_RC),
    ("zsh/.zlogin", ZSH_LOGIN),
    ("bash.sh", BASH_SH),
    ("fish.fish", FISH_FISH),
];

fn has_expected_hooks(dir: &Path) -> bool {
    dir.join("zsh/.zshrc").is_file()
        && dir.join("bash.sh").is_file()
        && dir.join("fish.fish").is_file()
}

fn materialize_embedded_hooks() -> Option<PathBuf> {
    let base = std::env::temp_dir().join("raku-shell-integration");
    for (rel, contents) in EMBEDDED_FILES {
        let target = base.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let unchanged = std::fs::read_to_string(&target)
            .ok()
            .is_some_and(|existing| existing == *contents);
        if !unchanged {
            std::fs::write(&target, contents).ok()?;
        }
    }
    has_expected_hooks(&base).then_some(base)
}

pub(crate) fn resolve_shell_hooks_dir() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(contents) = exe.parent().and_then(Path::parent)
    {
        let bundled = contents.join("Resources/shell");
        if has_expected_hooks(&bundled) {
            return Some(bundled);
        }
    }
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../resources/shell");
    if has_expected_hooks(&dev) {
        return Some(dev);
    }
    materialize_embedded_hooks()
}

/// Prepares interactive login-shell arguments and environment overrides for
/// OSC 133 / OSC 7 integration, failing open to a bare `-l` launch whenever
/// opted out (`RAKU_SHELL_INTEGRATION=0`) or assets are unavailable.
pub(crate) fn prepare_interactive_shell_args_and_env(
    shell: &Path,
    env: &mut HashMap<String, String>,
) -> Vec<String> {
    if env.get("RAKU_SHELL_INTEGRATION").map(String::as_str) == Some("0")
        || std::env::var_os("RAKU_SHELL_INTEGRATION").as_deref() == Some(std::ffi::OsStr::new("0"))
    {
        return vec!["-l".into()];
    }
    let Some(dir) = resolve_shell_hooks_dir() else {
        return vec!["-l".into()];
    };
    let Some(name) = shell.file_name().and_then(|s| s.to_str()) else {
        return vec!["-l".into()];
    };

    match name {
        "zsh" => {
            let zsh_dir = dir.join("zsh");
            if !zsh_dir.join(".zshrc").is_file() {
                return vec!["-l".into()];
            }
            if let Some(orig) = env
                .get("ZDOTDIR")
                .cloned()
                .or_else(|| std::env::var("ZDOTDIR").ok())
                && !orig.is_empty()
            {
                env.insert("RAKU_ORIG_ZDOTDIR".into(), orig);
            }
            env.insert("ZDOTDIR".into(), zsh_dir.to_string_lossy().into_owned());
            vec!["-l".into()]
        }
        "bash" => {
            let rcfile = dir.join("bash.sh");
            if !rcfile.is_file() {
                return vec!["-l".into()];
            }
            env.insert("RAKU_BASH_LOGIN".into(), "1".into());
            vec![
                "--rcfile".into(),
                rcfile.to_string_lossy().into_owned(),
                "-i".into(),
            ]
        }
        "fish" => {
            let fish_init = dir.join("fish.fish");
            if !fish_init.is_file() {
                return vec!["-l".into()];
            }
            let escaped = fish_init.to_string_lossy().replace('\'', "'\\''");
            vec!["-l".into(), "-C".into(), format!("source '{escaped}'")]
        }
        _ => vec!["-l".into()],
    }
}
