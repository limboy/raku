use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::attachments::{AttachmentUpload, StoredAttachment};
use crate::backup::{BackupInfo, DesktopBackup};
use crate::capabilities::RuntimeCapabilities;
use crate::model::{
    AgentSession, GoalOperation, HostToolLaunch, HostToolResponse, Message, OwnerCapabilities,
    OwnerRequest, PlanDecision, Project, ProviderKind, ProviderProbe, ProviderResumeCursor,
    ProviderSessionHistory, ProviderSessionSummary, TranscriptBlock, UserInputAnswer,
};
use crate::persistence::{
    ComposerDraftChange, ComposerDrafts, PromptActivity, SessionMessageMatch,
};
use crate::provider_session::{ProviderSessionFork, ProviderSessionForkRequest};
use crate::settings::DaemonSettings;
use crate::skills::SkillsCatalog;
use crate::usage::PlanUsage;
use crate::workspace::{WorkspaceOperation, WorkspaceResult};

// v36 lets scheduled runs delegate to subagents.
pub const PROTOCOL_VERSION: u32 = 36;
pub const MAX_WIRE_MESSAGE_BYTES: usize = 48 * 1024 * 1024;
/// Limit on messages before the daemon has authenticated the client,
/// including the hello and its replay cursors.
pub const MAX_HANDSHAKE_MESSAGE_BYTES: usize = 64 * 1024;
pub const DAEMON_TOKEN_ENV: &str = "RAKU_DAEMON_TOKEN";
pub const DAEMON_ADDRESS_ENV: &str = "RAKU_DAEMON_ADDRESS";
pub const APP_EXECUTABLE_ENV: &str = "RAKU_APP_EXECUTABLE";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonReady {
    pub address: String,
    pub protocol_version: u32,
    pub pid: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ClientMessage {
    Hello {
        protocol_version: u32,
        token: String,
        #[serde(default)]
        resume_from: Vec<ReplayCursor>,
        #[serde(default)]
        owner: OwnerCapabilities,
    },
    Request(Request),
    Shutdown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub request_id: Uuid,
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    pub command: Command,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedMessage {
    pub position: usize,
    pub message: Message,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexedTranscriptBlock {
    pub position: usize,
    pub block: TranscriptBlock,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSaveDelta {
    pub base_revision: Uuid,
    pub next_revision: Uuid,
    pub metadata: AgentSession,
    pub message_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_upserts: Vec<IndexedMessage>,
    pub block_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_upserts: Vec<IndexedTranscriptBlock>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplayCursor {
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    /// Identifies the daemon process that assigned `sequence`.
    pub epoch: Uuid,
    pub sequence: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Command {
    /// Resolve the daemon-owned provider runtime for an existing task.
    ///
    /// Clients use this after reconnecting or opening the same daemon from a
    /// second app. It observes the session actor without starting, replacing,
    /// or otherwise mutating the provider process.
    AttachSession,
    Start {
        options: WireDriverStartOptions,
    },
    Prompt {
        prompt: String,
    },
    Steer {
        prompt: String,
    },
    Cancel,
    Compact {
        request: crate::compaction::CompactionRequest,
    },
    RefreshBackgroundWork,
    StopBackgroundWork {
        key: Value,
        control_id: String,
    },
    Respond {
        request_id: String,
        option_id: String,
    },
    RespondUserInput {
        request_id: String,
        answers: Vec<UserInputAnswer>,
    },
    /// Answer a `subagentRequested` event with the text the delegating model
    /// receives as its tool result.
    RespondSubagent {
        request_id: String,
        result: String,
    },
    /// Answer an owner-routed host tool call (`ServerMessage::OwnerRequest`).
    RespondHostTool {
        request_id: String,
        response: HostToolResponse,
    },
    /// Answer a plan the provider is blocked on (`planProposed` with a
    /// request id).
    RespondPlan {
        request_id: String,
        decision: PlanDecision,
    },
    /// Ask the live provider runtime to read or mutate its persisted thread
    /// goal. Fire-and-forget: the outcome arrives as a `goalUpdated` driver
    /// event, or an `error` event when the provider refuses.
    Goal {
        operation: GoalOperation,
    },
    /// Ask the live runtime what occupies its context window.
    /// Fire-and-forget: the answer arrives as a `contextBreakdownUpdated` or
    /// `contextBreakdownFailed` driver event.
    FetchContextBreakdown {
        detail: crate::context_inspection::ContextDetail,
    },
    /// Ask a demand-driven prediction provider (Codex) to sample the user's
    /// likely next prompt for the specified settled completion token.
    RequestPromptSuggestion {
        completion_token: u64,
    },
    /// Cancel any in-flight prompt suggestion sample for `completion_token`.
    CancelPromptSuggestion {
        completion_token: u64,
    },
    ApplyOptions {
        options: WireSessionOptions,
    },
    Rollback {
        turns: usize,
    },
    Fork {
        turns_to_remove: usize,
    },
    GetSettings,
    UpdateSettings {
        settings: DaemonSettings,
    },
    ReadBackup {
        directory: PathBuf,
    },
    CreateBackup {
        directory: PathBuf,
        desktop: DesktopBackup,
        max_age: u64,
    },
    /// Validates and copies a backup for application at the next desktop launch.
    StageRestore {
        directory: PathBuf,
    },
    ProbeProvider {
        provider: ProviderKind,
        binary_override: Option<String>,
        discover_models: bool,
        probe_version: bool,
    },
    /// Looks up the newest release of an installed provider CLI.
    FetchProviderLatestVersion {
        provider: ProviderKind,
        binary_override: Option<String>,
    },
    /// Runs an installed provider CLI's own updater.
    UpdateProvider {
        provider: ProviderKind,
        binary_override: Option<String>,
    },
    FetchPlanUsage {
        provider: ProviderKind,
        binary_override: Option<String>,
        cli_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_file: Option<PathBuf>,
    },
    LoadSkills {
        projects: Vec<(String, PathBuf)>,
    },
    SetSkillsEnabled {
        dirs: Vec<PathBuf>,
        enabled: bool,
    },
    TrashSkills {
        dirs: Vec<PathBuf>,
    },
    LoadTaskState,
    SaveTaskState {
        projects: Vec<Project>,
        live_session_ids: Vec<Uuid>,
        sessions: Vec<AgentSession>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        session_deltas: Vec<SessionSaveDelta>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        full_session_revisions: HashMap<Uuid, Uuid>,
    },
    /// Explicitly remove one daemon-owned task. Ordinary state saves are
    /// merge-only so a stale client snapshot cannot delete tasks another
    /// client just created.
    RemoveSession,
    HydrateSession {
        session_id: Uuid,
    },
    PreviewSessionMessages {
        session_id: Uuid,
        message_id: Option<Uuid>,
        query: String,
    },
    SearchSessionMessages {
        filters: crate::persistence::MessageSearchFilters,
        query: String,
        limit: usize,
    },
    /// Count the prompts sent in every session, by time.
    LoadPromptActivity,
    /// List one provider's resumable CLI conversations on the daemon host.
    ListProviderSessions {
        provider: ProviderKind,
        limit: usize,
    },
    /// Load the user-visible transcript for one provider-native conversation.
    LoadProviderSession {
        cursor: ProviderResumeCursor,
        cwd: PathBuf,
    },
    LoadComposerDrafts,
    SaveComposerDrafts {
        drafts: ComposerDrafts,
        generation: u64,
    },
    ApplyComposerDraftChanges {
        changes: Vec<ComposerDraftChange>,
    },
    StoreBlob {
        mime_type: String,
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
    ImportAttachment {
        name: String,
        upload: AttachmentUpload,
    },
    ImportPathAttachment {
        path: PathBuf,
    },
    ReadBlob {
        reference: String,
    },
    ReadAttachment {
        reference: String,
        path: PathBuf,
    },
    SweepBlobs,
    /// Fork a persisted task through one completed provider turn.
    ///
    /// This is intentionally a daemon-owned operation: provider-native
    /// conversation state, Git checkpoint refs, and SQLite all live on the
    /// daemon host and must move together for remote clients.
    ForkSessionFromResponse {
        turn_count: usize,
    },
    /// Restore a task and its provider conversation to immediately before a
    /// prior user message. The client can then submit the edited replacement
    /// as an ordinary new turn.
    RewindSessionToMessage {
        turn_count: usize,
    },
    ForkProviderSession {
        request: ProviderSessionForkRequest,
    },
    Workspace {
        operation: WorkspaceOperation,
    },
    CloseSession,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireDriverStartOptions {
    pub provider: String,
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub mode: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
    pub agent_preset: Option<String>,
    pub provider_cursor: Option<Value>,
    #[serde(default)]
    pub plan_mode: bool,
    /// Restrict the agent to reading the project (side chats). Overrides the
    /// interactive access mode with a read-only tool allowlist.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Delegation role: the agents this runtime may delegate to, and whether
    /// it is itself a subagent. Protocol 19.
    #[serde(
        default,
        skip_serializing_if = "crate::model::SubagentLaunch::is_default"
    )]
    pub subagent: crate::model::SubagentLaunch,
    /// Host tools exposed to this runtime when owned by Desktop. Protocol 28.
    #[serde(default, skip_serializing_if = "HostToolLaunch::is_default")]
    pub host_tools: HostToolLaunch,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireSessionOptions {
    pub mode: String,
    #[serde(default)]
    pub plan_mode: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub service_tier: Option<String>,
    pub context_window: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireDriverEvent {
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
}

impl WireDriverEvent {
    pub fn new(kind: impl Into<String>, payload: Value) -> Self {
        Self {
            kind: kind.into(),
            payload,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SequencedEvent {
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    /// Changes whenever the daemon restarts, so a reused runtime id can begin
    /// again at sequence one without being mistaken for an old event.
    pub epoch: Uuid,
    pub sequence: u64,
    pub event: WireDriverEvent,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerMessage {
    Hello {
        protocol_version: u32,
        daemon_version: String,
    },
    Rejected {
        message: String,
    },
    Response {
        request_id: Uuid,
        outcome: ResponseOutcome,
    },
    Event(SequencedEvent),
    /// Unicast request to the single registered Surface Owner (never journaled
    /// or broadcast).
    OwnerRequest {
        session_id: Uuid,
        runtime_id: Uuid,
        request: OwnerRequest,
        #[serde(default)]
        cancel_generation: u64,
    },
    /// The daemon-owned project/task catalog changed through another client.
    /// Clients should invalidate their lightweight task-state snapshot; live
    /// runtime events continue through [`Self::Event`].
    TaskStateChanged {
        revision: u64,
    },
    ShuttingDown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ResponseOutcome {
    Ok { payload: ResponsePayload },
    Error { error: RpcError },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ResponsePayload {
    Ack,
    SessionRuntime {
        runtime_id: Option<Uuid>,
        capabilities: RuntimeCapabilities,
    },
    Started {
        capabilities: RuntimeCapabilities,
    },
    OptionsApplied {
        applied: bool,
    },
    Cursor {
        cursor: Option<Value>,
    },
    Settings {
        settings: DaemonSettings,
    },
    Backup {
        backup: Option<BackupInfo>,
    },
    BackupCreated {
        backup: BackupInfo,
        created: bool,
    },
    RestoreStaged {
        backup: BackupInfo,
    },
    ProviderProbe {
        probe: ProviderProbe,
        version: Option<String>,
    },
    /// The latest published version, or the installed one after an update.
    ProviderVersion {
        version: String,
    },
    PlanUsage {
        usage: Option<PlanUsage>,
    },
    SkillsCatalog {
        catalog: SkillsCatalog,
    },
    TaskState {
        projects: Vec<Project>,
        sessions: Vec<AgentSession>,
        default_cwd: PathBuf,
        projectless_root: Option<PathBuf>,
    },
    TaskStateSaved {
        sessions: Vec<AgentSession>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rejected_session_ids: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stale_session_ids: Vec<Uuid>,
    },
    TaskStateDeltaRejected {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        session_ids: Vec<Uuid>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        stale_session_ids: Vec<Uuid>,
    },
    Session {
        session: Option<AgentSession>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sync_revision: Option<Uuid>,
    },
    SessionPreview {
        messages: Vec<crate::persistence::SessionPreviewMessage>,
    },
    SessionMessageMatches {
        matches: Vec<SessionMessageMatch>,
    },
    PromptActivity {
        activity: Vec<PromptActivity>,
    },
    ProviderSessions {
        sessions: Vec<ProviderSessionSummary>,
    },
    ProviderSessionHistory {
        history: ProviderSessionHistory,
    },
    ComposerDrafts {
        drafts: ComposerDrafts,
    },
    BlobStored {
        reference: String,
        path: PathBuf,
    },
    AttachmentStored {
        attachment: StoredAttachment,
    },
    BlobData {
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
    ProviderSessionForked {
        result: ProviderSessionFork,
    },
    SessionForked {
        session: AgentSession,
        checkpoint_warning: Option<String>,
    },
    SessionRewound {
        session: AgentSession,
        cleanup_warning: Option<String>,
    },
    Workspace {
        result: WorkspaceResult,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcError {
    pub message: String,
}

impl From<anyhow::Error> for RpcError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            message: error.to_string(),
        }
    }
}

pub(crate) mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_payloads_use_base64_json_strings() {
        let payload = ResponsePayload::BlobData {
            bytes: vec![0, 1, 2, 255],
        };
        let json = serde_json::to_value(&payload).unwrap();

        assert_eq!(json["bytes"], "AAEC/w==");
        let ResponsePayload::BlobData { bytes } = serde_json::from_value(json).unwrap() else {
            panic!("unexpected payload variant");
        };
        assert_eq!(bytes, vec![0, 1, 2, 255]);
    }

    #[test]
    fn workspace_image_bytes_round_trip_as_base64() {
        let payload = ResponsePayload::Workspace {
            result: WorkspaceResult::FileBytes {
                bytes: vec![0, 1, 2, 255],
            },
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["result"]["type"], "fileBytes");
        assert_eq!(json["result"]["bytes"], "AAEC/w==");
        let ResponsePayload::Workspace {
            result: WorkspaceResult::FileBytes { bytes },
        } = serde_json::from_value(json).unwrap()
        else {
            panic!("unexpected payload variant");
        };
        assert_eq!(bytes, vec![0, 1, 2, 255]);
    }

    #[test]
    fn response_fork_command_uses_stable_camel_case_fields() {
        let json =
            serde_json::to_value(Command::ForkSessionFromResponse { turn_count: 7 }).unwrap();

        assert_eq!(json["type"], "forkSessionFromResponse");
        assert_eq!(json["turnCount"], 7);
    }

    #[test]
    fn message_rewind_command_uses_stable_camel_case_fields() {
        let json = serde_json::to_value(Command::RewindSessionToMessage { turn_count: 4 }).unwrap();

        assert_eq!(json["type"], "rewindSessionToMessage");
        assert_eq!(json["turnCount"], 4);
    }

    #[test]
    fn provider_session_commands_use_stable_wire_fields() {
        let list = serde_json::to_value(Command::ListProviderSessions {
            provider: ProviderKind::Codex,
            limit: 250,
        })
        .unwrap();
        assert_eq!(list["type"], "listProviderSessions");
        assert_eq!(list["provider"], "codex");
        assert_eq!(list["limit"], 250);

        let load = serde_json::to_value(Command::LoadProviderSession {
            cursor: ProviderResumeCursor::Codex {
                thread_id: "01900000-0000-7000-8000-000000000001".into(),
            },
            cwd: PathBuf::from("/tmp/project"),
        })
        .unwrap();
        assert_eq!(load["type"], "loadProviderSession");
        assert_eq!(load["cursor"]["provider"], "codex");
        assert_eq!(
            load["cursor"]["threadId"],
            "01900000-0000-7000-8000-000000000001"
        );
        assert_eq!(load["cwd"], "/tmp/project");
    }

    #[test]
    fn handshake_and_replay_field_names_are_stable() {
        let session_id = Uuid::nil();
        let runtime_id = Uuid::from_u128(1);
        let message = ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: "secret".into(),
            resume_from: vec![ReplayCursor {
                session_id,
                runtime_id,
                epoch: Uuid::from_u128(3),
                sequence: 9,
            }],
            owner: OwnerCapabilities::default(),
        };
        let json = serde_json::to_value(message).unwrap();

        assert_eq!(json["type"], "hello");
        assert_eq!(json["resumeFrom"][0]["sessionId"], session_id.to_string());
        assert_eq!(json["resumeFrom"][0]["runtimeId"], runtime_id.to_string());
        assert_eq!(
            json["resumeFrom"][0]["epoch"],
            Uuid::from_u128(3).to_string()
        );
        assert!(json.get("protocol_version").is_none());
    }

    #[test]
    fn a_legacy_prompt_with_delegation_context_still_decodes() {
        // Older clients may still send the retired field; it is ignored.
        let json = serde_json::json!({
            "type": "prompt",
            "prompt": "hi",
            "delegationContext": {"modelReferences": []}
        });
        let decoded: Command = serde_json::from_value(json).unwrap();
        assert!(matches!(decoded, Command::Prompt { prompt } if prompt == "hi"));
    }

    #[test]
    fn composer_draft_changes_have_stable_wire_keys() {
        let project_id = Uuid::from_u128(7);
        let command = Command::ApplyComposerDraftChanges {
            changes: vec![ComposerDraftChange {
                target: crate::persistence::ComposerDraftTarget::NewSession { project_id },
                draft: Some(crate::persistence::ComposerDraft {
                    text: "unfinished".into(),
                    attachments: Vec::new(),
                    ..Default::default()
                }),
            }],
        };
        let json = serde_json::to_value(command).unwrap();

        assert_eq!(json["type"], "applyComposerDraftChanges");
        assert_eq!(json["changes"][0]["target"]["type"], "newSession");
        assert_eq!(
            json["changes"][0]["target"]["projectId"],
            project_id.to_string()
        );
        assert_eq!(json["changes"][0]["draft"]["text"], "unfinished");
    }

    #[test]
    fn incremental_save_delta_and_rejection_payloads_round_trip() {
        let base_revision = Uuid::from_u128(11);
        let next_revision = Uuid::from_u128(12);
        let session = AgentSession::new(Uuid::from_u128(1), ProviderKind::Codex);
        let session_id = session.id;
        let command = Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![session_id],
            sessions: Vec::new(),
            session_deltas: vec![SessionSaveDelta {
                base_revision,
                next_revision,
                metadata: session.metadata_snapshot(),
                message_count: 1,
                message_upserts: vec![IndexedMessage {
                    position: 0,
                    message: Message::new(crate::model::MessageRole::User, "hello"),
                }],
                block_count: 0,
                block_upserts: Vec::new(),
            }],
            full_session_revisions: HashMap::from([(session_id, next_revision)]),
        };
        let encoded = serde_json::to_value(&command).unwrap();
        assert_eq!(encoded["type"], "saveTaskState");
        assert_eq!(
            encoded["sessionDeltas"][0]["baseRevision"],
            base_revision.to_string()
        );
        assert_eq!(
            encoded["sessionDeltas"][0]["messageUpserts"][0]["position"],
            0
        );
        assert!(encoded["sessionDeltas"][0].get("blockUpserts").is_none());
        let Command::SaveTaskState {
            session_deltas,
            full_session_revisions,
            ..
        } = serde_json::from_value(encoded).unwrap()
        else {
            panic!("expected SaveTaskState");
        };
        assert_eq!(session_deltas.len(), 1);
        assert_eq!(
            full_session_revisions.get(&session_id),
            Some(&next_revision)
        );

        let rejected = serde_json::to_value(ResponsePayload::TaskStateDeltaRejected {
            session_ids: vec![session_id],
            stale_session_ids: Vec::new(),
        })
        .unwrap();
        assert!(rejected.get("staleSessionIds").is_none());
        assert!(matches!(
            serde_json::from_value(rejected).unwrap(),
            ResponsePayload::TaskStateDeltaRejected {
                session_ids,
                stale_session_ids,
            } if session_ids == vec![session_id] && stale_session_ids.is_empty()
        ));

        let stale = serde_json::to_value(ResponsePayload::TaskStateDeltaRejected {
            session_ids: Vec::new(),
            stale_session_ids: vec![session_id],
        })
        .unwrap();
        assert!(stale.get("sessionIds").is_none());
        assert!(matches!(
            serde_json::from_value(stale).unwrap(),
            ResponsePayload::TaskStateDeltaRejected {
                session_ids,
                stale_session_ids,
            } if session_ids.is_empty() && stale_session_ids == vec![session_id]
        ));

        let saved_stale = serde_json::to_value(ResponsePayload::TaskStateSaved {
            sessions: Vec::new(),
            rejected_session_ids: Vec::new(),
            stale_session_ids: vec![session_id],
        })
        .unwrap();
        assert!(saved_stale.get("rejectedSessionIds").is_none());
        assert!(matches!(
            serde_json::from_value(saved_stale).unwrap(),
            ResponsePayload::TaskStateSaved {
                rejected_session_ids,
                stale_session_ids,
                ..
            } if rejected_session_ids.is_empty() && stale_session_ids == vec![session_id]
        ));

        let hydrated = serde_json::to_value(ResponsePayload::Session {
            session: Some(session),
            sync_revision: Some(next_revision),
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_value(hydrated).unwrap(),
            ResponsePayload::Session {
                session: Some(_),
                sync_revision: Some(rev),
            } if rev == next_revision
        ));
    }
}
