# Raku

> Forked from [waku.sh](https://waku.sh) ([egoist/waku](https://github.com/egoist/waku)).

Raku is a fast, native macOS app for working with local coding agents. Built
in Rust with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui),
it keeps all projects, sessions, transcripts, and state on your machine.

## Install

Download the latest build from [GitHub Releases](https://github.com/limboy/raku/releases/latest):

- **macOS (Apple Silicon):** Download and open `Raku-<version>.dmg`.

## Updates

Release builds check for signed updates from GitHub Releases in the background.
When an update is available, an **Install update** icon appears at the top of
the sidebar. Click it—or focus it and press Enter or Space—to install and
relaunch Raku. You can also run **Check for Updates…** from the app menu at any
time.

Updates use Sparkle. Development builds keep automatic updates disabled.

## Supported agents

Raku works with:

- Claude Code
- Codex CLI
- Pi

Install and authenticate at least one supported agent CLI before starting Raku.
Raku detects available CLIs automatically and uses each provider's native
structured protocol and session continuity.

## Features

### Projects and sessions

- Browse projects, sessions, and conversations side by side. Show or hide projects with `⌘B` or the title bar button. The session list stays visible.
- Use All Sessions, Needs Input, and Running to track work across projects. Select a project in the sidebar to return to its last visited session.
- Search all tasks by title and message content with `⌘K`. Move between sidebar sessions with `⌥↑` and `⌥↓`.
- Start tasks in a project or as projectless tasks, and recall earlier prompts with the up and down arrows in an empty composer.

### Finding and saving messages

Press `⌘K` to search. Click a session or use `↑` and `↓` to preview matching text and nearby messages. Title-only results show the latest exchange. Double-click, press `Enter`, or choose Open to jump to the match in the conversation.

Use the Project, Date, and Saved controls above the results or type filters directly. `Tab` and `Shift+Tab` move between the search field, controls, and preview.

- `project:raku scrolling` matches part of a project name. `project:"Raku App" scrolling` matches the full name. Both ignore case.
- `date:today`, `date:7d`, and `date:older` use local calendar days. The last seven days include today and the previous six days. Older results fall before that interval.
- `before:2026-12-01 scrolling` searches messages sent before local midnight on December 1. Title matches use the task creation date.
- `is:saved project:raku scrolling` searches individual saved messages. Use `is:saved` alone to browse them, newest messages first.

Use the bookmark and link buttons beside Copy under a prompt or completed reply to save it, remove it from saved messages, or copy its link. Links open the original message in the same local Raku installation. Deleting the task or rewinding past the message removes the target.

### Composer and agent control

- Switch models, reasoning effort, and access modes from a unified composer.
- Use `/plan` to toggle plan mode. The agent investigates and proposes a plan, then implements it once you approve.
- Queue or steer follow-up messages while an agent is streaming.
- Trigger native context compaction across providers.
- Run commands the agent hands you in an inline terminal, and resume the agent with the exit code and output.

### Command line

Choose **Install Command Line Tool…** in the app menu to add the `raku` command.
It opens Raku if it is not running.

```sh
raku .                                 # open the current directory as a project
raku send "fix the failing test"       # start a task in this project
raku send -p my-app "update the deps"  # choose the project by name or path
git diff | raku send "review this"     # append piped text to the prompt
```

`raku send` leaves Raku in the background and prints a link to the new task. Add
`--open` to show it, or `--json` for scripts. Tasks run with Full Access unless
you pass `--mode ask`, `accept-edits`, or `auto`. See `raku send --help` for
choosing a provider and model.

### Side chats and review

- Ask read-only side questions about a task, or about quoted transcript text (right-click → Side chat), without adding turns to the conversation.
- Review file diffs and changed files alongside the transcript, with a searchable file tree and previews for images and SVGs.
- Rewind Git-backed tasks with conversation-aware checkpoints, and recover state from automatic daily backups.

### Transcripts

- Render Markdown with native Mermaid diagrams (with a reusable preview window), LaTeX math, and collapsible long-paste snippets.
- Show provider retries, model switches, and warnings, and show failed turns with the provider's reason.
- Export full conversations as Markdown.
- Adjust the transcript font size (Small, Medium, Large).

### Usage and limits

- Inspect token usage and subscription plan quotas in the usage panel (`⌘U`), plus an estimated session cost for Pi tasks.

### Privacy and updates

- Keep all data on disk on your machine, with no account or remote service required.
- Receive signed updates through Sparkle from GitHub Releases.

## Architecture

The native desktop connects to a child `raku-daemon` process over loopback.
Provider sessions run in [`raku-core`](crates/raku-core), behind the
authenticated, versioned WebSocket contract in
[`raku-protocol`](crates/raku-protocol). Raku Desktop depends on
[`raku-client`](crates/raku-client), not on the daemon implementation. The
daemon owns task SQLite data, uploaded attachments, provider-native session
forks, and all workspace filesystem and Git operations; paths returned by it
always refer to the local machine. The desktop retains only presentation state
and a disposable preview cache.

Projectless task workspaces live under `~/.raku/projects/<date>/<slug>`. The
daemon moves workspaces created by the older `~/.raku/<date>/<slug>` layout on
first load.

Configuration ownership is separate too: the Release desktop writes
`~/.raku/app.json`, while Debug stays isolated at `temp/app.json`. Daemon
provider settings live in `~/.raku/settings.json`.

The command line tool in [`raku-cli`](crates/raku-cli) never talks to the
daemon. It hands its request to the desktop over a Unix socket beside the
desktop's data, readable only by the current user.

Release apps bundle and sign `raku-daemon` and `raku-cli`. Development keeps the daemon at
`target/debug/raku-debug-daemon`, allowing provider-only edits to rebuild and
replace the daemon without relaunching Raku Debug.

## Development

Development is supported on macOS and requires
[Rust 1.96 or newer](https://www.rust-lang.org/tools/install) and
[Bun](https://bun.sh/). Install the native build prerequisites listed in
[CONTRIBUTING.md](CONTRIBUTING.md) first.

```sh
bun install
bun run dev
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the development workflow and checks.

## Releases

[GitHub Actions](.github/workflows/release.yml) builds macOS
releases when a `v<version>` tag is pushed, or when the Release workflow is run
manually. The tag must match the version in `Cargo.toml`. After the macOS
build and update-feed check succeed, the workflow automatically publishes the
GitHub release and makes the update available to installed clients.

Each release includes a signed update archive and `appcast.xml`. Clients read
the feed directly from GitHub Releases, and CI verifies its download URL,
archive length, and signature before publishing.

Release setup uses repository Actions secrets for the Developer ID
certificate, App Store Connect API key, and `SPARKLE_PRIVATE_KEY`. Local macOS
releases use Raku's dedicated `sh.waku.updates` Keychain account. See
[RELEASING.md](RELEASING.md) for the complete secret list, key export commands,
notarization, and release steps.

## License

Raku is licensed under the [GNU General Public License v3.0 only](LICENSE).
