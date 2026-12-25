#![recursion_limit = "256"]

//! Raku's shared, versioned wire contract.
//!
//! This crate contains serializable data only. It performs no provider,
//! database, workspace, Git, attachment, or transport I/O, so native and web
//! clients can depend on it without pulling in the daemon implementation.

#[cfg(not(target_os = "macos"))]
compile_error!("Raku supports macOS only.");

rust_i18n::i18n!("../../locales", fallback = "en");

// `i18n!` reads these files in a proc macro. Explicit includes make them
// visible to Cargo's dependency tracker, so locale-only edits rebuild this
// shared translation registry under the development watcher.
const _LOCALE_SOURCES: [&str; 3] = [
    include_str!("../../../locales/app.yml"),
    include_str!("../../../locales/zh-CN.yml"),
    include_str!("../../../locales/ja.yml"),
];

#[macro_export]
macro_rules! tr {
    ($key:expr) => {
        $crate::i18n::translate($key)
    };
    ($key:expr, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::i18n::translate_with(
            $key,
            &[$(stringify!($name)),+],
            &[$($value.to_string()),+],
        )
    };
}

#[macro_export]
macro_rules! tr_cow {
    ($key:expr) => {
        $crate::i18n::translate_cow($key)
    };
}

pub mod attachments;
pub mod backup;
pub mod blob;
pub mod capabilities;
pub mod checkpoint;
pub mod cli;
pub mod compaction;
pub mod composer;
pub mod context_inspection;
mod driver_wire;
pub mod git;
pub mod group;
pub mod i18n;
pub mod identity;
pub mod model;
pub mod model_catalog;
pub mod persistence;
pub mod projectless;
pub mod provider_session;
pub mod settings;
pub mod skills;
pub mod theme;
pub mod title;
pub mod usage;
pub mod workspace;

mod protocol;

pub use driver_wire::{decode_enum, encode_enum, event_from_wire, event_to_wire};
pub use model::{
    DaemonToolKind, DaemonToolRequest, HostToolContent, HostToolDefinition, HostToolKind,
    HostToolLaunch, HostToolRequest, HostToolResponse, OwnerCapabilities, OwnerRequest,
    RAKU_MCP_SERVER, SURFACES_NOTE_END, SURFACES_NOTE_START, daemon_tool_definition,
    daemon_tool_request_from_arguments, host_tool_definition, host_tool_error_response,
    host_tool_request_from_arguments, parse_command_exit_status, strip_ansi,
    strip_surfaces_context,
};
pub use protocol::{
    APP_EXECUTABLE_ENV, ClientMessage, Command, DAEMON_ADDRESS_ENV, DAEMON_TOKEN_ENV, DaemonReady,
    IndexedMessage, IndexedTranscriptBlock, MAX_HANDSHAKE_MESSAGE_BYTES, MAX_WIRE_MESSAGE_BYTES,
    PROTOCOL_VERSION, ReplayCursor, Request, ResponseOutcome, ResponsePayload, RpcError,
    SequencedEvent, ServerMessage, SessionSaveDelta, WireDriverEvent, WireDriverStartOptions,
    WireSessionOptions,
};
pub use settings::{DaemonSettings, ProviderSystemPrompt};
pub use workspace::{WorkspaceOperation, WorkspaceResult};
