//! Rust transport and lifecycle support for clients of `raku-daemon`.
//!
//! This crate intentionally depends only on [`raku_protocol`], so GUI and CLI
//! clients cannot accidentally reach daemon-owned filesystem, Git, database,
//! or provider implementations.

mod client;
pub mod command_env;
pub mod composer_complete;
mod diagnostics;
pub mod driver;
pub mod legacy_data;
pub mod persistence;
mod process;
pub mod query;
pub mod restore;
pub mod session_export;
pub mod session_link;
mod workspace_client;

pub use client::{DaemonClient, OwnerRequestEnvelope, PendingResponse};
pub use diagnostics::install_panic_log;
pub use process::{DaemonProcess, DaemonSupervisor};
pub use raku_protocol::*;
pub use workspace_client::WorkspaceClient;

pub mod git_branch {
    pub use raku_protocol::git::{BranchEntry, BranchSnapshot};
}

pub mod git_commit {
    pub use raku_protocol::git::AgentInvocation;
    pub use raku_protocol::git::CommitSnapshot as Snapshot;
}

pub mod worktree {
    pub use raku_protocol::git::{CreatedWorktree, WorktreeEntry};
}
