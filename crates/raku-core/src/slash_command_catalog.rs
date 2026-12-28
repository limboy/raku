//! Provider-owned slash-command discovery.
//!
//! The composer must not guess a CLI's built-ins. Providers with a safe,
//! sessionless catalog surface are probed here; providers whose command list
//! is session-scoped publish it through their live driver instead. Every probe
//! runs in the daemon's background workspace operation, never on a render path.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use raku_protocol::composer::{CommandScope, SlashCommand};
use raku_protocol::model::ProviderKind;
use serde_json::{Value, json};

const CLI_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
const COMMAND_CATALOG_CAP: usize = 500;

/// Discover the command surface the installed CLI can expose without creating
/// a provider session. `None` means either that the provider only reports
/// commands from a real session or that its probe failed; filesystem-defined
/// commands remain available as the caller's fallback in both cases.
pub(crate) fn discover(
    provider: ProviderKind,
    binary: &Path,
    project_root: &Path,
) -> Option<Vec<SlashCommand>> {
    let project_root = &probe_directory(project_root)?;
    match provider {
        ProviderKind::Claude => discover_claude(binary, project_root),
        ProviderKind::Codex => discover_codex(binary, project_root),
        ProviderKind::Pi => discover_pi(binary, project_root),
        // Antigravity publishes its session-scoped slash commands on connect
        // via `available_commands_update`.
        ProviderKind::Antigravity => None,
    }
}

/// Where to run a probe for `project_root`. No process can start in a folder
/// that does not exist, as the one holding projectless tasks does not until
/// the first of them; the user's own commands are the same from home.
fn probe_directory(project_root: &Path) -> Option<PathBuf> {
    if project_root.is_dir() {
        Some(project_root.to_path_buf())
    } else {
        dirs::home_dir()
    }
}

fn discover_claude(binary: &Path, project_root: &Path) -> Option<Vec<SlashCommand>> {
    // This is the initialization request used by the Claude Agent SDK. No user
    // message follows it, so the CLI loads local commands without making a
    // model request or persisting a conversation.
    let value =
        crate::claude_metadata::initialize(binary, Some(project_root), "user,project,local")?;
    Some(parse_claude_commands(&value))
}

fn discover_codex(binary: &Path, project_root: &Path) -> Option<Vec<SlashCommand>> {
    let mut command = crate::command_env::command(binary);
    command
        .args(["app-server", "--stdio"])
        .current_dir(project_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    isolate_process_group(&mut command);
    let mut child = crate::command_env::spawn(&mut command).ok()?;
    let Some(mut stdin) = child.stdin.take() else {
        terminate_child(&mut child);
        return None;
    };
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child);
        return None;
    };
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || read_json_lines(stdout, tx));

    let initialize = json!({
        "method": "initialize",
        "id": 0,
        "params": {
            "clientInfo": {
                "name": "raku",
                "title": "Raku",
                "version": env!("CARGO_PKG_VERSION")
            },
            "capabilities": {"experimentalApi": true}
        }
    });
    let commands = if write_json_line(&mut stdin, &initialize).is_ok()
        && recv_rpc_response(&rx, 0, CLI_PROBE_TIMEOUT).is_some()
        && write_json_line(&mut stdin, &json!({"method": "initialized", "params": {}})).is_ok()
    {
        let mut commands = Vec::new();
        // Codex does not publish a TUI command registry, but it does publish
        // the effective feature set backing the native commands Raku bridges.
        // Availability therefore comes from the installed CLI/config rather
        // than from an unconditional Codex list in the composer.
        let feature_request = json!({
            "method": "experimentalFeature/list",
            "id": 1,
            "params": {"cursor": null, "limit": COMMAND_CATALOG_CAP, "threadId": null}
        });
        if write_json_line(&mut stdin, &feature_request).is_ok()
            && let Some(value) = recv_rpc_response(&rx, 1, CLI_PROBE_TIMEOUT)
        {
            commands.extend(parse_codex_command_features(&value));
        }

        let cwd = project_root.to_string_lossy();
        let request = json!({
            "method": "skills/list",
            "id": 2,
            "params": {"cwds": [cwd.as_ref()]}
        });
        if write_json_line(&mut stdin, &request).is_ok() {
            if let Some(value) = recv_rpc_response(&rx, 2, CLI_PROBE_TIMEOUT) {
                commands.extend(parse_codex_skills(&value, project_root));
            }
        }
        Some(commands)
    } else {
        None
    };
    terminate_child(&mut child);
    drop(stdin);
    let _ = reader.join();
    commands
}

fn discover_pi(binary: &Path, project_root: &Path) -> Option<Vec<SlashCommand>> {
    // Catalog reads neither run an agent turn nor need the runtime driver's
    // full-access flag.
    let request = json!({"id": "raku-command-catalog", "type": "get_commands"});
    let input = format!("{request}\n");
    let value = probe_json_lines(
        binary,
        &["--mode", "rpc", "--no-session", "--offline"],
        project_root,
        input.as_bytes(),
        CLI_PROBE_TIMEOUT,
        |value| {
            value.get("id").and_then(Value::as_str) == Some("raku-command-catalog")
                && value.get("success").and_then(Value::as_bool) == Some(true)
        },
        &[("PI_SKIP_VERSION_CHECK", "1")],
    )?;
    Some(parse_pi_commands(&value))
}

pub(crate) fn parse_claude_commands(value: &Value) -> Vec<SlashCommand> {
    let entries = value
        .pointer("/response/response/commands")
        .or_else(|| value.get("commands"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let has_scope_metadata = entries
        .iter()
        .any(|entry| entry.get("builtin").is_some() || entry.get("aliases").is_some())
        || value
            .pointer("/response/response/claude_code_version")
            .or_else(|| value.get("claude_code_version"))
            .is_some()
        || value.get("subtype").and_then(Value::as_str) == Some("commands_changed");
    let commands = entries
        .iter()
        .filter_map(|entry| {
            let scope = match entry.get("builtin").and_then(Value::as_bool) {
                Some(true) => CommandScope::Builtin,
                Some(false) => CommandScope::Skill,
                None if has_scope_metadata => CommandScope::Skill,
                None => CommandScope::Builtin,
            };
            command(
                entry.get("name")?.as_str()?,
                entry.get("description").and_then(Value::as_str),
                scope,
                entry.get("argumentHint").and_then(Value::as_str),
                None,
            )
        })
        .take(COMMAND_CATALOG_CAP)
        .collect::<Vec<_>>();
    // Older CLIs can list both a skill and a builtin under one name. In that
    // wire format the builtin is the command Claude actually resolves.
    let mut canonical = Vec::<SlashCommand>::new();
    for candidate in commands {
        if let Some(known) = canonical
            .iter_mut()
            .find(|known| known.name == candidate.name)
        {
            if candidate.scope == CommandScope::Builtin {
                *known = candidate;
            }
        } else {
            canonical.push(candidate);
        }
    }
    let mut commands = canonical;
    // An actual command name always wins over another command's alias.
    let mut names = commands
        .iter()
        .map(|command| command.name.clone())
        .collect::<std::collections::HashSet<_>>();
    for entry in entries {
        let Some(original) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(|name| name.trim().trim_start_matches('/'))
            .and_then(|name| {
                commands
                    .iter()
                    .find(|command| command.name == name)
                    .cloned()
            })
        else {
            continue;
        };
        for alias in entry
            .get("aliases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if commands.len() >= COMMAND_CATALOG_CAP {
                break;
            }
            if let Some(alias) = command(
                alias,
                Some(&original.description),
                original.scope,
                original.argument_hint.as_deref(),
                None,
            ) && names.insert(alias.name.clone())
            {
                commands.push(alias);
            }
        }
    }
    commands
}

fn parse_codex_command_features(value: &Value) -> Vec<SlashCommand> {
    value
        .pointer("/result/data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|feature| feature.get("enabled").and_then(Value::as_bool) == Some(true))
        .filter_map(
            |feature| match feature.get("name").and_then(Value::as_str)? {
                "fast_mode" => Some(SlashCommand {
                    name: "fast".to_owned(),
                    description: crate::i18n::translate("commands.fast_description"),
                    scope: CommandScope::Builtin,
                    argument_hint: None,
                    template: None,
                }),
                "goals" => Some(SlashCommand {
                    name: "goal".to_owned(),
                    description: crate::i18n::translate("commands.goal_description"),
                    scope: CommandScope::Builtin,
                    argument_hint: Some("[<objective>|clear|edit|pause|resume]".to_owned()),
                    template: None,
                }),
                _ => None,
            },
        )
        .collect()
}

pub(crate) fn parse_codex_skills(value: &Value, project_root: &Path) -> Vec<SlashCommand> {
    let data = value.pointer("/result/data").and_then(Value::as_array);
    let cwd = project_root.to_string_lossy();
    let entries = data.into_iter().flatten();
    let matching = entries
        .clone()
        .find(|entry| entry.get("cwd").and_then(Value::as_str) == Some(cwd.as_ref()));
    let skills = if let Some(entry) = matching {
        entry
            .get("skills")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
    } else {
        entries
            .flat_map(|entry| {
                entry
                    .get("skills")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .collect()
    };
    skills
        .into_iter()
        .filter(|skill| skill.get("enabled").and_then(Value::as_bool) != Some(false))
        .filter_map(|skill| {
            let description = skill
                .get("shortDescription")
                .or_else(|| skill.pointer("/interface/shortDescription"))
                .or_else(|| skill.get("description"))
                .and_then(Value::as_str);
            command(
                skill.get("name")?.as_str()?,
                description,
                CommandScope::Skill,
                None,
                None,
            )
        })
        .take(COMMAND_CATALOG_CAP)
        .collect()
}

pub(crate) fn codex_reported_skills(
    value: &Value,
    project_root: &Path,
) -> Vec<crate::model::ReportedCommand> {
    parse_codex_skills(value, project_root)
        .into_iter()
        .map(|command| crate::model::ReportedCommand {
            name: command.name,
            description: command.description,
            scope: Some(command.scope),
            argument_hint: command.argument_hint,
        })
        .collect()
}

pub(crate) fn parse_pi_commands(value: &Value) -> Vec<SlashCommand> {
    value
        .pointer("/data/commands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let source = entry.get("source").and_then(Value::as_str);
            let raw_name = entry.get("name")?.as_str()?;
            let name = source
                .filter(|source| *source == "skill")
                .and_then(|_| raw_name.strip_prefix("skill:"))
                .unwrap_or(raw_name);
            let scope = match source {
                Some("skill") => CommandScope::Skill,
                Some("prompt") => {
                    match entry.pointer("/sourceInfo/scope").and_then(Value::as_str) {
                        Some("project") => CommandScope::Project,
                        _ => CommandScope::User,
                    }
                }
                _ => CommandScope::Builtin,
            };
            command(
                name,
                entry.get("description").and_then(Value::as_str),
                scope,
                entry.pointer("/input/hint").and_then(Value::as_str),
                None,
            )
        })
        .take(COMMAND_CATALOG_CAP)
        .collect()
}

fn command(
    raw_name: &str,
    description: Option<&str>,
    scope: CommandScope,
    argument_hint: Option<&str>,
    template: Option<&str>,
) -> Option<SlashCommand> {
    let name = raw_name.trim().trim_start_matches('/');
    if name.is_empty() || name.chars().any(char::is_whitespace) {
        return None;
    }
    Some(SlashCommand {
        name: name.to_owned(),
        description: description.unwrap_or_default().trim().to_owned(),
        scope,
        argument_hint: argument_hint
            .map(str::trim)
            .filter(|hint| !hint.is_empty())
            .map(str::to_owned),
        template: template
            .map(str::trim)
            .filter(|template| !template.is_empty())
            .map(str::to_owned),
    })
}

#[allow(clippy::too_many_arguments)]
fn probe_json_lines(
    binary: &Path,
    args: &[&str],
    cwd: &Path,
    input: &[u8],
    timeout: Duration,
    matches: impl Fn(&Value) -> bool,
    env: &[(&str, &str)],
) -> Option<Value> {
    let mut command = crate::command_env::command(binary);
    command
        .args(args)
        .current_dir(cwd)
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    isolate_process_group(&mut command);
    let mut child = crate::command_env::spawn(&mut command).ok()?;
    let Some(mut stdin) = child.stdin.take() else {
        terminate_child(&mut child);
        return None;
    };
    let Some(stdout) = child.stdout.take() else {
        terminate_child(&mut child);
        return None;
    };
    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || read_json_lines(stdout, tx));
    let result = if stdin.write_all(input).is_ok() && stdin.flush().is_ok() {
        drop(stdin);
        recv_matching(&rx, timeout, matches)
    } else {
        None
    };
    terminate_child(&mut child);
    let _ = reader.join();
    result
}

fn read_json_lines(reader: impl Read, tx: mpsc::Sender<Value>) {
    for line in BufReader::new(reader).lines().map_while(Result::ok) {
        if line.len() > MAX_CAPTURE_BYTES {
            continue;
        }
        if let Ok(value) = serde_json::from_str(&line)
            && tx.send(value).is_err()
        {
            break;
        }
    }
}

fn recv_matching(
    rx: &Receiver<Value>,
    timeout: Duration,
    matches: impl Fn(&Value) -> bool,
) -> Option<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let value = rx.recv_timeout(remaining).ok()?;
        if matches(&value) {
            return Some(value);
        }
    }
}

fn recv_rpc_response(rx: &Receiver<Value>, id: u64, timeout: Duration) -> Option<Value> {
    recv_matching(rx, timeout, |value| {
        value.get("id").and_then(Value::as_u64) == Some(id)
    })
}

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn isolate_process_group(command: &mut Command) {
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
}

fn terminate_child(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_folder_is_probed_from_home() {
        let existing = std::env::temp_dir();
        assert_eq!(probe_directory(&existing), Some(existing.clone()));
        let missing = existing.join(format!("raku-missing-{}", uuid::Uuid::new_v4()));
        assert_eq!(probe_directory(&missing), dirs::home_dir());
    }

    #[test]
    fn parses_claude_initialization_metadata() {
        let commands = parse_claude_commands(&json!({
            "type": "control_response",
            "response": {
                "request_id": "raku-command-catalog",
                "response": {"commands": [
                    {"name": "compact", "description": "Compact context", "argumentHint": "[focus]", "builtin": true},
                    {"name": "  ", "description": "ignored"}
                ]}
            }
        }));
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "compact");
        assert_eq!(commands[0].description, "Compact context");
        assert_eq!(commands[0].argument_hint.as_deref(), Some("[focus]"));
        assert_eq!(commands[0].scope, CommandScope::Builtin);
    }

    #[test]
    fn claude_skills_and_aliases_keep_their_scope_and_explicit_names_win() {
        let commands = parse_claude_commands(&json!({"commands": [
            {"name":"usage","description":"Account usage","builtin":true,"aliases":["cost","review"]},
            {"name":"review","description":"Project skill","argumentHint":"[files]","aliases":["audit"]}
        ]}));
        let find = |name| {
            commands
                .iter()
                .find(|command| command.name == name)
                .unwrap()
        };
        assert_eq!(find("cost").scope, CommandScope::Builtin);
        assert_eq!(find("review").scope, CommandScope::Skill);
        assert_eq!(find("audit").description, "Project skill");
        assert_eq!(find("audit").argument_hint.as_deref(), Some("[files]"));
        assert_eq!(
            commands
                .iter()
                .filter(|command| command.name == "review")
                .count(),
            1
        );
    }

    #[test]
    fn legacy_commands_stay_builtin_and_leading_slash_aliases_expand() {
        let legacy = parse_claude_commands(&json!({"commands": [
            {"name": "compact", "description": "Compact context"}
        ]}));
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].scope, CommandScope::Builtin);

        let slashed = parse_claude_commands(&json!({"commands": [
            {"name": "/usage", "description": "Account usage", "builtin": true, "aliases": ["/cost"]}
        ]}));
        assert_eq!(slashed.len(), 2);
        assert_eq!(slashed[0].name, "usage");
        assert_eq!(slashed[1].name, "cost");
        assert_eq!(slashed[1].scope, CommandScope::Builtin);
    }

    #[test]
    fn parses_codex_enabled_skills_for_the_requested_cwd() {
        let root = Path::new("/repo");
        let commands = parse_codex_skills(
            &json!({"result": {"data": [
                {"cwd": "/other", "skills": [{"name": "other", "enabled": true, "description": "Other"}]},
                {"cwd": "/repo", "skills": [
                    {"name": "review", "enabled": true, "description": "Long", "shortDescription": "Review changes"},
                    {"name": "off", "enabled": false, "description": "Disabled"}
                ]}
            ]}}),
            root,
        );
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "review");
        assert_eq!(commands[0].description, "Review changes");
        assert_eq!(commands[0].scope, CommandScope::Skill);
    }

    #[test]
    fn derives_codex_native_commands_from_enabled_cli_features() {
        let commands = parse_codex_command_features(&json!({"result": {"data": [
            {"name": "fast_mode", "enabled": true},
            {"name": "goals", "enabled": true},
            {"name": "unrelated", "enabled": true}
        ]}}));
        let fast = commands
            .iter()
            .find(|command| command.name == "fast")
            .expect("enabled fast_mode must expose /fast");
        assert_eq!(fast.scope, CommandScope::Builtin);
        assert!(fast.template.is_none());
        let goal = commands
            .iter()
            .find(|command| command.name == "goal")
            .expect("enabled goals must expose /goal");
        assert_eq!(goal.scope, CommandScope::Builtin);
        assert!(goal.template.is_none());
        assert!(goal.argument_hint.is_some());

        let disabled = parse_codex_command_features(&json!({"result": {"data": [
            {"name": "fast_mode", "enabled": false},
            {"name": "goals", "enabled": false}
        ]}}));
        assert!(disabled.is_empty());
    }

    #[test]
    fn parses_pi_native_shapes() {
        let pi = parse_pi_commands(&json!({"data": {"commands": [
            {"name": "deploy", "description": "Deploy", "source": "prompt", "sourceInfo": {"scope": "project"}},
            {"name": "skill:verify", "description": "Verify", "source": "skill"},
            {"name": "websearch", "description": "Search", "source": "extension"}
        ]}}));
        assert_eq!(pi[0].scope, CommandScope::Project);
        assert_eq!(pi[1].name, "verify");
        assert_eq!(pi[1].scope, CommandScope::Skill);
        assert_eq!(pi[2].scope, CommandScope::Builtin);
    }
}
