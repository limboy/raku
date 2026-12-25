//! Stopping one command agy is running.
//!
//! ACP can only cancel a whole turn (`session/cancel`), and agy reports neither
//! a pid nor a task id for a `run_command` call. agy does spawn every command
//! as a direct child leading its own process group, though, and settles the
//! tool call as `failed` when that group is signalled. So a stop finds the
//! call's process and signals its group.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::thread;
use std::time::{Duration, Instant};

/// How far a process may appear to start before Raku read the update that
/// announced it.
const LAUNCH_SKEW_MS: u64 = 1_000;
/// How long a stopped command gets to exit before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// A `run_command` call agy has not settled yet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RunningCommand {
    pub command: String,
    pub launched_at_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CommandProcess {
    /// Also its process group: only group leaders are listed.
    pid: libc::pid_t,
    started_at_ms: u64,
    argv: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum StopError {
    NotRunning,
    /// Several processes could be this command, so none was touched.
    Ambiguous,
}

/// Stops the process behind `call_id`, blocking until it exits or is killed.
pub(super) fn stop_command(
    agent_pid: u32,
    calls: &HashMap<String, RunningCommand>,
    call_id: &str,
) -> Result<(), StopError> {
    let processes = command_processes(agent_pid as libc::pid_t);
    let target = find_process(calls, call_id, &processes)?;
    // SAFETY: signalling a process group has no memory preconditions. The pid
    // is a group leader that was just listed as agy's child.
    if unsafe { libc::killpg(target.pid, libc::SIGTERM) } != 0 {
        return Err(StopError::NotRunning);
    }
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
        // SAFETY: signal 0 only checks that the group still exists.
        if unsafe { libc::killpg(target.pid, 0) } != 0 {
            return Ok(());
        }
    }
    // SAFETY: as above. The group has existed throughout, so its id cannot
    // have been reused.
    unsafe { libc::killpg(target.pid, libc::SIGKILL) };
    Ok(())
}

/// Finds the process running `call_id`'s command.
///
/// The command text settles most cases. A shell that `exec`s the last command
/// of a list can leave a process whose arguments say nothing about the call
/// (`cd app && npm run dev` becomes `node …/npm run dev`); then the call must
/// be the only one the process can belong to.
fn find_process<'a>(
    calls: &HashMap<String, RunningCommand>,
    call_id: &str,
    processes: &'a [CommandProcess],
) -> Result<&'a CommandProcess, StopError> {
    let call = calls.get(call_id).ok_or(StopError::NotRunning)?;
    let started_after = |process: &CommandProcess, launched_at_ms: u64| {
        process.started_at_ms + LAUNCH_SKEW_MS >= launched_at_ms
    };
    let candidates = processes
        .iter()
        .filter(|process| started_after(process, call.launched_at_ms))
        .collect::<Vec<_>>();

    // Repeats of one command look alike; the nearest launch tells them apart.
    if let Some(process) = candidates
        .iter()
        .filter(|process| runs_command(&process.argv, &call.command))
        .min_by_key(|process| process.started_at_ms.abs_diff(call.launched_at_ms))
    {
        return Ok(process);
    }

    let others = || {
        calls
            .iter()
            .filter(|(id, _)| id.as_str() != call_id)
            .map(|(_, other)| other)
    };
    let mut unclaimed = candidates.into_iter().filter(|process| {
        !others().any(|other| {
            started_after(process, other.launched_at_ms)
                && (runs_command(&process.argv, &other.command)
                    // Launched clearly later, yet before this process.
                    || other.launched_at_ms > call.launched_at_ms + LAUNCH_SKEW_MS)
        })
    });
    match (unclaimed.next(), unclaimed.next()) {
        (Some(process), None) => Ok(process),
        (None, _) => Err(StopError::NotRunning),
        (Some(_), Some(_)) => Err(StopError::Ambiguous),
    }
}

/// Whether `argv` is a shell given `command`, or what is left of `command`
/// once the shell replaced itself with it.
fn runs_command(argv: &[String], command: &str) -> bool {
    let command = command.trim();
    if command.is_empty() || argv.is_empty() {
        return false;
    }
    if argv.iter().any(|arg| arg.trim() == command) {
        return true;
    }
    // Arguments have lost the quoting the command was written with.
    let plain = |text: &str| {
        text.chars()
            .filter(|c| !matches!(c, '\'' | '"' | '\\'))
            .collect::<String>()
    };
    let (command, running) = (plain(command), plain(&argv.join(" ")));
    command
        .strip_suffix(running.as_str())
        .is_some_and(|before| before.is_empty() || before.ends_with([' ', ';', '&', '|', '\n']))
}

/// agy's direct children that lead their own process group. Its MCP servers
/// share agy's group, so they are never listed.
fn command_processes(agent_pid: libc::pid_t) -> Vec<CommandProcess> {
    let mut pids = vec![0 as libc::pid_t; 4096];
    // SAFETY: the buffer is writable for exactly the size passed.
    let listed = unsafe {
        libc::proc_listchildpids(
            agent_pid,
            pids.as_mut_ptr().cast::<c_void>(),
            (pids.len() * size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if listed <= 0 {
        return Vec::new();
    }
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(|pid| {
            // SAFETY: `proc_bsdinfo` is plain data, valid when zeroed.
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            // SAFETY: `info` is writable for `size` bytes.
            let written = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&raw mut info).cast::<c_void>(),
                    size,
                )
            };
            (written == size && info.pbi_ppid == agent_pid as u32 && info.pbi_pgid == pid as u32)
                .then(|| CommandProcess {
                    pid,
                    started_at_ms: info.pbi_start_tvsec * 1_000 + info.pbi_start_tvusec / 1_000,
                    argv: process_argv(pid).unwrap_or_default(),
                })
        })
        .collect()
}

fn process_argv(pid: libc::pid_t) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = 0usize;
    // SAFETY: a null buffer asks only for the size.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || size == 0 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    // SAFETY: the buffer is writable for `size` bytes.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buffer.as_mut_ptr().cast::<c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    buffer.truncate(size);
    parse_procargs(&buffer)
}

/// Reads the arguments out of a `KERN_PROCARGS2` buffer: `argc`, the
/// executable path, NUL padding, then the NUL-terminated arguments.
fn parse_procargs(buffer: &[u8]) -> Option<Vec<String>> {
    let (argc, rest) = buffer.split_first_chunk::<4>()?;
    let argc = usize::try_from(i32::from_ne_bytes(*argc)).ok()?;
    let rest = &rest[rest.iter().position(|byte| *byte == 0)?..];
    let rest = &rest[rest.iter().position(|byte| *byte != 0)?..];
    Some(
        rest.split(|byte| *byte == 0)
            .take(argc)
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::unix_time_millis;
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};

    fn process(pid: libc::pid_t, started_at_ms: u64, argv: &[&str]) -> CommandProcess {
        CommandProcess {
            pid,
            started_at_ms,
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
        }
    }

    fn calls(entries: &[(&str, &str, u64)]) -> HashMap<String, RunningCommand> {
        entries
            .iter()
            .map(|(id, command, launched_at_ms)| {
                (
                    (*id).to_owned(),
                    RunningCommand {
                        command: (*command).to_owned(),
                        launched_at_ms: *launched_at_ms,
                    },
                )
            })
            .collect()
    }

    fn found(
        calls: &HashMap<String, RunningCommand>,
        id: &str,
        processes: &[CommandProcess],
    ) -> Result<libc::pid_t, StopError> {
        find_process(calls, id, processes).map(|process| process.pid)
    }

    #[test]
    fn repeated_commands_resolve_to_their_own_process() {
        let calls = calls(&[
            ("a", "node bench.mjs", 100_000),
            ("b", "node bench.mjs", 500_000),
            ("c", "node bench.mjs && git status -s", 900_000),
        ]);
        let processes = [
            process(
                3,
                900_100,
                &["/bin/zsh", "-c", "node bench.mjs && git status -s"],
            ),
            process(2, 500_200, &["node", "bench.mjs"]),
            process(1, 100_900, &["node", "bench.mjs"]),
        ];
        assert_eq!(found(&calls, "a", &processes), Ok(1));
        assert_eq!(found(&calls, "b", &processes), Ok(2));
        assert_eq!(found(&calls, "c", &processes), Ok(3));
        assert_eq!(
            found(&calls, "gone", &processes),
            Err(StopError::NotRunning)
        );
    }

    #[test]
    fn an_exec_replaced_shell_is_found_by_elimination() {
        let npm = ["node", "/opt/homebrew/bin/npm", "run", "dev"];
        let calls = calls(&[
            ("dev", "cd app && npm run dev", 100_000),
            ("wait", "cd /tmp && sleep '60'", 100_010),
            ("later", "cd web && npm run dev", 500_000),
        ]);
        let processes = [
            process(1, 100_100, &npm),
            process(2, 100_100, &["sleep", "60"]),
            process(3, 500_100, &npm),
        ];
        assert_eq!(found(&calls, "wait", &processes), Ok(2));
        assert_eq!(found(&calls, "dev", &processes), Ok(1));
        assert_eq!(found(&calls, "later", &processes), Ok(3));
    }

    #[test]
    fn indistinguishable_processes_are_left_alone() {
        let npm = ["node", "/opt/homebrew/bin/npm", "run", "dev"];
        let calls = calls(&[
            ("app", "cd app && npm run dev", 100_000),
            ("web", "cd web && npm run dev", 100_010),
        ]);
        let processes = [process(1, 100_100, &npm), process(2, 100_110, &npm)];
        assert_eq!(found(&calls, "app", &processes), Err(StopError::Ambiguous));
        // A process older than the call is never its own.
        let older = [process(1, 50_000, &["node", "server.js"])];
        assert_eq!(found(&calls, "app", &older), Err(StopError::NotRunning));
    }

    #[test]
    fn command_match_respects_word_boundaries() {
        let argv = |args: &[&str]| args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        assert!(runs_command(&argv(&["zsh", "-c", "a && b"]), "a && b\n"));
        assert!(runs_command(&argv(&["echo", "a b"]), "cd x;echo \"a b\""));
        assert!(!runs_command(&argv(&["ode", "x"]), "node x"));
        assert!(!runs_command(&argv(&["node", "x"]), "node x && git status"));
        assert!(!runs_command(&[], "node x"));
    }

    #[test]
    fn stopping_ends_the_whole_group_and_only_that_one() {
        // The trailing command keeps the shell from replacing itself.
        let spawn = |command: &str| {
            let mut shell = std::process::Command::new("/bin/sh");
            shell.args(["-c", command]).process_group(0);
            crate::command_env::spawn(&mut shell).unwrap()
        };
        let launched_at_ms = unix_time_millis();
        let mut target = spawn("sleep 41; true");
        let mut other = spawn("sleep 42; true");
        let calls = calls(&[
            ("target", "sleep 41; true", launched_at_ms),
            ("other", "sleep 42; true", launched_at_ms),
        ]);
        // Reap concurrently, as agy does, so the group disappears.
        let reaper = thread::spawn(move || target.wait().unwrap());

        let result = stop_command(std::process::id(), &calls, "target");
        let other_running = other.try_wait().unwrap().is_none();
        // SAFETY: `other` is unreaped, so its process group id is still its own.
        unsafe { libc::killpg(other.id() as libc::pid_t, libc::SIGKILL) };
        other.wait().unwrap();

        assert_eq!(result, Ok(()));
        assert_eq!(reaper.join().unwrap().signal(), Some(libc::SIGTERM));
        assert!(other_running);
    }
}
