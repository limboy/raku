//! Finding and installing newer releases of the provider CLIs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde_json::Value;

use crate::model::{ProviderKind, parse_cli_version, strip_ansi};

const NPM_REGISTRY: &str = "https://registry.npmjs.org";
/// The manifests Antigravity's own installer and updater read.
const ANTIGRAVITY_MANIFESTS: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
/// Generous, because an update can download hundreds of megabytes.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The newest published release on the channel `binary` follows.
pub fn latest_version(provider: ProviderKind, binary: &Path) -> anyhow::Result<String> {
    match provider {
        ProviderKind::Claude => npm_version("@anthropic-ai/claude-code", claude_channel(binary)),
        ProviderKind::Codex => npm_version("@openai/codex", "latest"),
        ProviderKind::Pi => npm_version("@earendil-works/pi-coding-agent", "latest"),
        ProviderKind::Antigravity => {
            let os = match std::env::consts::OS {
                "macos" => "darwin",
                os => os,
            };
            let arch = match std::env::consts::ARCH {
                "aarch64" => "arm64",
                "x86_64" => "amd64",
                arch => arch,
            };
            published_version(
                &format!("{ANTIGRAVITY_MANIFESTS}/{os}_{arch}.json"),
                "version",
            )
        }
    }
}

fn npm_version(package: &str, tag: &str) -> anyhow::Result<String> {
    published_version(
        &format!("{NPM_REGISTRY}/-/package/{package}/dist-tags"),
        tag,
    )
}

fn published_version(url: &str, field: &str) -> anyhow::Result<String> {
    let (status, body) = crate::usage::http_get(url, &[])?;
    if status != 200 {
        bail!("{url} returned HTTP {status}");
    }
    let body: Value = serde_json::from_str(&body).with_context(|| format!("invalid {url}"))?;
    body.get(field)
        .and_then(Value::as_str)
        .and_then(parse_cli_version)
        .ok_or_else(|| anyhow!("{url} names no {field} version"))
}

/// `claude update` stays on the channel the install follows, so comparing a
/// stable install against `latest` would offer an update it never installs.
fn claude_channel(binary: &Path) -> &'static str {
    let resolved = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    let settings = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".claude")))
        .and_then(|config| std::fs::read(config.join("settings.json")).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    claude_channel_for(&resolved, &settings)
}

fn claude_channel_for(resolved: &Path, settings: &Value) -> &'static str {
    // Homebrew ships one cask per channel and ignores the setting.
    let mut components = resolved.components().map(|part| part.as_os_str());
    if components.any(|part| part == "Caskroom") {
        return match components.next() {
            Some(cask) if cask == "claude-code" => "stable",
            _ => "latest",
        };
    }
    match settings.get("autoUpdatesChannel").and_then(Value::as_str) {
        Some("stable") => "stable",
        _ => "latest",
    }
}

/// Run the CLI's own updater, which knows how that copy was installed, and
/// return the version installed afterward.
pub fn update(provider: ProviderKind, binary: &Path) -> anyhow::Result<String> {
    let mut command = crate::command_env::command(binary);
    command.arg("update");
    if provider == ProviderKind::Pi {
        // Older releases update extensions too unless told otherwise.
        command.arg("--self");
    }
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    let (status, output) = crate::command_env::output_with_timeout(&mut command, UPDATE_TIMEOUT)?;
    if !status.success() {
        bail!(
            "{}",
            failure_message(&output)
                .unwrap_or_else(|| format!("{} update: {status}", provider.command()))
        );
    }
    crate::model::probe_provider_version(binary)
        .ok_or_else(|| anyhow!("{} --version reported no version", provider.command()))
}

/// The line that best explains a failed update: the last one that says it is
/// an error, or else the last one printed.
fn failure_message(output: &str) -> Option<String> {
    let output = strip_ansi(output);
    // Progress output rewrites its line with carriage returns.
    let lines = output
        .split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    lines
        .iter()
        .rev()
        .find(|line| line.to_ascii_lowercase().contains("error"))
        .or(lines.last())
        .map(|line| line.chars().take(300).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_channel_follows_the_install() {
        let native = Path::new("/Users/me/.local/share/claude/versions/2.1.0");
        assert_eq!(claude_channel_for(native, &Value::Null), "latest");
        assert_eq!(
            claude_channel_for(native, &json!({"autoUpdatesChannel": "stable"})),
            "stable"
        );
        assert_eq!(
            claude_channel_for(
                Path::new("/opt/homebrew/Caskroom/claude-code/2.1.0/claude"),
                &Value::Null
            ),
            "stable"
        );
        assert_eq!(
            claude_channel_for(
                Path::new("/opt/homebrew/Caskroom/claude-code@latest/2.1.0/claude"),
                &json!({"autoUpdatesChannel": "stable"})
            ),
            "latest"
        );
    }

    #[test]
    fn failure_message_prefers_the_error_line() {
        assert_eq!(
            failure_message(
                "Checking\r\u{1b}[31mError: no write permission\u{1b}[0m\nTry again later\n"
            )
            .as_deref(),
            Some("Error: no write permission")
        );
        assert_eq!(
            failure_message("Checking\nOffline\n\n").as_deref(),
            Some("Offline")
        );
        assert_eq!(failure_message(" \n"), None);
    }
}
