use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::composer::{FileEntry, SlashCommand};
use crate::git::{AgentInvocation, BranchSnapshot, CommitSnapshot, CreatedWorktree, WorktreeEntry};
use crate::model::{Checkpoint, ProviderKind, ProviderModel, SubagentToolAgent};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ReviewDiffSource {
    LastTurn {
        session_id: Uuid,
        turn_id: Uuid,
        turn_count: usize,
    },
    Uncommitted,
    Unstaged,
    Staged,
    Committed,
    Branch,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewDiffData {
    pub source: ReviewDiffSource,
    pub numstat: String,
    pub patch: String,
    pub complete_context: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkingTreeEntry {
    pub relative_path: String,
    pub absolute_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub expanded: bool,
    pub depth: usize,
}

/// Everything known about a subagent that can say what it is for.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentDescriptionRequest {
    pub name: String,
    /// What the description says so far: a few rough words, a full
    /// description to improve, or nothing.
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub read_only: bool,
    /// The model it runs on. `None` when it takes its task's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ProviderModel>,
    /// Short labels of work it was given before, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub past_tasks: Vec<String>,
    /// The other agents a delegating model chooses between.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<SubagentToolAgent>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkspaceOperation {
    ListTree {
        root: PathBuf,
        expanded_paths: Vec<PathBuf>,
    },
    BrowseDirectory {
        path: Option<PathBuf>,
    },
    ReadTextFile {
        root: PathBuf,
        relative_path: PathBuf,
    },
    ReadFileBytes {
        root: PathBuf,
        relative_path: PathBuf,
    },
    WriteTextFile {
        root: PathBuf,
        relative_path: PathBuf,
        content: String,
    },
    /// Keep a report too long to hand back whole in the task's workspace,
    /// where its agent can read it. Removing the subagent deletes it.
    StoreSubagentReport {
        root: PathBuf,
        child: Uuid,
        /// The subagent's turn that wrote it.
        turn: usize,
        report: String,
    },
    ListProjectFiles {
        root: PathBuf,
        cap: usize,
    },
    DiscoverSlashCommands {
        provider: ProviderKind,
        project_root: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        binary_override: Option<String>,
    },
    CreateProjectlessWorkspace {
        prompt: Option<String>,
    },
    MigrateProjectlessWorkspace {
        path: PathBuf,
    },
    InspectBranches {
        cwd: PathBuf,
    },
    CheckoutBranch {
        cwd: PathBuf,
        branch: String,
        create: bool,
    },
    /// The other checkouts of the project's repository.
    ListWorktrees {
        project_path: PathBuf,
    },
    CreateWorktree {
        project_path: PathBuf,
        project_id: Uuid,
        session_id: Uuid,
        prompt: String,
        base_branch: Option<String>,
    },
    InspectCommit {
        cwd: PathBuf,
    },
    GenerateCommitMessage {
        cwd: PathBuf,
        include_unstaged: bool,
        invocation: AgentInvocation,
    },
    /// A short headline for a finished block of model reasoning, written by
    /// the text-generation model in `invocation`.
    GenerateReasoningHeadline {
        reasoning: String,
        invocation: AgentInvocation,
    },
    GenerateSessionTitle {
        conversation: String,
        invocation: AgentInvocation,
    },
    /// A draft of what a subagent is for. Looks its model up in a public
    /// model list, then asks the text-generation model in `invocation`.
    GenerateAgentDescription {
        request: AgentDescriptionRequest,
        invocation: AgentInvocation,
    },
    Commit {
        cwd: PathBuf,
        message: String,
        include_unstaged: bool,
        push: bool,
    },
    Push {
        cwd: PathBuf,
    },
    CaptureTurnStart {
        cwd: PathBuf,
        session_id: Uuid,
        turn_count: usize,
    },
    CaptureTurn {
        cwd: PathBuf,
        session_id: Uuid,
        turn_count: usize,
    },
    CaptureRef {
        cwd: PathBuf,
        git_ref: String,
    },
    RestoreRef {
        cwd: PathBuf,
        git_ref: String,
    },
    HasRef {
        cwd: PathBuf,
        git_ref: String,
    },
    SessionTurnRefs {
        cwd: PathBuf,
        session_id: Uuid,
    },
    DeleteRef {
        cwd: PathBuf,
        git_ref: String,
    },
    DeleteTurnRefsAfter {
        cwd: PathBuf,
        session_id: Uuid,
        retained_turn_count: usize,
        previous_turn_count: usize,
    },
    DeleteSessionRefs {
        cwd: PathBuf,
        session_id: Uuid,
    },
    CopySessionRefs {
        cwd: PathBuf,
        source_session_id: Uuid,
        target_session_id: Uuid,
        through_turn_count: usize,
    },
    CollectReviewDiff {
        cwd: PathBuf,
        source: ReviewDiffSource,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkspaceResult {
    Ack,
    WorkingTree {
        entries: Vec<WorkingTreeEntry>,
    },
    Directory {
        path: PathBuf,
        parent: Option<PathBuf>,
        home: PathBuf,
        filesystem_root: PathBuf,
        entries: Vec<WorkingTreeEntry>,
    },
    TextFile {
        content: String,
    },
    FileBytes {
        #[serde(with = "crate::protocol::base64_bytes")]
        bytes: Vec<u8>,
    },
    ProjectFiles {
        entries: Vec<FileEntry>,
    },
    SlashCommands {
        commands: Vec<SlashCommand>,
    },
    ProjectlessWorkspace {
        cwd: PathBuf,
    },
    Branches {
        snapshot: Option<BranchSnapshot>,
    },
    BranchChanged {
        snapshot: BranchSnapshot,
    },
    /// `None` means the project is not in a Git repository.
    Worktrees {
        worktrees: Option<Vec<WorktreeEntry>>,
    },
    WorktreeCreated {
        worktree: CreatedWorktree,
    },
    CommitSnapshot {
        snapshot: CommitSnapshot,
    },
    CommitMessage {
        message: String,
    },
    ReasoningHeadline {
        headline: String,
    },
    SessionTitle {
        title: String,
    },
    SubagentReportStored {
        path: PathBuf,
    },
    AgentDescription {
        description: String,
        /// Public name of the model whose listing the draft drew on. `None`
        /// when no public entry matched or the list could not be read.
        model: Option<String>,
    },
    Checkpoint {
        checkpoint: Checkpoint,
    },
    Bool {
        value: bool,
    },
    TurnRefs {
        turn_counts: Vec<usize>,
    },
    ReviewDiff {
        data: ReviewDiffData,
    },
}
