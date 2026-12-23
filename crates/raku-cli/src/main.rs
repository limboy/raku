//! The `raku` command: opens projects and starts tasks in Raku Desktop.
//!
//! Raku Desktop does the work. This only turns arguments into one request for
//! its socket, starting the app first when it is not running.

mod args;
mod desktop;
mod prompt;

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory as _, FromArgMatches as _};
use raku_protocol::cli::{
    CliCommand, CliErrorCode, CliRequest, CliResponse, ProjectSelector, VERSION,
};
use uuid::Uuid;

use crate::args::{Arguments, Subcommand};

/// Raku refused the request, or the connection to it failed.
const REFUSED: u8 = 1;
/// Bad arguments, or no single project they could mean.
const USAGE: u8 = 2;
/// Raku could not be started or reached, or is a different version.
const UNAVAILABLE: u8 = 3;

#[derive(Debug)]
struct Failure {
    code: CliErrorCode,
    message: String,
    candidates: Vec<PathBuf>,
}

impl Failure {
    fn new(code: CliErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            candidates: Vec::new(),
        }
    }

    fn text(&self) -> String {
        let mut text = self.message.clone();
        for candidate in &self.candidates {
            text.push_str(&format!("\n  {}", candidate.display()));
        }
        text
    }

    /// The same shape whether Raku refused or the request never reached it.
    fn into_response(self) -> CliResponse {
        CliResponse::Error {
            code: self.code,
            message: self.message,
            candidates: self.candidates,
        }
    }
}

fn main() -> ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().collect();
    let name = invoked_name(arguments.first());
    // Arguments that do not parse cannot say whether `--json` was among them.
    let wants_json = arguments.iter().any(|argument| argument == "--json");
    let arguments = Arguments::command()
        .bin_name(name.clone())
        .try_get_matches_from(args::expand_bare_path(arguments))
        .and_then(|matches| Arguments::from_arg_matches(&matches))
        .unwrap_or_else(|error| {
            // `--help` arrives here too, and is not a failure.
            if wants_json && error.use_stderr() {
                let message = error.to_string();
                print_json(&CliResponse::error(
                    CliErrorCode::InvalidArguments,
                    message.trim_end(),
                ));
            }
            error.exit()
        });
    let json = matches!(&arguments.command, Subcommand::Send(send) if send.json);
    match run(arguments, &name) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("{name}: {}", failure.text());
            let exit = exit_code(failure.code);
            if json {
                print_json(&failure.into_response());
            }
            ExitCode::from(exit)
        }
    }
}

/// The installed link may be `raku` or, beside the Raku language, `raku-app`.
fn invoked_name(argument: Option<&OsString>) -> String {
    argument
        .and_then(|path| Path::new(path).file_name())
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("raku")
        .to_owned()
}

fn run(arguments: Arguments, name: &str) -> Result<(), Failure> {
    match arguments.command {
        Subcommand::Open { path } => {
            let path = directory(&expand_home(&path))?;
            let response = desktop::request(&request(CliCommand::Open { path }), true)?;
            finish(response, false)
        }
        Subcommand::Send(send) => {
            let project = match send.project.as_deref() {
                None => ProjectSelector::Path {
                    path: directory(Path::new("."))?,
                },
                Some(project) if args::is_path(project) => ProjectSelector::Path {
                    path: directory(&expand_home(Path::new(project)))?,
                },
                Some(name) => ProjectSelector::Name { name: name.into() },
            };
            let stdin = std::io::stdin();
            let prompt = prompt::assemble(
                send.prompt.as_deref(),
                (!stdin.is_terminal()).then_some(stdin),
            )
            .map_err(|message| Failure::new(CliErrorCode::InvalidArguments, message))?;
            let response = desktop::request(
                &request(CliCommand::Send {
                    project,
                    prompt,
                    provider: send.provider.map(Into::into),
                    model: send.model,
                    mode: send.mode.into(),
                    open: send.open,
                }),
                send.open,
            )?;
            finish(response, send.json)
        }
        Subcommand::Completions { shell } => {
            let mut script = Vec::new();
            clap_complete::generate(shell, &mut Arguments::command(), name, &mut script);
            print(&String::from_utf8_lossy(&script));
            Ok(())
        }
    }
}

fn request(command: CliCommand) -> CliRequest {
    CliRequest {
        version: VERSION,
        request_id: Uuid::new_v4(),
        command,
    }
}

fn directory(path: &Path) -> Result<PathBuf, Failure> {
    let resolved = path.canonicalize().map_err(|error| {
        Failure::new(
            CliErrorCode::InvalidArguments,
            format!("{}: {error}", path.display()),
        )
    })?;
    if !resolved.is_dir() {
        return Err(Failure::new(
            CliErrorCode::InvalidArguments,
            format!("{} is not a directory", path.display()),
        ));
    }
    Ok(resolved)
}

/// The shell expands an unquoted `~`; this covers a quoted one.
fn expand_home(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), dirs::home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.into(),
    }
}

fn finish(response: CliResponse, json: bool) -> Result<(), Failure> {
    if json && !matches!(response, CliResponse::Error { .. }) {
        print_json(&response);
    }
    match response {
        CliResponse::Opened { project } => print(&format!("Opened {project}\n")),
        CliResponse::Accepted {
            url,
            project,
            provider,
            mode,
            ..
        } => {
            if !json {
                print(&format!(
                    "Started in {project} · {} · {}\n{url}\n",
                    provider.display_name(),
                    mode.label()
                ));
            }
        }
        CliResponse::Error {
            code,
            message,
            candidates,
        } => {
            return Err(Failure {
                code,
                message,
                candidates,
            });
        }
    }
    Ok(())
}

fn exit_code(code: CliErrorCode) -> u8 {
    match code {
        CliErrorCode::InvalidArguments
        | CliErrorCode::ProjectNotFound
        | CliErrorCode::ProjectAmbiguous => USAGE,
        CliErrorCode::Unavailable | CliErrorCode::UnsupportedVersion | CliErrorCode::NotReady => {
            UNAVAILABLE
        }
        CliErrorCode::ConnectionLost
        | CliErrorCode::InvalidRequest
        | CliErrorCode::ProviderUnavailable
        | CliErrorCode::ModeUnsupported
        | CliErrorCode::Unknown => REFUSED,
    }
}

fn print_json(response: &CliResponse) {
    if let Ok(response) = serde_json::to_string(response) {
        print(&format!("{response}\n"));
    }
}

/// `println!` panics when the reader, such as `head`, has already gone.
fn print(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_map_to_their_documented_exit_codes() {
        for (code, expected) in [
            (CliErrorCode::ProjectNotFound, 2),
            (CliErrorCode::ProjectAmbiguous, 2),
            (CliErrorCode::UnsupportedVersion, 3),
            (CliErrorCode::NotReady, 3),
            (CliErrorCode::ModeUnsupported, 1),
            (CliErrorCode::ProviderUnavailable, 1),
            (CliErrorCode::InvalidRequest, 1),
            (CliErrorCode::Unknown, 1),
            (CliErrorCode::InvalidArguments, 2),
            (CliErrorCode::Unavailable, 3),
            (CliErrorCode::ConnectionLost, 1),
        ] {
            let failure = finish(CliResponse::error(code, "no"), false).unwrap_err();
            assert_eq!(exit_code(failure.code), expected, "{code:?}");
        }
    }

    #[test]
    fn ambiguous_projects_list_every_candidate() {
        let response = CliResponse::Error {
            code: CliErrorCode::ProjectAmbiguous,
            message: "2 projects are named app:".into(),
            candidates: vec!["/a/app".into(), "/b/app".into()],
        };
        let failure = finish(response.clone(), false).unwrap_err();
        assert_eq!(
            failure.text(),
            "2 projects are named app:\n  /a/app\n  /b/app"
        );
        // `--json` reports what Raku answered, unchanged.
        assert_eq!(failure.into_response(), response);
    }

    #[test]
    fn a_missing_or_plain_file_path_is_a_usage_error() {
        for path in ["/no/such/dir", "/etc/hosts"] {
            assert_eq!(
                directory(Path::new(path)).unwrap_err().code,
                CliErrorCode::InvalidArguments
            );
        }
    }

    #[test]
    fn a_quoted_tilde_is_the_home_directory() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(expand_home(Path::new("~")), home);
        assert_eq!(expand_home(Path::new("~/app")), home.join("app"));
        for path in ["~someone/app", "./~", "app"] {
            assert_eq!(expand_home(Path::new(path)), Path::new(path));
        }
    }

    #[test]
    fn the_command_answers_to_the_name_it_was_installed_under() {
        assert_eq!(
            invoked_name(Some(&"/usr/local/bin/raku-app".into())),
            "raku-app"
        );
        assert_eq!(invoked_name(None), "raku");
    }
}
