//! Command line grammar.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use raku_protocol::model::{ProviderKind, RuntimeMode};

/// Open projects and start tasks in Raku.
#[derive(Debug, Parser)]
#[command(
    arg_required_else_help = true,
    after_help = "`raku .` is short for `raku open .`"
)]
pub struct Arguments {
    #[command(subcommand)]
    pub command: Subcommand,
}

#[derive(Debug, clap::Subcommand)]
pub enum Subcommand {
    /// Show a directory as a project in Raku, adding it if it is new
    Open {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Start a new task in a project
    ///
    /// Piped text is appended to the prompt, or used as the prompt when none
    /// is given.
    Send(Send),
    /// Print a shell completion script
    Completions { shell: clap_complete::Shell },
}

#[derive(Debug, clap::Args)]
pub struct Send {
    /// What to ask for. Quote it as one argument
    pub prompt: Option<String>,
    /// Project name or path [default: the one containing the current directory]
    #[arg(short, long, value_name = "NAME|PATH")]
    pub project: Option<String>,
    /// Agent to use [default: the project's last choice]
    #[arg(long, value_enum)]
    pub provider: Option<Provider>,
    /// Model to use [default: the project's last choice]
    #[arg(long, value_name = "ID")]
    pub model: Option<String>,
    /// What the agent may do without asking
    #[arg(long, value_enum, default_value_t = Mode::Full)]
    pub mode: Mode,
    /// Bring Raku forward on the new task
    #[arg(long)]
    pub open: bool,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Provider {
    Claude,
    Codex,
    Pi,
    Agy,
}

impl From<Provider> for ProviderKind {
    fn from(provider: Provider) -> Self {
        match provider {
            Provider::Claude => Self::Claude,
            Provider::Codex => Self::Codex,
            Provider::Pi => Self::Pi,
            Provider::Agy => Self::Antigravity,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Mode {
    /// Ask before commands and edits
    Ask,
    /// Edit files freely, ask before other actions
    AcceptEdits,
    /// Let the agent decide when to ask
    Auto,
    /// Never ask
    Full,
}

impl From<Mode> for RuntimeMode {
    fn from(mode: Mode) -> Self {
        match mode {
            Mode::Ask => Self::Ask,
            Mode::AcceptEdits => Self::AutoAcceptEdits,
            Mode::Auto => Self::Auto,
            Mode::Full => Self::FullAccess,
        }
    }
}

/// Whether a word names a directory rather than a subcommand or a project.
pub fn is_path(word: &str) -> bool {
    matches!(word, "." | ".." | "~") || word.contains('/')
}

/// `raku .` means `raku open .`.
pub fn expand_bare_path(mut arguments: Vec<OsString>) -> Vec<OsString> {
    if arguments
        .get(1)
        .is_some_and(|word| is_path(&word.to_string_lossy()))
    {
        arguments.insert(1, "open".into());
    }
    arguments
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory as _;

    fn parse(words: &[&str]) -> Result<Subcommand, clap::Error> {
        let words = std::iter::once("raku")
            .chain(words.iter().copied())
            .map(OsString::from)
            .collect();
        Arguments::try_parse_from(expand_bare_path(words)).map(|arguments| arguments.command)
    }

    fn send(words: &[&str]) -> Send {
        match parse(words).unwrap() {
            Subcommand::Send(send) => send,
            other => panic!("expected send, got {other:?}"),
        }
    }

    #[test]
    fn the_grammar_is_consistent() {
        Arguments::command().debug_assert();
    }

    #[test]
    fn bare_paths_open_and_other_words_must_be_subcommands() {
        for path in [".", "..", "./send", "/work/app", "work/app"] {
            assert!(
                matches!(parse(&[path]).unwrap(), Subcommand::Open { path: parsed } if parsed == PathBuf::from(path)),
                "{path}"
            );
        }
        assert!(
            matches!(parse(&["open"]).unwrap(), Subcommand::Open { path } if path == PathBuf::from("."))
        );
        assert!(parse(&["app"]).is_err());
        // A path-like argument to a subcommand stays where it is.
        assert_eq!(
            send(&["send", "fix src/main.rs"]).prompt.as_deref(),
            Some("fix src/main.rs")
        );
    }

    #[test]
    fn send_defaults_to_full_access_and_the_projects_own_choices() {
        let send = send(&["send", "fix it"]);
        assert_eq!(RuntimeMode::from(send.mode), RuntimeMode::FullAccess);
        assert_eq!(send.provider, None);
        assert_eq!(send.model, None);
        assert_eq!(send.project, None);
        assert!(!send.open && !send.json);
    }

    #[test]
    fn mode_arguments_match_the_names_desktop_reports() {
        for mode in Mode::value_variants() {
            assert_eq!(
                mode.to_possible_value().unwrap().get_name(),
                raku_protocol::cli::mode_argument((*mode).into())
            );
        }
        assert!(parse(&["send", "x", "--mode", "yolo"]).is_err());
    }

    #[test]
    fn provider_arguments_match_provider_ids() {
        for provider in Provider::value_variants() {
            assert_eq!(
                provider.to_possible_value().unwrap().get_name(),
                ProviderKind::from(*provider).id()
            );
        }
    }
}
