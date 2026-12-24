//! Codex CLI session discovery, transcript import, and detached forks.
//!
//! The app-server owns Codex's state database and rollout migration rules, so
//! use its public thread APIs instead of reimplementing `codex resume` by
//! walking private SQLite tables or guessing rollout filenames. These probes
//! are bounded, short-lived, and called only from the daemon's background RPC
//! path — never from a render frame.

use std::io::{BufRead as _, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::{
    AgentTurn, Message, MessageRole, ProviderResumeCursor, ProviderSessionHistory,
    ProviderSessionSummary, TranscriptBlock, TurnStatus,
};

const RPC_TIMEOUT: Duration = Duration::from_secs(10);

fn write_json_line(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    serde_json::to_writer(&mut *writer, value)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

struct CodexAppServerClient {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    rx: mpsc::Receiver<Value>,
    reader: std::thread::JoinHandle<()>,
    next_id: u64,
}

impl CodexAppServerClient {
    fn start(binary: &Path, cwd: &Path, isolate: bool) -> anyhow::Result<Self> {
        let features = if isolate {
            crate::codex_cli::app_server_features(binary)
        } else {
            crate::codex_cli::CodexAppServerFeatures::default()
        };
        if features.disable_feature {
            match Self::start_once(binary, cwd, features) {
                Ok(client) => return Ok(client),
                Err(_) => {
                    return Self::start_once(
                        binary,
                        cwd,
                        crate::codex_cli::CodexAppServerFeatures::default(),
                    );
                }
            }
        }
        Self::start_once(binary, cwd, features)
    }

    fn start_once(
        binary: &Path,
        cwd: &Path,
        features: crate::codex_cli::CodexAppServerFeatures,
    ) -> anyhow::Result<Self> {
        let mut command = crate::command_env::command(binary);
        command.args(["app-server", "--stdio"]);
        crate::codex_cli::isolate_app_server(&mut command, features);
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = crate::command_env::spawn(&mut command)
            .with_context(|| format!("could not start {} app-server", binary.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("Codex app-server stdin is unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("Codex app-server stdout is unavailable"))?;
        let (tx, rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && tx.send(value).is_err()
                {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            stdin: Some(stdin),
            rx,
            reader,
            next_id: 0,
        };
        let init_result = (|| -> anyhow::Result<()> {
            client.raw_request(
                0,
                "initialize",
                json!({
                    "clientInfo": {
                        "name": "raku",
                        "title": "Raku",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "capabilities": { "experimentalApi": true }
                }),
            )?;
            let stdin = client
                .stdin
                .as_mut()
                .ok_or_else(|| anyhow!("Codex app-server stdin closed"))?;
            write_json_line(stdin, &json!({"method": "initialized", "params": {}}))?;
            Ok(())
        })();
        if let Err(error) = init_result {
            let _ = client.finish();
            return Err(error);
        }
        Ok(client)
    }

    fn raw_request(&mut self, id: u64, method: &str, params: Value) -> anyhow::Result<Value> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!("Codex app-server stdin closed"))?;
        write_json_line(
            stdin,
            &json!({
                "method": method,
                "id": id,
                "params": params,
            }),
        )?;
        let deadline = Instant::now() + RPC_TIMEOUT;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| anyhow!("Codex app-server session request timed out"))?;
            let value = self
                .rx
                .recv_timeout(remaining)
                .map_err(|_| anyhow!("Codex app-server session request timed out"))?;
            if value.get("method").is_none() && value.get("id").and_then(Value::as_u64) == Some(id)
            {
                if let Some(error) = value.pointer("/error/message").and_then(Value::as_str) {
                    bail!("Codex rejected the session request: {error}");
                }
                return Ok(value);
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.raw_request(id, method, params)
    }

    fn finish(mut self) -> anyhow::Result<()> {
        // A fork response still leaves a live writer in this app-server. Let EOF
        // flush and close it before handing the new thread to another process.
        // Also wait for stdout to close: the configured CLI may wrap Codex in Node.
        self.stdin.take();
        let shutdown_deadline = Instant::now() + RPC_TIMEOUT;
        let shutdown = (|| -> anyhow::Result<()> {
            loop {
                if let Some(status) = self.child.try_wait()? {
                    if !status.success() {
                        bail!("Codex app-server exited with {status}");
                    }
                    if self.reader.is_finished() {
                        return Ok(());
                    }
                }
                if Instant::now() >= shutdown_deadline {
                    bail!("Codex app-server did not finish closing its session");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        if shutdown.is_err() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if self.reader.is_finished() {
            let _ = self.reader.join();
        }
        shutdown
    }
}

fn app_server_request_in(binary: &Path, cwd: &Path, request: Value) -> anyhow::Result<Value> {
    let mut client = CodexAppServerClient::start(binary, cwd, false)?;
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing Codex app-server method"))?;
    let id = request.get("id").and_then(Value::as_u64).unwrap_or(1);
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    let response = client.raw_request(id, method, params);
    let shutdown = client.finish();
    let response = response?;
    shutdown?;
    Ok(response)
}

pub(crate) fn read_account_rate_limits(binary: &Path) -> anyhow::Result<Value> {
    let cwd = crate::session_catalog::catalog_working_directory()?;
    let mut client = CodexAppServerClient::start(binary, &cwd, true)?;
    let response = client.request("account/rateLimits/read", json!({}));
    let shutdown = client.finish();
    let response = response?;
    shutdown?;
    Ok(response)
}

/// Create the fork outside the source session's resident app-server. Returning
/// only after this process exits makes the cursor immediately resumable.
pub(crate) fn fork_session_at_turn(
    binary: &Path,
    cwd: &Path,
    thread_id: &str,
    last_turn_id: &str,
) -> anyhow::Result<ProviderResumeCursor> {
    let response = app_server_request_in(
        binary,
        cwd,
        json!({
            "method": "thread/fork",
            "id": 1,
            "params": {
                "threadId": thread_id,
                "lastTurnId": last_turn_id,
                "cwd": cwd,
                "excludeTurns": true,
                "deferGoalContinuation": true
            }
        }),
    )?;
    let thread_id = response
        .pointer("/result/thread/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("Codex returned no forked thread ID."))?;
    Ok(ProviderResumeCursor::Codex {
        thread_id: thread_id.to_owned(),
    })
}

fn title_from_prompt(prompt: &str) -> Option<String> {
    let mut title = prompt
        .split_whitespace()
        .take(7)
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        return None;
    }
    if title.chars().count() > 54 {
        title = format!("{}…", title.chars().take(53).collect::<String>());
    }
    Some(title)
}

fn parse_session_summaries(response: &Value, limit: usize) -> Vec<ProviderSessionSummary> {
    response
        .pointer("/result/data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|thread| {
            thread.get("ephemeral").and_then(Value::as_bool) != Some(true)
                && thread.get("parentThreadId").is_none_or(Value::is_null)
        })
        .filter_map(|thread| {
            let id = thread.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let cwd = PathBuf::from(thread.get("cwd").and_then(Value::as_str)?);
            if !cwd.is_absolute() || !cwd.is_dir() {
                return None;
            }
            let title = thread
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    thread
                        .get("preview")
                        .and_then(Value::as_str)
                        .and_then(title_from_prompt)
                })?;
            let created_at = thread
                .get("createdAt")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            let updated_at = thread
                .get("recencyAt")
                .and_then(Value::as_u64)
                .or_else(|| thread.get("updatedAt").and_then(Value::as_u64))
                .unwrap_or(created_at)
                .max(created_at);
            Some(ProviderSessionSummary {
                cursor: ProviderResumeCursor::Codex {
                    thread_id: id.to_owned(),
                },
                title,
                cwd,
                created_at,
                updated_at,
            })
        })
        .take(limit)
        .collect()
}

/// Ask Codex for CLI-owned threads, excluding exec, editor, app-server and
/// sub-agent rollouts. Raku-created app-server threads are filtered again by
/// native cursor in the daemon catalog.
pub fn list_provider_sessions(
    binary: &Path,
    limit: usize,
    excluded_thread_ids: &[String],
) -> anyhow::Result<Vec<ProviderSessionSummary>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let cwd = crate::session_catalog::catalog_working_directory()?;
    let mut client = CodexAppServerClient::start(binary, &cwd, true)?;
    let mut modern_params = json!({
        "limit": limit,
        "sortKey": "updated_at",
        "sortDirection": "desc",
        "sourceKinds": ["cli"],
        "useStateDbOnly": true
    });
    if !excluded_thread_ids.is_empty() {
        modern_params["excludedThreadIds"] = json!(excluded_thread_ids);
    }
    let response = match client.request("thread/list", modern_params) {
        Ok(response) => Ok(response),
        Err(_) => client.request(
            "thread/list",
            json!({
                "limit": limit,
                "sortKey": "updated_at",
                "sortDirection": "desc",
                "sourceKinds": ["cli"]
            }),
        ),
    };
    let shutdown = client.finish();
    let response = response?;
    shutdown?;
    Ok(parse_session_summaries(&response, limit))
}

fn codex_user_text(item: &Value) -> Option<String> {
    let text = item
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter(|content| content.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|content| content.get("text").and_then(Value::as_str))
        // Raku's hidden agents note rides as its own input item.
        .filter(|text| !crate::model::is_subagent_agents_note(text))
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.trim().is_empty()).then_some(text)
}

/// A standalone native maintenance turn must not become a conversation turn.
pub(crate) fn is_compaction_turn(turn: &Value) -> bool {
    turn.get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items
                .iter()
                .any(|item| item.get("type").and_then(Value::as_str) == Some("contextCompaction"))
                && items.iter().all(|item| {
                    matches!(
                        item.get("type").and_then(Value::as_str),
                        Some("contextCompaction" | "reasoning")
                    )
                })
        })
}

#[cfg(test)]
fn parse_session_history(response: &Value, visible_turn_limit: usize) -> ProviderSessionHistory {
    let native_turns = response
        .pointer("/result/thread/turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    parse_session_history_turns(native_turns, visible_turn_limit)
}

pub(crate) fn reconstruct_desc_turn_pages(pages: Vec<Vec<Value>>) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut desc_turns = Vec::new();
    for turn in pages.into_iter().flatten() {
        if let Some(id) = turn.get("id").and_then(Value::as_str)
            && !seen.insert(id.to_owned())
        {
            continue;
        }
        desc_turns.push(turn);
    }
    desc_turns.reverse();
    desc_turns
}

fn parse_session_history_turns(
    native_turns: &[Value],
    visible_turn_limit: usize,
) -> ProviderSessionHistory {
    let first_visible_turn = native_turns
        .iter()
        .filter(|turn| !is_compaction_turn(turn))
        .count()
        .saturating_sub(visible_turn_limit);
    let mut history = ProviderSessionHistory::default();

    for native_turn in native_turns {
        if is_compaction_turn(native_turn) {
            continue;
        }
        let turn_id = native_turn
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
            .unwrap_or_else(Uuid::new_v4);
        let started_at = native_turn
            .get("startedAt")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let completed_at = native_turn
            .get("completedAt")
            .and_then(Value::as_u64)
            .or(Some(started_at));
        let status = match native_turn.get("status").and_then(Value::as_str) {
            Some("failed") => TurnStatus::Failed,
            Some("interrupted" | "inProgress") => TurnStatus::Interrupted,
            _ => TurnStatus::Completed,
        };
        history.turns.push(AgentTurn {
            id: turn_id,
            turn_count: history.turns.len() + 1,
            status,
            provider_turn_started: true,
            provider_continuations: 0,
            provider_initiated: false,
            provider_resume_at: None,
            model: None,
            reasoning_effort: None,
            group_route: None,
            started_at,
            completed_at,
            checkpoint: None,
        });

        if history.turns.len() <= first_visible_turn {
            continue;
        }
        for item in native_turn
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let (role, content, created_at) = match item.get("type").and_then(Value::as_str) {
                Some("userMessage") => {
                    let Some(content) = codex_user_text(item) else {
                        continue;
                    };
                    (MessageRole::User, content, started_at)
                }
                Some("agentMessage") => {
                    let Some(content) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                    else {
                        continue;
                    };
                    (
                        MessageRole::Assistant,
                        content.to_owned(),
                        completed_at.unwrap_or(started_at),
                    )
                }
                Some("imageGeneration") => {
                    history.transcript_blocks.push(TranscriptBlock {
                        after_message: history.messages.len(),
                        turn_id: Some(turn_id),
                        activities: vec![crate::image_generation::codex_activity(item, true)],
                    });
                    continue;
                }
                _ => continue,
            };
            let mut message = Message::new_for_turn(role, content, turn_id);
            message.created_at = created_at;
            history.messages.push(message);
        }
    }
    history
}

fn retain_recent_messages(history: &mut ProviderSessionHistory, visible_turn_limit: usize) {
    let retained = history
        .turns
        .iter()
        .rev()
        .take(visible_turn_limit)
        .map(|turn| turn.id)
        .collect::<std::collections::HashSet<_>>();
    // Re-anchor image blocks after pruning old messages, retaining only the
    // requested turns. Counting once here keeps a long import linear.
    let mut retained_before = Vec::with_capacity(history.messages.len() + 1);
    retained_before.push(0);
    for message in &history.messages {
        let keep = message.turn_id.is_some_and(|id| retained.contains(&id));
        retained_before.push(retained_before.last().copied().unwrap() + usize::from(keep));
    }
    history.transcript_blocks.retain_mut(|block| {
        let keep = block.turn_id.is_some_and(|id| retained.contains(&id));
        if keep {
            block.after_message = retained_before[block.after_message.min(history.messages.len())];
        }
        keep
    });
    history
        .messages
        .retain(|message| message.turn_id.is_some_and(|id| retained.contains(&id)));
}

struct DescTurnPageCollector {
    pages: Vec<Vec<Value>>,
    seen_ids: std::collections::HashSet<String>,
    non_compaction_count: usize,
    limit: usize,
}

impl DescTurnPageCollector {
    fn new(limit: usize) -> Self {
        Self {
            pages: Vec::new(),
            seen_ids: std::collections::HashSet::new(),
            non_compaction_count: 0,
            limit,
        }
    }

    fn push_page(&mut self, turns: Vec<Value>) -> bool {
        for turn in &turns {
            if let Some(id) = turn.get("id").and_then(Value::as_str)
                && !self.seen_ids.insert(id.to_owned())
            {
                continue;
            }
            if !is_compaction_turn(turn) {
                self.non_compaction_count += 1;
            }
        }
        self.pages.push(turns);
        self.non_compaction_count >= self.limit
    }

    fn into_chronological_turns(self) -> Vec<Value> {
        reconstruct_desc_turn_pages(self.pages)
    }
}

/// Load recent native turns for import. Codex fork and rollback count from the
/// tail, so paginated import stops once `visible_turn_limit` non-compaction
/// turns are gathered (with `thread/read` fallback on older CLIs).
pub fn provider_session_history(
    binary: &Path,
    thread_id: &str,
    visible_turn_limit: usize,
) -> anyhow::Result<ProviderSessionHistory> {
    if thread_id.trim().is_empty() || visible_turn_limit == 0 {
        return Ok(ProviderSessionHistory::default());
    }
    const MAX_TURN_PAGES: usize = 50;
    let cwd = crate::session_catalog::catalog_working_directory()?;
    let mut client = CodexAppServerClient::start(binary, &cwd, true)?;
    let turns_result: anyhow::Result<Vec<Value>> = (|| {
        let mut collector = DescTurnPageCollector::new(visible_turn_limit);
        let mut cursor: Option<String> = None;
        for page_idx in 0..MAX_TURN_PAGES {
            let mut params = json!({
                "threadId": thread_id,
                "limit": 100,
                "sortDirection": "desc",
                "itemsView": "summary"
            });
            if let Some(cursor) = cursor.as_deref() {
                params["cursor"] = json!(cursor);
            }
            match client.request("thread/turns/list", params) {
                Ok(page) => {
                    let turns = page
                        .pointer("/result/data")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let enough = collector.push_page(turns);
                    cursor = page
                        .pointer("/result/nextCursor")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .filter(|next| !next.is_empty());
                    if enough || cursor.is_none() {
                        break;
                    }
                }
                Err(_) if page_idx == 0 => {
                    let legacy = client.request(
                        "thread/read",
                        json!({
                            "threadId": thread_id,
                            "includeTurns": true
                        }),
                    )?;
                    return Ok(legacy
                        .pointer("/result/thread/turns")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default());
                }
                Err(error) => return Err(error),
            }
        }
        Ok(collector.into_chronological_turns())
    })();
    let shutdown = client.finish();
    let turns = turns_result?;
    shutdown?;
    let mut history = parse_session_history_turns(&turns, visible_turn_limit);
    retain_recent_messages(&mut history, visible_turn_limit);
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hidden_agents_note_is_not_part_of_the_users_message() {
        let note = crate::model::subagent_agents_note(&[]);
        let item = serde_json::json!({"type": "userMessage", "content": [
            {"type": "text", "text": "Find the parser"},
            {"type": "text", "text": note},
        ]});
        assert_eq!(codex_user_text(&item).as_deref(), Some("Find the parser"));
    }

    #[test]
    fn image_generation_history_keeps_order_and_reanchors_after_trimming() {
        let first = Uuid::new_v4();
        let last = Uuid::new_v4();
        let response = json!({"result":{"thread":{"turns":[
            {"id":first, "status":"completed", "items":[
                {"type":"userMessage", "content":[{"type":"text", "text":"Old prompt"}]},
                {"type":"imageGeneration", "id":"old", "status":"completed", "result":"iVBORw0KGgo="},
                {"type":"agentMessage", "text":"Old image"}
            ]},
            {"id":last, "status":"completed", "items":[
                {"type":"userMessage", "content":[{"type":"text", "text":"New prompt"}]},
                {"type":"agentMessage", "text":"Before image"},
                {"type":"imageGeneration", "id":"new", "status":"completed", "result":"iVBORw0KGgo="},
                {"type":"agentMessage", "text":"After image"}
            ]}
        ]}}});
        let bounded = parse_session_history(&response, 1);
        assert_eq!(bounded.turns.len(), 2);
        assert_eq!(bounded.messages.len(), 3);
        assert_eq!(bounded.transcript_blocks.len(), 1);
        assert_eq!(bounded.transcript_blocks[0].after_message, 2);
        let mut history = parse_session_history(&response, usize::MAX);
        assert_eq!(history.transcript_blocks[0].after_message, 1);
        assert_eq!(history.transcript_blocks[1].after_message, 4);
        retain_recent_messages(&mut history, 1);
        assert_eq!(history.turns.len(), 2);
        assert_eq!(history.messages.len(), 3);
        assert_eq!(history.transcript_blocks.len(), 1);
        assert_eq!(history.transcript_blocks[0].after_message, 2);
        assert_eq!(history.transcript_blocks[0].turn_id, Some(last));
        assert_eq!(
            history.transcript_blocks[0].activities[0]
                .source_id
                .as_deref(),
            Some("new")
        );
    }

    #[test]
    fn imported_compaction_turns_do_not_shift_conversation_turn_counts() {
        let response = json!({"result":{"thread":{"turns":[
            {"id":"first", "items":[{"type":"userMessage","content":[{"type":"text","text":"first"}]}]},
            {"id":"maintenance", "items":[{"type":"reasoning"},{"type":"contextCompaction"}]},
            {"id":"second", "items":[{"type":"userMessage","content":[{"type":"text","text":"second"}]},{"type":"contextCompaction"},{"type":"agentMessage","text":"done"}]}
        ]}}});
        let history = parse_session_history(&response, usize::MAX);
        assert_eq!(history.turns.len(), 2);
        assert_eq!(history.turns[1].turn_count, 2);
        assert_eq!(
            history
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "done"]
        );
        assert_eq!(history.messages[1].turn_id, Some(history.turns[1].id));
    }

    #[test]
    fn parses_thread_catalog_metadata_and_filters_subagents() {
        let root = std::env::temp_dir();
        let response = json!({"result": {"data": [
            {
                "id": "01900000-0000-7000-8000-000000000001",
                "name": "Resume this thread",
                "preview": "ignored fallback",
                "cwd": root,
                "createdAt": 10,
                "updatedAt": 20,
                "recencyAt": 25,
                "ephemeral": false,
                "parentThreadId": null
            },
            {
                "id": "01900000-0000-7000-8000-000000000002",
                "preview": "sub-agent",
                "cwd": root,
                "createdAt": 10,
                "updatedAt": 20,
                "ephemeral": false,
                "parentThreadId": "01900000-0000-7000-8000-000000000001"
            }
        ]}});

        let sessions = parse_session_summaries(&response, 10);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Resume this thread");
        assert_eq!(sessions[0].updated_at, 25);
    }

    #[test]
    fn imports_recent_turn_text_in_chronological_order() {
        let response = json!({"result": {"thread": {"turns": [
            {
                "id": "01900000-0000-7000-8000-000000000001",
                "status": "completed",
                "startedAt": 10,
                "completedAt": 20,
                "items": [
                    {"type":"userMessage","id":"u1","content":[{"type":"text","text":"first"}]},
                    {"type":"agentMessage","id":"a1","text":"done"}
                ]
            },
            {
                "id": "01900000-0000-7000-8000-000000000002",
                "status": "completed",
                "startedAt": 30,
                "completedAt": 40,
                "items": [
                    {"type":"userMessage","id":"u2","content":[{"type":"text","text":"second"}]},
                    {"type":"agentMessage","id":"a2","text":"later"}
                ]
            }
        ]}}});

        let mut history = parse_session_history(&response, usize::MAX);
        retain_recent_messages(&mut history, 1);
        assert_eq!(history.turns.len(), 2);
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[0].content, "second");
        assert_eq!(history.messages[1].content, "later");
        assert_eq!(history.messages[0].turn_id, Some(history.turns[1].id));
        assert_eq!(history.turns[1].turn_count, 2);
    }

    #[test]
    fn reconstructs_chronological_turns_from_descending_pages() {
        let pages = vec![
            vec![
                json!({"id": "01900000-0000-7000-8000-000000000003", "status": "completed", "items": [
                    {"type": "userMessage", "id": "u3", "content": [{"type": "text", "text": "third"}]},
                    {"type": "agentMessage", "id": "a3", "text": "three"}
                ]}),
                json!({"id": "01900000-0000-7000-8000-000000000002", "status": "completed", "items": [
                    {"type": "userMessage", "id": "u2", "content": [{"type": "text", "text": "second"}]},
                    {"type": "agentMessage", "id": "a2", "text": "two"}
                ]}),
            ],
            vec![
                json!({"id": "01900000-0000-7000-8000-000000000002", "status": "completed", "items": []}),
                json!({"id": "01900000-0000-7000-8000-000000000001", "status": "completed", "items": [
                    {"type": "userMessage", "id": "u1", "content": [{"type": "text", "text": "first"}]},
                    {"type": "agentMessage", "id": "a1", "text": "one"}
                ]}),
            ],
        ];
        let turns = reconstruct_desc_turn_pages(pages);
        assert_eq!(turns.len(), 3);
        let history = parse_session_history_turns(&turns, usize::MAX);
        assert_eq!(history.messages.len(), 6);
        assert_eq!(history.messages[0].content, "first");
        assert_eq!(history.messages[2].content, "second");
        assert_eq!(history.messages[4].content, "third");
    }

    #[test]
    fn turn_page_collector_stops_early_and_deduplicates_compaction_and_boundary_turns() {
        let mut collector = DescTurnPageCollector::new(3);
        assert!(!collector.push_page(vec![
            json!({"id": "t4", "status": "completed", "items": []}),
            json!({"id": "compaction", "items": [{"type": "contextCompaction"}]}),
            json!({"id": "t3", "status": "completed", "items": []}),
        ]));
        assert_eq!(collector.non_compaction_count, 2);

        // Overlapping t3 should not double-count; t2 reaches limit=3 and stops paging.
        assert!(collector.push_page(vec![
            json!({"id": "t3", "status": "completed", "items": []}),
            json!({"id": "t2", "status": "completed", "items": []}),
            json!({"id": "t1", "status": "completed", "items": []}),
        ]));
        let turns = collector.into_chronological_turns();
        let ids = turns
            .iter()
            .filter_map(|t| t.get("id").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(ids, ["t1", "t2", "t3", "compaction", "t4"]);
    }

    #[test]
    fn app_server_client_places_disable_after_subcommand_and_falls_back_on_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "raku-codex-session-cli-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let args_log = dir.join("args.log");
        let script = dir.join("codex");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = 'app-server' ] && [ \"$2\" = '--help' ]; then\n\
                   echo 'Usage: codex app-server [OPTIONS]'\n\
                   echo '  --disable <FEATURE>'\n\
                   exit 0\n\
                 fi\n\
                 for arg in \"$@\"; do\n\
                   if [ \"$arg\" = '--disable' ]; then\n\
                     exit 2\n\
                   fi\n\
                 done\n\
                 while IFS= read -r line; do\n\
                   case \"$line\" in\n\
                     *'\"initialize\"'*) printf '%s\\n' '{{\"id\":0,\"result\":{{}}}}' ;;\n\
                   esac\n\
                 done\n",
                args_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let client = CodexAppServerClient::start(&script, &dir, true).unwrap();
        client.finish().unwrap();

        let logged = std::fs::read_to_string(&args_log).unwrap();
        let lines = logged.lines().collect::<Vec<_>>();
        assert!(lines.iter().any(|line| {
            line.starts_with("app-server --stdio --disable hooks --disable apps --disable plugins")
        }));
        assert!(lines.iter().any(|line| *line == "app-server --stdio"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
