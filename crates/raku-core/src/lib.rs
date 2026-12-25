#![recursion_limit = "256"]

//! Raku's daemon-side core.
//!
//! Provider, database, filesystem, and Git implementations live here, behind
//! the transport-neutral contract in `raku-protocol`. Client applications
//! intentionally depend on `raku-client` instead of this crate.

#[macro_use]
extern crate raku_protocol;

pub mod agent_description;
pub mod attachments;
pub mod backup;
pub mod blob_store;
pub mod checkpoint;
mod claude_cli;
mod claude_metadata;
pub mod claude_session;
mod codex_cli;
pub mod codex_session;
pub mod command_env;
pub mod composer_complete;
pub mod composer_prediction;
pub mod daemon;
pub mod driver;
mod frontmatter;
pub mod git_branch;
pub mod git_commit;
pub mod history;
pub mod i18n;
pub mod identity;
mod image_generation;
pub mod model;
pub mod model_catalog;
pub mod persistence;
pub mod pi_session;
pub mod projectless;
mod provider_update;
mod resources;
pub mod session_catalog;
pub mod settings;
pub mod skills;
mod slash_command_catalog;
mod subagent_report;
pub mod text_generation;
pub mod theme;
pub mod usage;
pub mod workspace;
pub mod worktree;

mod protocol;
mod server;

pub use protocol::{
    APP_EXECUTABLE_ENV, ClientMessage, Command, DAEMON_ADDRESS_ENV, DAEMON_TOKEN_ENV, DaemonReady,
    HostToolContent, HostToolDefinition, HostToolKind, HostToolLaunch, HostToolRequest,
    HostToolResponse, IndexedMessage, IndexedTranscriptBlock, OwnerCapabilities, OwnerRequest,
    PROTOCOL_VERSION, RAKU_MCP_SERVER, ReplayCursor, Request, ResponseOutcome, ResponsePayload,
    RpcError, SequencedEvent, ServerMessage, SessionSaveDelta, WireDriverEvent,
    WireDriverStartOptions, WireSessionOptions,
};
pub use server::{Backend, EventSink, ServerOptions, serve};
pub use settings::{DaemonSettings, DaemonSettingsStore};
pub use workspace::{WorkspaceOperation, WorkspaceResult};
