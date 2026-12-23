//! What the `raku` command line tool and Raku Desktop say to each other.
//!
//! Each connection to [`socket_path`] carries one JSON request line and one
//! JSON response line. This is separate from the daemon's WebSocket protocol:
//! the CLI never talks to the daemon.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{ProviderKind, RuntimeMode};

/// Raise this when an existing field changes meaning. The CLI ships inside the
/// app bundle, so the two sides differ only while an updated app has not been
/// restarted yet.
pub const VERSION: u32 = 1;

/// Tells the app to launch without coming to the front.
pub const BACKGROUND_ARGUMENT: &str = "--background";

pub const MAX_PROMPT_BYTES: usize = 1024 * 1024;

/// JSON can spend six bytes on one control character of the prompt.
pub const MAX_REQUEST_BYTES: usize = MAX_PROMPT_BYTES * 6 + 64 * 1024;

/// Beside the task database, so Debug and Release never reach each other.
pub fn socket_path() -> PathBuf {
    crate::identity::data_directory().join("cli.sock")
}

/// The part of a request every version can read, so a mismatch is reported as
/// one rather than as malformed JSON.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct CliRequestHeader {
    pub version: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliRequest {
    pub version: u32,
    /// Becomes the ID of the task a [`CliCommand::Send`] starts, so repeating a
    /// request cannot start a second one.
    pub request_id: Uuid,
    pub command: CliCommand,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CliCommand {
    /// Show a directory as a project, adding it when it is not one yet.
    Open { path: PathBuf },
    /// Start a new task.
    Send {
        project: ProjectSelector,
        prompt: String,
        /// `None` keeps the project's remembered provider.
        provider: Option<ProviderKind>,
        /// `None` keeps the project's remembered model for that provider.
        model: Option<String>,
        mode: RuntimeMode,
        /// Bring Raku forward on the new task.
        open: bool,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ProjectSelector {
    /// The deepest project containing this directory.
    Path { path: PathBuf },
    /// A project's name, ignoring case.
    Name { name: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CliResponse {
    Opened {
        project: String,
    },
    /// The task exists and its turn has begun. Its provider may still fail to
    /// start, which the task itself reports.
    Accepted {
        session_id: Uuid,
        url: String,
        project: String,
        provider: ProviderKind,
        model: Option<String>,
        mode: RuntimeMode,
    },
    Error {
        code: CliErrorCode,
        message: String,
        /// Paths of the projects an ambiguous name could mean.
        #[serde(default)]
        candidates: Vec<PathBuf>,
    },
}

impl CliResponse {
    pub fn error(code: CliErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
            candidates: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CliErrorCode {
    InvalidRequest,
    UnsupportedVersion,
    ProjectNotFound,
    ProjectAmbiguous,
    ProviderUnavailable,
    ModeUnsupported,
    /// Raku is running but could not take the request in time.
    NotReady,
    /// The command line itself is wrong. This and the two below come from the
    /// command, never from Raku, so `--json` can report every failure.
    InvalidArguments,
    /// Raku could not be opened or reached.
    Unavailable,
    /// The connection failed after the request was sent, so it may have been
    /// carried out.
    ConnectionLost,
    /// A code from a newer Raku.
    #[serde(other)]
    Unknown,
}

/// The `--mode` value that selects `mode`.
pub fn mode_argument(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::Ask => "ask",
        RuntimeMode::AutoAcceptEdits => "accept-edits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "full",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_keep_their_documented_shape() {
        let id = Uuid::nil();
        let request = CliRequest {
            version: VERSION,
            request_id: id,
            command: CliCommand::Send {
                project: ProjectSelector::Path {
                    path: "/work/app".into(),
                },
                prompt: "fix it".into(),
                provider: Some(ProviderKind::Pi),
                model: None,
                mode: RuntimeMode::FullAccess,
                open: false,
            },
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "version": 1,
                "requestId": id,
                "command": {
                    "type": "send",
                    "project": { "type": "path", "path": "/work/app" },
                    "prompt": "fix it",
                    "provider": "pi",
                    "model": null,
                    "mode": "fullAccess",
                    "open": false,
                },
            })
        );
        assert_eq!(serde_json::from_value::<CliRequest>(json).unwrap(), request);

        let accepted = CliResponse::Accepted {
            session_id: id,
            url: "raku://session/x".into(),
            project: "app".into(),
            provider: ProviderKind::Claude,
            model: Some("opus".into()),
            mode: RuntimeMode::Ask,
        };
        let json = serde_json::to_value(&accepted).unwrap();
        assert_eq!(json["type"], "accepted");
        assert_eq!(json["sessionId"], serde_json::json!(id));
        assert_eq!(json["mode"], "ask");
        assert_eq!(
            serde_json::from_value::<CliResponse>(json).unwrap(),
            accepted
        );
    }

    #[test]
    fn newer_peers_stay_readable() {
        let header: CliRequestHeader =
            serde_json::from_str(r#"{"version":9,"command":{"type":"future"}}"#).unwrap();
        assert_eq!(header.version, 9);
        let response: CliResponse =
            serde_json::from_str(r#"{"type":"error","code":"brandNew","message":"no"}"#).unwrap();
        assert_eq!(response, CliResponse::error(CliErrorCode::Unknown, "no"));
    }

    #[test]
    fn the_largest_prompt_fits_in_a_request_however_it_is_escaped() {
        let prompt = "\u{1}".repeat(MAX_PROMPT_BYTES);
        assert!(serde_json::to_string(&prompt).unwrap().len() < MAX_REQUEST_BYTES);
    }
}
