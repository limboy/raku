//! Account plan-usage limits per provider, read the way CodexBar reads them:
//! Claude's OAuth credential (macOS keychain first, then
//! `~/.claude/.credentials.json`) calls `api.anthropic.com/api/oauth/usage`; Codex's
//! `~/.codex/auth.json` token calls the ChatGPT backend's usage endpoint; and
//! Pi's OpenCode Go API key (`~/.pi/agent/auth.json`) calls
//! `opencode.ai/zen/go/v1/usage`. Payload shapes were verified against live
//! responses or the providers' own schemas, not guessed.
//!
//! Everything in this module blocks on subprocesses and the network and must
//! run on the background executor. Render reads only the parsed snapshot the
//! app entity stores.

use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;

#[cfg(target_os = "macos")]
use std::process::Command;

use anyhow::{Context as _, anyhow};
use serde_json::Value;

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// The usage endpoint rejects requests without this beta header.
const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
/// User-Agent when the CLI's probed version is not known yet.
const FALLBACK_CLI_VERSION: &str = "2.1.0";

/// The absolute path keeps a shadowed `curl` on `PATH` out of the credential
/// exchange. Windows 10 build 17063 and later ship the same tool in System32.
#[cfg(not(windows))]
const CURL_PATH: &str = "/usr/bin/curl";
#[cfg(windows)]
const CURL_PATH: &str = r"C:\Windows\System32\curl.exe";

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

pub use raku_protocol::usage::{
    PI_OPENCODE_GO_PROVIDER, PlanUsage, PlanWindow, format_tokens, reset_label,
};

struct OauthCredentials {
    access_token: String,
    subscription_type: Option<String>,
    rate_limit_tier: Option<String>,
}

/// Fetch the Claude account's plan usage. Blocking: keychain read, then one
/// HTTPS round trip. Never call from the UI thread.
pub fn fetch_claude_plan_usage(cli_version: Option<&str>) -> anyhow::Result<PlanUsage> {
    let credentials = read_credentials()?;
    let user_agent = format!(
        "claude-code/{}",
        cli_version.unwrap_or(FALLBACK_CLI_VERSION)
    );
    let (status, body) = http_get(
        CLAUDE_USAGE_URL,
        &[
            format!("Authorization: Bearer {}", credentials.access_token),
            format!("anthropic-beta: {OAUTH_BETA_HEADER}"),
            "Accept: application/json".to_owned(),
            format!("User-Agent: {user_agent}"),
        ],
    )?;
    match status {
        200 => {}
        401 | 403 => {
            return Err(anyhow!(tr!(
                "usage_error.signin_cannot_read",
                provider = "Claude Code",
                status = status
            )));
        }
        429 => return Err(anyhow!(tr!("usage_error.rate_limited"))),
        other => return Err(anyhow!(tr!("usage_error.http_status", status = other))),
    }
    let body: Value = serde_json::from_str(&body).context(tr!("usage_error.invalid_json"))?;
    let mut usage = parse_plan_usage(&body, &credentials);
    // The stored credential's tier is login-time metadata and survives plan
    // changes unchanged — verified live: a keychain saying `max_5x` against a
    // profile reporting `max_20x`. The profile's organization tier is the
    // account's current plan, so it wins; the credential label stays as the
    // fallback when the profile is unreachable.
    if let Some(label) = fetch_claude_profile_plan_label(&credentials.access_token, &user_agent) {
        usage.plan_label = Some(label);
    }
    Ok(usage)
}

fn fetch_claude_profile_plan_label(access_token: &str, user_agent: &str) -> Option<String> {
    let (status, body) = http_get(
        CLAUDE_PROFILE_URL,
        &[
            format!("Authorization: Bearer {access_token}"),
            "Accept: application/json".to_owned(),
            format!("User-Agent: {user_agent}"),
        ],
    )
    .ok()?;
    if status != 200 {
        return None;
    }
    profile_plan_label(&serde_json::from_str(&body).ok()?)
}

/// "Max (20x)" from the profile's organization: `organization_type`
/// ("claude_max") names the plan, `rate_limit_tier`
/// ("default_claude_max_20x") carries the usage multiple.
fn profile_plan_label(body: &Value) -> Option<String> {
    let organization = body.get("organization")?;
    let tier = organization.get("rate_limit_tier").and_then(Value::as_str);
    let subscription = organization
        .get("organization_type")
        .and_then(Value::as_str)
        .and_then(|organization_type| organization_type.strip_prefix("claude_"));
    plan_label(subscription, tier)
}

/// Fetch the ChatGPT account's Codex rate limits: `~/.codex/auth.json` holds
/// the OAuth token and account id, and the ChatGPT backend answers with the
/// same primary/secondary windows the CLI's own status view shows. Blocking.
pub fn fetch_codex_plan_usage(binary: Option<&Path>) -> anyhow::Result<PlanUsage> {
    if let Some(binary) = binary
        && let Ok(response) = crate::codex_session::read_account_rate_limits(binary)
        && let Some(usage) = parse_codex_rate_limits_rpc(&response)
    {
        return Ok(usage);
    }
    let path = dirs::home_dir()
        .ok_or_else(|| anyhow!(tr!("usage_error.no_home_directory")))?
        .join(".codex/auth.json");
    let auth: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .with_context(|| tr!("usage_error.read_file", path = path.display()))?,
    )
    .context(tr!("usage_error.codex_auth_invalid"))?;
    let access_token = auth
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow!(tr!("usage_error.codex_access_token_missing")))?;
    let mut headers = vec![
        format!("Authorization: Bearer {access_token}"),
        "Accept: application/json".to_owned(),
        "User-Agent: raku".to_owned(),
    ];
    if let Some(account_id) = auth.pointer("/tokens/account_id").and_then(Value::as_str) {
        headers.push(format!("ChatGPT-Account-Id: {account_id}"));
    }
    let (status, body) = http_get(CODEX_USAGE_URL, &headers)?;
    match status {
        200 => {}
        401 | 403 => {
            return Err(anyhow!(tr!(
                "usage_error.signin_cannot_read",
                provider = "Codex",
                status = status
            )));
        }
        429 => return Err(anyhow!(tr!("usage_error.rate_limited"))),
        other => return Err(anyhow!(tr!("usage_error.http_status", status = other))),
    }
    let body: Value = serde_json::from_str(&body).context(tr!("usage_error.invalid_json"))?;
    parse_codex_plan_usage(&body).ok_or_else(|| anyhow!(tr!("usage_error.no_rate_limit_windows")))
}

/// Fetch the OpenCode Go (or Go Plus) subscription's rolling, weekly, and
/// monthly limits with the API key Pi itself uses. `None` means Pi has no Go
/// key, which hides the plan section instead of reporting an error. Blocking.
pub fn fetch_pi_opencode_go_plan_usage() -> anyhow::Result<Option<PlanUsage>> {
    let Some(api_key) = pi_opencode_api_key(PI_OPENCODE_GO_PROVIDER) else {
        return Ok(None);
    };
    let (status, body) = http_get(
        OPENCODE_GO_USAGE_URL,
        &[
            format!("Authorization: Bearer {api_key}"),
            "Accept: application/json".to_owned(),
            "User-Agent: raku".to_owned(),
        ],
    )?;
    match status {
        200 => {}
        // 401 and 403 lead to different fixes: only 401 rejects the key; a
        // 403 is a valid key on an account without the subscription.
        401 => {
            return Err(anyhow!(tr!(
                "usage_error.opencode_go_key_rejected",
                status = status
            )));
        }
        403 => {
            return Err(anyhow!(
                usage_error_detail(&body)
                    .unwrap_or_else(|| tr!("usage_error.opencode_go_not_entitled"))
            ));
        }
        429 => return Err(anyhow!(tr!("usage_error.rate_limited"))),
        other => return Err(anyhow!(tr!("usage_error.http_status", status = other))),
    }
    let body: Value = serde_json::from_str(&body).context(tr!("usage_error.invalid_json"))?;
    parse_opencode_go_plan_usage(&body)
        .map(Some)
        .ok_or_else(|| anyhow!(tr!("usage_error.no_rate_limit_windows")))
}

/// How long `agy /usage` may take: a Go cold start plus one quota round trip.
const AGY_USAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Reuse a recent `/usage` envelope when switching between Antigravity model
/// groups so one subprocess serves every group; shorter than the UI's 30 s
/// stale-refresh cadence so a settled turn always reads fresh numbers.
const AGY_USAGE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(25);

static AGY_USAGE_ENVELOPE_CACHE: std::sync::Mutex<
    Option<(std::time::Instant, std::path::PathBuf, Value)>,
> = std::sync::Mutex::new(None);

/// Fetch Antigravity's account quota with `agy --output-format json --print
/// /usage`. The read-only slash command answers in print mode without
/// starting an agent turn, spending quota, or creating a conversation
/// (verified against agy 1.5.18: empty `conversation_id`, zero turns and
/// tokens). Blocking: one subprocess plus its network call.
///
/// Quota is per model group (Gemini models; Claude and GPT models), so the
/// result keeps only `model`'s group. Without a model, every group is shown
/// with its name.
pub fn fetch_antigravity_plan_usage(
    binary: &std::path::Path,
    model: Option<&str>,
) -> anyhow::Result<Option<PlanUsage>> {
    let cached = AGY_USAGE_ENVELOPE_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .filter(|(fetched_at, cached_bin, _)| {
            cached_bin == binary && fetched_at.elapsed() < AGY_USAGE_CACHE_TTL
        })
        .map(|(_, _, envelope)| envelope.clone());
    let envelope = match cached {
        Some(envelope) => envelope,
        None => {
            let fetched = run_antigravity_usage_command(binary)?;
            *AGY_USAGE_ENVELOPE_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((
                std::time::Instant::now(),
                binary.to_path_buf(),
                fetched.clone(),
            ));
            fetched
        }
    };
    let names = antigravity_model_names(model);
    Ok(parse_antigravity_plan_usage(&envelope, model, &names))
}

fn run_antigravity_usage_command(binary: &std::path::Path) -> anyhow::Result<Value> {
    let cwd = crate::session_catalog::catalog_working_directory()?;
    let mut command = crate::command_env::command(binary);
    command
        .args(["--output-format", "json", "--print", "/usage"])
        .current_dir(cwd)
        .env("NO_COLOR", "1");
    let output = crate::git_commit::run_capture(&mut command, AGY_USAGE_TIMEOUT)
        .context("could not run agy /usage")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let envelope = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .ok_or_else(|| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            match stderr.lines().map(str::trim).find(|line| !line.is_empty()) {
                Some(line) => anyhow!("agy /usage failed: {line}"),
                None => anyhow!("agy /usage returned no JSON output"),
            }
        })?;
    if envelope.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        let detail = envelope
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!("agy /usage failed ({})", output.status.code().unwrap_or(1))
            });
        return Err(anyhow!(detail));
    }
    Ok(envelope)
}

/// Display names that identify `model` in a quota group's description: the
/// cached catalog's name (`Orchestrator (Neon)` for
/// `gemini-pro-orchestrator-neon`). Reads the model cache file, which is fine
/// on this background path.
fn antigravity_model_names(model: Option<&str>) -> Vec<String> {
    let Some(model) = model else {
        return Vec::new();
    };
    crate::model_catalog::cached_models(crate::model::ProviderKind::Antigravity)
        .into_iter()
        .flatten()
        .filter(|candidate| candidate.id == model)
        .map(|candidate| candidate.name)
        .collect()
}

/// `Gemini 3.8 Flash` and `gemini-3.8-flash` both become `gemini-3-8-flash`,
/// so a group's listed display names can be compared with model ids.
fn antigravity_slug(text: &str) -> String {
    let mut slug = String::new();
    for ch in text.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

/// The models a group's description lists after `Models within this group:`.
fn antigravity_group_models(group: &Value) -> Vec<String> {
    let description = group
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let list = description
        .split_once(':')
        .map_or(description, |(_, list)| list);
    list.split(',')
        .map(|name| name.trim().trim_end_matches('.').trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Whether a group covers `model`: its listed names match the model's
/// catalog name, or its id (`claude-opus-5-5` for `Claude Opus 5.5`,
/// `gpt-oss-120b-medium` for `GPT-OSS 120B`).
fn antigravity_group_matches(group: &Value, model: &str, names: &[String]) -> bool {
    let model_slug = antigravity_slug(model);
    antigravity_group_models(group).iter().any(|listed| {
        let listed_slug = antigravity_slug(listed);
        !listed_slug.is_empty()
            && (names
                .iter()
                .any(|name| antigravity_slug(name) == listed_slug)
                || model_slug == listed_slug
                || model_slug.starts_with(&format!("{listed_slug}-")))
    })
}

fn parse_antigravity_plan_usage(
    envelope: &Value,
    model: Option<&str>,
    names: &[String],
) -> Option<PlanUsage> {
    let groups = envelope
        .pointer("/command/data/groups")
        .and_then(Value::as_array)?;
    let selected = model
        .map(|model| {
            groups
                .iter()
                .filter(|group| antigravity_group_matches(group, model, names))
                .collect::<Vec<_>>()
        })
        .filter(|matched| !matched.is_empty());
    // An unknown or unset model shows every group, each scoped by name, so
    // nothing is attributed to the wrong models.
    let (groups, scoped) = match selected {
        Some(matched) => (matched, false),
        None => (groups.iter().collect(), true),
    };

    let mut windows = Vec::new();
    for group in groups {
        let group_name = group
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let mut buckets = group
            .get("buckets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|bucket| {
                let remaining = bucket.get("remaining_fraction").and_then(Value::as_f64)?;
                let percent = ((1.0 - remaining).clamp(0.0, 1.0) * 1000.0).round() / 10.0;
                let window = bucket
                    .get("window")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let (period, rank) = match window.as_str() {
                    "5h" => (tr!("usage.hour_limit", count = 5), 0),
                    "weekly" => (tr!("usage.weekly_limit"), 1),
                    "monthly" => (tr!("usage.monthly_limit"), 2),
                    _ => (
                        bucket
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| tr!("usage.usage_limit")),
                        3,
                    ),
                };
                let label = if scoped && !group_name.is_empty() {
                    tr!("usage.scoped_limit", period = period, name = group_name)
                } else {
                    period
                };
                // An untouched bucket reports the Unix epoch as its reset.
                let resets_at = parse_reset(bucket.get("reset_time")).filter(|reset| *reset > 0);
                Some((
                    rank,
                    PlanWindow {
                        label,
                        percent,
                        resets_at,
                    },
                ))
            })
            .collect::<Vec<_>>();
        buckets.sort_by_key(|(rank, _)| *rank);
        windows.extend(buckets.into_iter().map(|(_, window)| window));
    }
    (!windows.is_empty()).then(|| PlanUsage {
        plan_label: None,
        windows,
    })
}

/// The endpoint's own sentence, when it sent one: bodies are
/// `{"type":"error","error":{"type":..,"message":..}}`, and the message is
/// the only part that tells an `EntitlementError` from a revoked key.
fn usage_error_detail(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

/// Pi's credential precedence for its OpenCode providers (`opencode` for Zen,
/// `opencode-go` for Go): the provider's `auth.json` entry in
/// `$PI_CODING_AGENT_DIR` (default `~/.pi/agent`), then `OPENCODE_API_KEY`,
/// which Pi reads for both. Blocking file I/O.
pub(crate) fn pi_opencode_api_key(provider: &str) -> Option<String> {
    let agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".pi/agent")))?;
    std::fs::read_to_string(agent_dir.join("auth.json"))
        .ok()
        .and_then(|payload| serde_json::from_str::<Value>(&payload).ok())
        .and_then(|auth| {
            pi_opencode_api_key_from_auth(&auth, provider, |name| std::env::var(name).ok())
        })
        .or_else(|| non_empty(std::env::var("OPENCODE_API_KEY").ok()?))
}

/// Resolve Pi's `{"type":"api_key","key":..,"env":{..}}` entry. A key may be
/// a literal or reference variables as `$NAME`/`${NAME}` (`$$` and `$!`
/// escape), looked up in the entry's own `env` map first. A `!command` key
/// would mean running the user's shell on every refresh, so it is left to
/// the `OPENCODE_API_KEY` fallback.
fn pi_opencode_api_key_from_auth(
    auth: &Value,
    provider: &str,
    process_env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let entry = auth.get(provider)?;
    if entry.get("type").and_then(Value::as_str) != Some("api_key") {
        return None;
    }
    let key = entry.get("key").and_then(Value::as_str)?.trim();
    if key.starts_with('!') {
        return None;
    }
    let lookup = |name: &str| {
        entry
            .pointer(&format!("/env/{name}"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| process_env(name).filter(|value| !value.is_empty()))
    };
    non_empty(resolve_pi_config_template(key, lookup)?)
}

fn resolve_pi_config_template(
    template: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let is_name_start = |c: char| c.is_ascii_alphabetic() || c == '_';
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut resolved = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(dollar) = rest.find('$') {
        resolved.push_str(&rest[..dollar]);
        rest = &rest[dollar + 1..];
        match rest.chars().next() {
            Some(escaped @ ('$' | '!')) => {
                resolved.push(escaped);
                rest = &rest[1..];
            }
            Some('{') => match rest.find('}') {
                Some(end)
                    if rest[1..end].starts_with(is_name_start)
                        && rest[1..end].chars().all(is_name) =>
                {
                    resolved.push_str(&lookup(&rest[1..end])?);
                    rest = &rest[end + 1..];
                }
                Some(end) => {
                    resolved.push('$');
                    resolved.push_str(&rest[..=end]);
                    rest = &rest[end + 1..];
                }
                None => resolved.push('$'),
            },
            Some(c) if is_name_start(c) => {
                let end = rest.find(|c: char| !is_name(c)).unwrap_or(rest.len());
                resolved.push_str(&lookup(&rest[..end])?);
                rest = &rest[end..];
            }
            _ => resolved.push('$'),
        }
    }
    resolved.push_str(rest);
    Some(resolved)
}

fn non_empty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Live shape verified on 2026-11-04. The response does not name the tier,
/// so Go and Go Plus share one label.
fn parse_opencode_go_plan_usage(body: &Value) -> Option<PlanUsage> {
    let usage = body.get("usage")?;
    let windows = [
        ("rolling", tr!("usage.hour_limit", count = 5)),
        ("weekly", tr!("usage.weekly_limit")),
        ("monthly", tr!("usage.monthly_limit")),
    ]
    .into_iter()
    .filter_map(|(key, label)| {
        let window = usage.get(key)?;
        Some(PlanWindow {
            label,
            percent: window
                .get("percent")
                .and_then(Value::as_f64)?
                .clamp(0.0, 100.0),
            resets_at: window
                .get("resetsAt")
                .and_then(Value::as_str)
                .and_then(|reset| chrono::DateTime::parse_from_rfc3339(reset).ok())
                .map(|date| date.timestamp()),
        })
    })
    .collect::<Vec<_>>();
    if windows.is_empty() {
        return None;
    }
    Some(PlanUsage {
        plan_label: Some("OpenCode Go".to_owned()),
        windows,
    })
}

/// Map the ChatGPT backend's usage response (primary/secondary windows in
/// seconds, plus model-scoped `additional_rate_limits`) into the panel's
/// rows.
fn parse_codex_plan_usage(body: &Value) -> Option<PlanUsage> {
    let mut windows = Vec::new();
    if let Some(rate_limit) = body.get("rate_limit") {
        push_codex_windows(&mut windows, rate_limit, None);
    }
    for entry in body
        .get("additional_rate_limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(rate_limit) = entry.get("rate_limit") else {
            continue;
        };
        let name = entry
            .get("limit_name")
            .and_then(Value::as_str)
            .unwrap_or("Model");
        // The Spark bonus lane is promotional quota, not a limit the account
        // plans around; its row is noise next to the real lanes.
        if name.to_ascii_lowercase().contains("spark") {
            continue;
        }
        push_codex_windows(&mut windows, rate_limit, Some(name));
    }
    if windows.is_empty() {
        return None;
    }
    Some(PlanUsage {
        plan_label: openai_plan_label(body.get("plan_type").and_then(Value::as_str)),
        windows,
    })
}

/// The account-wide lanes read "5-hour limit"; a model-scoped lane reads
/// "Weekly · GPT-5.3-Codex-Spark", mirroring the Claude panel's scoped rows.
fn push_codex_windows(windows: &mut Vec<PlanWindow>, rate_limit: &Value, scope: Option<&str>) {
    for key in ["primary_window", "secondary_window"] {
        let Some(window) = rate_limit.get(key).filter(|window| !window.is_null()) else {
            continue;
        };
        let Some(percent) = window.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = window
            .get("limit_window_seconds")
            .and_then(Value::as_i64)
            .map(|seconds| seconds / 60);
        windows.push(PlanWindow {
            label: format_codex_window_label(minutes, scope),
            percent: percent.clamp(0.0, 100.0),
            resets_at: window.get("reset_at").and_then(Value::as_i64),
        });
    }
}

fn format_codex_window_label(minutes: Option<i64>, scope: Option<&str>) -> String {
    let base = window_label_from_minutes(minutes);
    match scope {
        Some(name) => {
            let suffix = tr!("usage.limit_suffix");
            let period = base.strip_suffix(&suffix).unwrap_or(&base);
            tr!("usage.scoped_limit", period = period, name = name)
        }
        None => base,
    }
}

fn is_spark_limit(limit_id: Option<&str>, limit_name: Option<&str>) -> bool {
    [limit_id, limit_name]
        .into_iter()
        .flatten()
        .any(|value| value.to_ascii_lowercase().contains("spark"))
}

fn push_codex_snapshot_windows(
    windows: &mut Vec<PlanWindow>,
    snapshot: &Value,
    scope: Option<&str>,
) {
    for key in ["primary", "secondary"] {
        let Some(window) = snapshot.get(key).filter(|window| !window.is_null()) else {
            continue;
        };
        let Some(percent) = window.get("usedPercent").and_then(Value::as_f64) else {
            continue;
        };
        windows.push(PlanWindow {
            label: format_codex_window_label(
                window.get("windowDurationMins").and_then(Value::as_i64),
                scope,
            ),
            percent: percent.clamp(0.0, 100.0),
            resets_at: window.get("resetsAt").and_then(Value::as_i64),
        });
    }
}

/// Map a single `account/rateLimits/updated` `RateLimitSnapshot` into Raku's
/// quota rows, skipping Spark bonus lanes and scoping non-`codex` buckets.
pub(crate) fn codex_rate_limit_snapshot_usage(snapshot: Option<&Value>) -> Option<PlanUsage> {
    let snapshot = snapshot.filter(|value| !value.is_null())?;
    let limit_id = snapshot.get("limitId").and_then(Value::as_str);
    let limit_name = snapshot
        .get("limitName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if is_spark_limit(limit_id, limit_name) {
        return None;
    }
    let scope = match limit_id {
        None | Some("codex") => None,
        Some(id) => Some(limit_name.unwrap_or(id)),
    };
    let mut windows = Vec::new();
    push_codex_snapshot_windows(&mut windows, snapshot, scope);
    if windows.is_empty() {
        return None;
    }
    Some(PlanUsage {
        plan_label: openai_plan_label(snapshot.get("planType").and_then(Value::as_str)),
        windows,
    })
}

/// Parse an `account/rateLimits/read` RPC response (`GetAccountRateLimitsResponse`).
pub(crate) fn parse_codex_rate_limits_rpc(response: &Value) -> Option<PlanUsage> {
    let result = response.get("result").unwrap_or(response);
    let by_id = result
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object);
    let codex_bucket = by_id
        .and_then(|map| map.get("codex"))
        .filter(|value| !value.is_null());
    let primary = codex_bucket.or_else(|| {
        let fallback = result.get("rateLimits").filter(|value| !value.is_null())?;
        let fallback_id = fallback.get("limitId").and_then(Value::as_str);
        let duplicate_in_by_id = fallback_id.is_some_and(|id| {
            by_id.is_some_and(|map| {
                map.contains_key(id)
                    || map
                        .values()
                        .any(|snap| snap.get("limitId").and_then(Value::as_str) == Some(id))
            })
        });
        (!duplicate_in_by_id).then_some(fallback)
    });

    let mut windows = Vec::new();
    let mut plan_type = None;
    let mut primary_limit_id = None;
    if let Some(primary) = primary {
        plan_type = primary.get("planType").and_then(Value::as_str);
        let limit_id = primary.get("limitId").and_then(Value::as_str);
        let limit_name = primary
            .get("limitName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        primary_limit_id = limit_id.or(codex_bucket.map(|_| "codex"));
        if !is_spark_limit(limit_id, limit_name) {
            let scope = match limit_id {
                None | Some("codex") => None,
                Some(id) => Some(limit_name.unwrap_or(id)),
            };
            push_codex_snapshot_windows(&mut windows, primary, scope);
        }
    }

    if let Some(map) = by_id {
        let mut keys = map.keys().collect::<Vec<_>>();
        keys.sort();
        for key in keys {
            if key == "codex" {
                continue;
            }
            let snapshot = &map[key];
            if snapshot.is_null() {
                continue;
            }
            let limit_id = snapshot
                .get("limitId")
                .and_then(Value::as_str)
                .or(Some(key.as_str()));
            if primary_limit_id.is_some_and(|pid| pid == key.as_str() || limit_id == Some(pid)) {
                continue;
            }
            if plan_type.is_none() {
                plan_type = snapshot.get("planType").and_then(Value::as_str);
            }
            let limit_name = snapshot
                .get("limitName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if is_spark_limit(limit_id, limit_name) {
                continue;
            }
            let scope = limit_name.unwrap_or(key.as_str());
            push_codex_snapshot_windows(&mut windows, snapshot, Some(scope));
        }
    }

    if windows.is_empty() {
        return None;
    }
    Some(PlanUsage {
        plan_label: openai_plan_label(plan_type),
        windows,
    })
}

/// "5-hour limit" / "Weekly limit" from a window duration, shared by the
/// Codex stream notification (minutes) and the ChatGPT usage endpoint
/// (seconds, converted by the caller).
pub fn window_label_from_minutes(minutes: Option<i64>) -> String {
    let Some(minutes) = minutes.filter(|minutes| *minutes > 0) else {
        return tr!("usage.usage_limit");
    };
    if minutes < 24 * 60 {
        tr!("usage.hour_limit", count = (minutes + 59) / 60)
    } else if minutes == 7 * 24 * 60 {
        tr!("usage.weekly_limit")
    } else {
        tr!(
            "usage.day_limit",
            count = (minutes + 24 * 60 - 1) / (24 * 60)
        )
    }
}

/// ChatGPT plan names, shared by the Codex stream notification and the usage
/// endpoint. The tier strings themselves encode the usage multiple — plain
/// `pro` is the 20x plan and `prolite` the 5x one (CodexBar ships the same
/// mapping). Unknown tiers stay unlabeled rather than guessing.
pub fn openai_plan_label(plan: Option<&str>) -> Option<String> {
    Some(
        match plan? {
            "free" | "free_workspace" | "guest" => "Free",
            "go" => "Go",
            "plus" => "Plus",
            "pro" => "Pro (20x)",
            "prolite" | "pro_lite" => "Pro (5x)",
            "promax" | "pro_max" => "Pro Max",
            "team" => "Team",
            "business"
            | "self_serve_business_prolite"
            | "self_serve_business_usage_based" => "Business",
            "enterprise"
            | "ent26"
            | "enterprise_cbp_automation"
            | "enterprise_cbp_usage_based"
            | "hc_consumption"
            | "law"
            | "finserv" => "Enterprise",
            "edu" | "education" | "k12" => "Edu",
            "edu_plus" => "Edu Plus",
            "edu_pro" => "Edu Pro",
            "sci" => "Science",
            "sci_plus" => "Science Plus",
            _ => return None,
        }
        .to_owned(),
    )
}

/// The Claude Code OAuth blob: keychain on macOS, with the credentials file as
/// the cross-platform fallback. Claude Code stores the macOS item via
/// `security`, so `security` is on its ACL and this read does not prompt.
fn read_credentials() -> anyhow::Result<OauthCredentials> {
    #[cfg(target_os = "macos")]
    let payload = keychain_payload().or_else(|keychain_error| {
        credentials_file_payload()
            .map_err(|_| keychain_error.context(tr!("usage_error.claude_credentials_missing")))
    })?;
    #[cfg(not(target_os = "macos"))]
    let payload =
        credentials_file_payload().context(tr!("usage_error.claude_credentials_missing"))?;
    parse_credentials(&payload)
}

#[cfg(target_os = "macos")]
fn keychain_payload() -> anyhow::Result<String> {
    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"])
        .stdin(Stdio::null())
        .output()
        .context(tr!("usage_error.run_security"))?;
    if !output.status.success() {
        return Err(anyhow!(tr!(
            "usage_error.keychain_item_missing",
            service = KEYCHAIN_SERVICE
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn credentials_file_payload() -> anyhow::Result<String> {
    let path = dirs::home_dir()
        .ok_or_else(|| anyhow!(tr!("usage_error.no_home_directory")))?
        .join(".claude/.credentials.json");
    std::fs::read_to_string(&path)
        .with_context(|| tr!("usage_error.read_file", path = path.display()))
}

fn parse_credentials(payload: &str) -> anyhow::Result<OauthCredentials> {
    let value: Value = serde_json::from_str(payload.trim())
        .context(tr!("usage_error.claude_credentials_invalid"))?;
    let oauth = value
        .get("claudeAiOauth")
        .ok_or_else(|| anyhow!(tr!("usage_error.claude_oauth_missing")))?;
    let access_token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| anyhow!(tr!("usage_error.claude_access_token_missing")))?
        .to_owned();
    let field = |name: &str| {
        oauth
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
    };
    Ok(OauthCredentials {
        access_token,
        subscription_type: field("subscriptionType"),
        rate_limit_tier: field("rateLimitTier"),
    })
}

/// GET `url` with the given header lines. Headers travel to curl as a config
/// on stdin, never on argv, so bearer tokens cannot show up in the process
/// table. Shared with the usage-history rate-table fetch.
pub fn http_get(url: &str, headers: &[String]) -> anyhow::Result<(u16, String)> {
    let mut child = crate::command_env::plain_command(CURL_PATH)
        .args(["-sS", "--max-time", "15", "-D", "-", "-K", "-", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(tr!("usage_error.run_curl"))?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!(tr!("usage_error.curl_stdin_unavailable")))?;
        for header in headers {
            writeln!(stdin, "header = \"{header}\"").context(tr!("usage_error.configure_curl"))?;
        }
    }
    let output = child
        .wait_with_output()
        .context(tr!("usage_error.curl_did_not_finish"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error = stderr
            .lines()
            .last()
            .map(str::trim)
            .filter(|error| !error.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("usage_error.unknown_error"));
        return Err(anyhow!(tr!("usage_error.curl_failed", error = error)));
    }
    split_status_and_body(&String::from_utf8_lossy(&output.stdout))
}

/// `-D -` prefixes the body with the response headers; the status code is on
/// the first line and the body follows the blank separator line.
fn split_status_and_body(raw: &str) -> anyhow::Result<(u16, String)> {
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| anyhow!(tr!("usage_error.curl_no_status")))?;
    let body = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .map(|(_, body)| body)
        .unwrap_or_default();
    Ok((status, body.to_owned()))
}

fn parse_plan_usage(body: &Value, credentials: &OauthCredentials) -> PlanUsage {
    let mut windows = limit_entry_windows(body);
    if windows.is_empty() {
        windows = flat_field_windows(body);
    }
    PlanUsage {
        plan_label: plan_label(
            credentials.subscription_type.as_deref(),
            credentials.rate_limit_tier.as_deref(),
        ),
        windows,
    }
}

/// The modern shape: a `limits` array whose entries carry a `kind` and, for
/// model-scoped lanes, the model's display name.
fn limit_entry_windows(body: &Value) -> Vec<PlanWindow> {
    let Some(limits) = body.get("limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    limits
        .iter()
        .filter_map(|entry| {
            let label = match entry.get("kind").and_then(Value::as_str)? {
                "session" => tr!("usage.hour_limit", count = 5),
                "weekly_all" => tr!("usage.weekly_all_models"),
                "weekly_scoped" => {
                    let model = entry
                        .pointer("/scope/model/display_name")
                        .and_then(Value::as_str)
                        .unwrap_or("model");
                    tr!("usage.weekly_model", model = model)
                }
                // Overage/credit lanes render elsewhere if ever wanted; the
                // meter mirrors the CLI's three quota rows.
                _ => return None,
            };
            Some(PlanWindow {
                label,
                percent: entry
                    .get("percent")
                    .and_then(Value::as_f64)?
                    .clamp(0.0, 100.0),
                resets_at: parse_reset(entry.get("resets_at")),
            })
        })
        .collect()
}

/// The older flat shape, kept as a fallback for accounts the `limits` array
/// has not reached.
fn flat_field_windows(body: &Value) -> Vec<PlanWindow> {
    CLAUDE_WINDOW_KEYS
        .into_iter()
        .filter_map(|key| {
            let window = body.get(key)?;
            Some(PlanWindow {
                label: claude_window_label(key)?,
                percent: window
                    .get("utilization")
                    .and_then(Value::as_f64)?
                    .clamp(0.0, 100.0),
                resets_at: parse_reset(window.get("resets_at")),
            })
        })
        .collect()
}

/// Claude's quota lanes in panel order. The usage endpoint's flat shape and
/// Claude Code's `rate_limit_event` both key them this way.
const CLAUDE_WINDOW_KEYS: [&str; 4] = [
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
];

fn claude_window_label(key: &str) -> Option<String> {
    Some(match key {
        "five_hour" => tr!("usage.hour_limit", count = 5),
        "seven_day" => tr!("usage.weekly_all_models"),
        "seven_day_opus" => tr!("usage.weekly_model", model = "Opus"),
        "seven_day_sonnet" => tr!("usage.weekly_model", model = "Sonnet"),
        _ => return None,
    })
}

/// Plan rows from the `rate_limit_info` of Claude Code's stream-json
/// `rate_limit_event`. The CLI reads the account's unified quota headers on
/// every model response whatever credential it holds — including a
/// `CLAUDE_CODE_OAUTH_TOKEN` setup token, which the usage endpoint refuses
/// for lacking the `user:profile` scope. Utilization arrives as a fraction
/// with a unix reset time. Only the lanes the response carried are present
/// (`five_hour` and `seven_day` on 2.1.327), so callers merge this into an
/// endpoint snapshot rather than replacing one.
pub fn claude_rate_limit_plan_usage(info: &Value) -> Option<PlanUsage> {
    let lanes = info.get("unifiedWindows")?;
    let windows: Vec<PlanWindow> = CLAUDE_WINDOW_KEYS
        .into_iter()
        .filter_map(|key| {
            let window = lanes.get(key)?;
            Some(PlanWindow {
                label: claude_window_label(key)?,
                percent: (window.get("utilization").and_then(Value::as_f64)? * 100.0)
                    .clamp(0.0, 100.0),
                resets_at: window.get("resetsAt").and_then(Value::as_i64),
            })
        })
        .collect();
    (!windows.is_empty()).then_some(PlanUsage {
        plan_label: None,
        windows,
    })
}

fn parse_reset(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|date| date.timestamp())
}

/// "Max (5x)" from `subscriptionType: "max"` + `rateLimitTier:
/// "default_claude_max_5x"`, matching how the CLI titles its usage panel.
fn plan_label(subscription_type: Option<&str>, rate_limit_tier: Option<&str>) -> Option<String> {
    let tier_words = rate_limit_tier
        .map(|tier| {
            tier.to_ascii_lowercase()
                .split(['_', '-', ' '])
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let base = subscription_type.map(str::to_ascii_lowercase).or_else(|| {
        ["max", "pro", "team", "enterprise"]
            .into_iter()
            .find(|plan| tier_words.iter().any(|word| word == plan))
            .map(str::to_owned)
    })?;
    let mut label = match base.as_str() {
        "max" => "Max".to_owned(),
        "pro" => "Pro".to_owned(),
        "team" => "Team".to_owned(),
        "enterprise" => "Enterprise".to_owned(),
        other => {
            let mut chars = other.chars();
            let first = chars.next()?;
            first.to_uppercase().collect::<String>() + chars.as_str()
        }
    };
    if base == "max"
        && let Some(position) = tier_words.iter().position(|word| word == "max")
        && let Some(multiplier) = tier_words.get(position + 1)
        && multiplier.ends_with('x')
        && multiplier[..multiplier.len() - 1].parse::<u32>().is_ok()
    {
        label = format!("{label} ({multiplier})");
    }
    Some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `agy --output-format json --print /usage` from agy 1.5.18, 2026-11-26,
    /// trimmed of descriptions the parser does not read.
    const AGY_USAGE: &str = r#"{"conversation_id":"","status":"SUCCESS","num_turns":0,
        "command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Models",
             "description":"Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Argon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), Orchestrator (Argon), Gemini 3.8 Flash",
             "buckets":[
                {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9216885566711426,"reset_time":"2026-12-03T08:14:22Z"},
                {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.7185161709785461,"reset_time":"2026-11-26T13:14:22Z"}]},
            {"name":"Claude and GPT models",
             "description":"Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B",
             "buckets":[
                {"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
                {"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}
        ]}}}"#;

    /// Reads the signed-in account's real quota. Run with
    /// `RAKU_LIVE_AGY_BINARY=$(which agy) cargo test -p raku-core live_agy_usage -- --ignored`.
    #[test]
    #[ignore]
    fn live_agy_usage() {
        let binary = std::env::var("RAKU_LIVE_AGY_BINARY").unwrap_or_else(|_| "agy".into());
        let usage = fetch_antigravity_plan_usage(binary.as_ref(), Some("gemini-3.8-flash"))
            .unwrap()
            .expect("agy reported no quota buckets");
        assert_eq!(usage.windows.len(), 2, "{usage:?}");
        assert!(
            usage
                .windows
                .iter()
                .all(|window| (0.0..=100.0).contains(&window.percent))
        );
    }

    #[test]
    fn antigravity_usage_shows_the_models_group_five_hour_first() {
        let envelope: Value = serde_json::from_str(AGY_USAGE).unwrap();

        let gemini =
            parse_antigravity_plan_usage(&envelope, Some("gemini-3.8-flash"), &[]).unwrap();
        assert_eq!(gemini.windows.len(), 2);
        assert_eq!(gemini.windows[0].label, tr!("usage.hour_limit", count = 5));
        assert_eq!(gemini.windows[0].percent, 28.1);
        assert_eq!(gemini.windows[1].label, tr!("usage.weekly_limit"));
        assert_eq!(gemini.windows[1].percent, 7.8);
        assert!(gemini.windows[0].resets_at.is_some());

        // Ids that differ from the listed name only in punctuation still match,
        // and an untouched bucket's epoch reset is no reset at all.
        for model in ["claude-opus-5-5", "gpt-oss-120b-medium"] {
            let third_party = parse_antigravity_plan_usage(&envelope, Some(model), &[]).unwrap();
            assert_eq!(third_party.windows.len(), 2, "{model}");
            assert_eq!(third_party.windows[0].percent, 0.0);
            assert_eq!(third_party.windows[0].resets_at, None);
        }

        // The catalog name places an id whose slug is not listed.
        let orchestrator = parse_antigravity_plan_usage(
            &envelope,
            Some("gemini-pro-orchestrator-neon"),
            &["Orchestrator (Neon)".to_owned()],
        )
        .unwrap();
        assert_eq!(orchestrator.windows[1].percent, 7.8);

        // An unknown or unset model shows every group, scoped by name.
        for model in [None, Some("mystery-model")] {
            let all = parse_antigravity_plan_usage(&envelope, model, &[]).unwrap();
            assert_eq!(all.windows.len(), 4);
            assert!(all.windows[0].label.contains("Gemini Models"));
            assert!(all.windows[2].label.contains("Claude and GPT models"));
        }
    }

    /// Trimmed from a live response captured on 2026-08-07.
    const LIVE_BODY: &str = r#"{
        "five_hour": {"utilization": 41.0, "resets_at": "2026-08-07T14:59:59.729061+00:00"},
        "seven_day": {"utilization": 20.0, "resets_at": "2026-08-13T11:59:59.729091+00:00"},
        "seven_day_opus": null,
        "limits": [
            {"kind": "session", "group": "session", "percent": 41, "severity": "normal",
             "resets_at": "2026-08-07T14:59:59.729061+00:00", "scope": null, "is_active": true},
            {"kind": "weekly_all", "group": "weekly", "percent": 20, "severity": "normal",
             "resets_at": "2026-08-13T11:59:59.729091+00:00", "scope": null, "is_active": false},
            {"kind": "weekly_scoped", "group": "weekly", "percent": 38, "severity": "normal",
             "resets_at": "2026-08-13T11:59:59.729307+00:00",
             "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null},
             "is_active": false}
        ]
    }"#;

    #[test]
    fn claude_rate_limit_event_maps_fractional_lanes_in_panel_order() {
        // Captured from Claude Code 2.1.327 stream-json on a setup token.
        let info: Value = serde_json::from_str(
            r#"{"status":"allowed","resetsAt":1795179600,"rateLimitType":"five_hour",
                "overageStatus":"rejected","isUsingOverage":false,
                "unifiedWindows":{
                    "seven_day":{"utilization":0.53,"resetsAt":1795438800,"status":"allowed"},
                    "five_hour":{"utilization":0.1,"resetsAt":1795179600,"status":"allowed"}}}"#,
        )
        .unwrap();
        let usage = claude_rate_limit_plan_usage(&info).expect("both lanes should map");
        assert_eq!(usage.plan_label, None);
        assert_eq!(usage.windows.len(), 2);
        assert_eq!(usage.windows[0].label, tr!("usage.hour_limit", count = 5));
        assert!((usage.windows[0].percent - 10.0).abs() < 1e-9);
        assert_eq!(usage.windows[0].resets_at, Some(1795179600));
        assert_eq!(usage.windows[1].label, tr!("usage.weekly_all_models"));
        assert!((usage.windows[1].percent - 53.0).abs() < 1e-9);
        assert_eq!(usage.windows[1].resets_at, Some(1795438800));
    }

    #[test]
    fn claude_rate_limit_event_without_lanes_reports_nothing() {
        assert_eq!(
            claude_rate_limit_plan_usage(&serde_json::json!({"status": "allowed"})),
            None
        );
        assert_eq!(
            claude_rate_limit_plan_usage(&serde_json::json!({"unifiedWindows": {}})),
            None
        );
    }

    fn credentials(tier: Option<&str>, subscription: Option<&str>) -> OauthCredentials {
        OauthCredentials {
            access_token: "token".into(),
            subscription_type: subscription.map(str::to_owned),
            rate_limit_tier: tier.map(str::to_owned),
        }
    }

    #[test]
    fn opencode_go_usage_maps_live_subscription_windows() {
        // Response shape captured from the live Go endpoint on 2026-11-04.
        let body: Value = serde_json::from_str(
            r#"{"usage":{
                "rolling":{"status":"ok","percent":5,"resetsAt":"2026-11-04T11:51:56.000Z"},
                "weekly":{"status":"ok","percent":2,"resetsAt":"2026-11-09T00:00:00.000Z"},
                "monthly":{"status":"ok","percent":1,"resetsAt":"2026-12-04T06:08:39.000Z"}
            }}"#,
        )
        .unwrap();
        let usage = parse_opencode_go_plan_usage(&body).expect("all Go windows should map");
        assert_eq!(usage.plan_label.as_deref(), Some("OpenCode Go"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent))
                .collect::<Vec<_>>(),
            [
                ("5-hour limit", 5.0),
                ("Weekly limit", 2.0),
                ("Monthly limit", 1.0),
            ]
        );
        assert!(
            usage
                .windows
                .iter()
                .all(|window| window.resets_at.is_some())
        );
        assert!(parse_opencode_go_plan_usage(&serde_json::json!({"usage": {}})).is_none());
    }

    #[test]
    #[ignore = "requires Pi logged in to OpenCode Go"]
    fn pi_opencode_go_usage_against_the_live_endpoint() {
        let usage = fetch_pi_opencode_go_plan_usage()
            .expect("the Go endpoint should answer")
            .expect("Pi should have an opencode-go key");
        assert_eq!(usage.windows.len(), 3);
    }

    #[test]
    fn opencode_go_error_detail_reads_the_endpoints_sentence() {
        let body = r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#;
        assert_eq!(
            usage_error_detail(body).as_deref(),
            Some("OpenCode Go subscription required.")
        );
        assert_eq!(usage_error_detail("not json"), None);
        assert_eq!(usage_error_detail(r#"{"error":{"message":"  "}}"#), None);
    }

    #[test]
    fn pi_auth_resolves_only_the_requested_opencode_api_key() {
        let no_env = |_: &str| None;
        let auth = serde_json::json!({
            "opencode": {"type": "api_key", "key": "zen-key"},
            "opencode-go": {"type": "api_key", "key": " go-key "}
        });
        assert_eq!(
            pi_opencode_api_key_from_auth(&auth, PI_OPENCODE_GO_PROVIDER, no_env).as_deref(),
            Some("go-key")
        );
        assert_eq!(
            pi_opencode_api_key_from_auth(&auth, "opencode", no_env).as_deref(),
            Some("zen-key")
        );
        assert_eq!(
            pi_opencode_api_key_from_auth(
                &serde_json::json!({"opencode": {"type": "api_key", "key": "zen-key"}}),
                PI_OPENCODE_GO_PROVIDER,
                no_env
            ),
            None
        );
        assert_eq!(
            pi_opencode_api_key_from_auth(
                &serde_json::json!({"opencode-go": {"type": "api_key", "key": "!op read x"}}),
                PI_OPENCODE_GO_PROVIDER,
                no_env
            ),
            None
        );
    }

    #[test]
    fn pi_auth_key_templates_resolve_like_pi() {
        let auth = serde_json::json!({
            "opencode-go": {"type": "api_key", "key": "${GO_KEY}-$SUFFIX$$", "env": {"SUFFIX": "b"}}
        });
        let env = |name: &str| (name == "GO_KEY").then(|| "a".to_owned());
        assert_eq!(
            pi_opencode_api_key_from_auth(&auth, PI_OPENCODE_GO_PROVIDER, env).as_deref(),
            Some("a-b$")
        );
        // A missing variable leaves the key unresolved, as in Pi.
        assert_eq!(
            pi_opencode_api_key_from_auth(&auth, PI_OPENCODE_GO_PROVIDER, |_| None),
            None
        );
    }

    #[test]
    fn parses_the_limits_array_into_the_three_quota_rows() {
        let body: Value = serde_json::from_str(LIVE_BODY).unwrap();
        let usage = parse_plan_usage(
            &body,
            &credentials(Some("default_claude_max_5x"), Some("max")),
        );
        assert_eq!(usage.plan_label.as_deref(), Some("Max (5x)"));
        let rows = usage
            .windows
            .iter()
            .map(|window| (window.label.as_str(), window.percent))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("5-hour limit", 41.0),
                ("Weekly · all models", 20.0),
                ("Weekly · Fable", 38.0),
            ]
        );
        assert!(
            usage
                .windows
                .iter()
                .all(|window| window.resets_at.is_some())
        );
    }

    #[test]
    fn falls_back_to_flat_fields_when_the_limits_array_is_missing() {
        let body: Value = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 12.5, "resets_at": "2026-08-07T14:59:59+00:00"},
                "seven_day": {"utilization": 3.0, "resets_at": "2026-08-13T11:59:59+00:00"},
                "seven_day_opus": {"utilization": 7.0, "resets_at": "2026-08-13T11:59:59+00:00"}
            }"#,
        )
        .unwrap();
        let usage = parse_plan_usage(&body, &credentials(None, Some("pro")));
        assert_eq!(usage.plan_label.as_deref(), Some("Pro"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| window.label.as_str())
                .collect::<Vec<_>>(),
            ["5-hour limit", "Weekly · all models", "Weekly · Opus"]
        );
    }

    #[test]
    fn the_profile_organization_names_the_live_plan() {
        // Shape captured live on 2026-08-07: the keychain still said 5x while
        // the profile reported the account's actual 20x tier.
        let body: Value = serde_json::from_str(
            r#"{
                "account": {"has_claude_max": true},
                "organization": {
                    "organization_type": "claude_max",
                    "billing_type": "stripe_subscription",
                    "rate_limit_tier": "default_claude_max_20x"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(profile_plan_label(&body).as_deref(), Some("Max (20x)"));
        assert_eq!(profile_plan_label(&serde_json::json!({})), None);
    }

    #[test]
    fn plan_labels_cover_tier_multipliers_and_missing_metadata() {
        assert_eq!(
            plan_label(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max (20x)")
        );
        // The tier alone still names the plan.
        assert_eq!(
            plan_label(None, Some("default_claude_max_5x")).as_deref(),
            Some("Max (5x)")
        );
        assert_eq!(plan_label(Some("pro"), None).as_deref(), Some("Pro"));
        assert_eq!(plan_label(None, None), None);
    }

    #[test]
    fn credentials_parse_reads_the_keychain_blob_shape() {
        let parsed = parse_credentials(
            r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-abc",
                "subscriptionType": "max", "rateLimitTier": "default_claude_max_5x"}}"#,
        )
        .unwrap();
        assert_eq!(parsed.access_token, "sk-ant-oat01-abc");
        assert_eq!(parsed.subscription_type.as_deref(), Some("max"));
        assert!(parse_credentials(r#"{"mcpOAuth": {}}"#).is_err());
    }

    #[test]
    fn status_line_and_body_split_from_curl_header_dump() {
        let (status, body) =
            split_status_and_body("HTTP/2 200 \r\ncontent-type: application/json\r\n\r\n{\"a\":1}")
                .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"a\":1}");
    }

    #[test]
    fn codex_usage_endpoint_maps_windows_and_plan() {
        // Shape mirrors the ChatGPT backend response CodexBar decodes.
        let body: Value = serde_json::from_str(
            r#"{
                "plan_type": "plus",
                "rate_limit": {
                    "primary_window":
                        {"used_percent": 37, "reset_at": 1800000000, "limit_window_seconds": 18000},
                    "secondary_window":
                        {"used_percent": 8, "reset_at": 1800500000, "limit_window_seconds": 604800}
                }
            }"#,
        )
        .unwrap();
        let usage = parse_codex_plan_usage(&body).expect("both windows should map");
        assert_eq!(usage.plan_label.as_deref(), Some("Plus"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent, window.resets_at))
                .collect::<Vec<_>>(),
            [
                ("5-hour limit", 37.0, Some(1_800_000_000)),
                ("Weekly limit", 8.0, Some(1_800_500_000)),
            ]
        );
        assert!(parse_codex_plan_usage(&serde_json::json!({"plan_type": "plus"})).is_none());
    }

    #[test]
    fn codex_model_scoped_limits_become_named_rows_except_spark() {
        // Shape captured live on 2026-08-07: a Pro account with a weekly
        // account lane plus model-scoped weekly lanes. The Spark bonus lane
        // is dropped; other scoped lanes keep their named rows.
        let body: Value = serde_json::from_str(
            r#"{
                "plan_type": "pro",
                "rate_limit": {
                    "primary_window":
                        {"used_percent": 99, "limit_window_seconds": 604800, "reset_at": 1786160310},
                    "secondary_window": null
                },
                "additional_rate_limits": [{
                    "limit_name": "GPT-5.3-Codex-Spark",
                    "rate_limit": {
                        "primary_window":
                            {"used_percent": 0, "limit_window_seconds": 604800, "reset_at": 1786720969}
                    }
                }, {
                    "limit_name": "GPT-5.3-Codex",
                    "rate_limit": {
                        "primary_window":
                            {"used_percent": 12, "limit_window_seconds": 604800, "reset_at": 1786720969}
                    }
                }]
            }"#,
        )
        .unwrap();
        let usage = parse_codex_plan_usage(&body).unwrap();
        assert_eq!(usage.plan_label.as_deref(), Some("Pro (20x)"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent))
                .collect::<Vec<_>>(),
            [("Weekly limit", 99.0), ("Weekly · GPT-5.3-Codex", 12.0),]
        );
    }

    #[test]
    fn token_counts_format_like_the_cli_meter() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(87_650), "87.7k");
        assert_eq!(format_tokens(999_600), "1.0M");
        assert_eq!(format_tokens(1_000_000), "1.0M");
    }

    #[test]
    fn reset_labels_stay_relative_until_a_day_out() {
        let now = 1_700_000_000;
        assert_eq!(reset_label(now + 49 * 60, now), "Resets in 49 min");
        assert_eq!(
            reset_label(now + 3 * 3600 + 120, now),
            "Resets in 3 hr 2 min"
        );
        assert_eq!(reset_label(now - 5, now), "Resets soon");
        // Beyond a day the label goes absolute in local time; the exact text
        // depends on the machine's zone, so assert only the shape.
        let far = reset_label(now + 3 * 24 * 3600, now);
        assert!(far.starts_with("Resets ") && !far.contains(" in "), "{far}");
    }

    #[test]
    fn codex_rpc_rate_limits_and_snapshot_filtering_handle_buckets_and_plans() {
        let rpc = serde_json::json!({
            "rateLimits": {
                "limitId": "codex",
                "limitName": null,
                "primary": {"usedPercent": 20, "windowDurationMins": 300, "resetsAt": 1700000100},
                "secondary": {"usedPercent": 45, "windowDurationMins": 10080, "resetsAt": 1700000200},
                "planType": "promax"
            },
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "limitName": null,
                    "primary": {"usedPercent": 20, "windowDurationMins": 300, "resetsAt": 1700000100},
                    "secondary": {"usedPercent": 45, "windowDurationMins": 10080, "resetsAt": 1700000200},
                    "planType": "promax"
                },
                "gpt_6_spark": {
                    "limitId": "gpt_6_spark",
                    "limitName": "GPT-6-Codex-Spark",
                    "primary": {"usedPercent": 99, "windowDurationMins": 10080, "resetsAt": 1700000300},
                    "secondary": null,
                    "planType": "promax"
                },
                "codex_bengalfox": {
                    "limitId": "codex_bengalfox",
                    "limitName": "GPT-6-Max",
                    "primary": {"usedPercent": 12, "windowDurationMins": 10080, "resetsAt": 1700000400},
                    "secondary": null,
                    "planType": "promax"
                }
            }
        });
        let usage = parse_codex_rate_limits_rpc(&rpc).unwrap();
        assert_eq!(usage.plan_label.as_deref(), Some("Pro Max"));
        assert_eq!(usage.windows.len(), 3);
        assert_eq!(usage.windows[0].label, "5-hour limit");
        assert_eq!(usage.windows[1].label, "Weekly limit");
        assert_eq!(usage.windows[2].label, "Weekly · GPT-6-Max");

        assert!(codex_rate_limit_snapshot_usage(rpc.pointer("/rateLimitsByLimitId/gpt_6_spark")).is_none());
        let scoped = codex_rate_limit_snapshot_usage(rpc.pointer("/rateLimitsByLimitId/codex_bengalfox")).unwrap();
        assert_eq!(scoped.windows.len(), 1);
        assert_eq!(scoped.windows[0].label, "Weekly · GPT-6-Max");
        assert_eq!(openai_plan_label(Some("sci_plus")).as_deref(), Some("Science Plus"));
        assert_eq!(openai_plan_label(Some("edu_pro")).as_deref(), Some("Edu Pro"));
        assert_eq!(openai_plan_label(Some("finserv")).as_deref(), Some("Enterprise"));

        // When rateLimitsByLimitId omits "codex" and result.rateLimits points to
        // one of the by-id buckets, it must not emit a duplicate unscoped row.
        let rpc_without_codex = serde_json::json!({
            "rateLimits": {
                "limitId": "codex_bengalfox",
                "limitName": "GPT-6-Max",
                "primary": {"usedPercent": 12, "windowDurationMins": 10080, "resetsAt": 1700000400},
                "secondary": null,
                "planType": "promax"
            },
            "rateLimitsByLimitId": {
                "codex_bengalfox": {
                    "limitId": "codex_bengalfox",
                    "limitName": "GPT-6-Max",
                    "primary": {"usedPercent": 12, "windowDurationMins": 10080, "resetsAt": 1700000400},
                    "secondary": null,
                    "planType": "promax"
                }
            }
        });
        let usage = parse_codex_rate_limits_rpc(&rpc_without_codex).unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].label, "Weekly · GPT-6-Max");
    }
}
