//! Process environment capture and provider-safe command spawning.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};

const LOGIN_SHELL_ENV_TIMEOUT: Duration = Duration::from_secs(5);
const INTERACTIVE_SHELL_ENV_TIMEOUT: Duration = Duration::from_secs(3);
// The capture file is created empty with private permissions. Append so a
// profile's noclobber option cannot reject writing to the existing file.
const SHELL_ENV_COMMAND: &str = "/usr/bin/env -0 >> \"$RAKU_SHELL_ENV_CAPTURE_FILE\"";

type ShellEnvironment = Vec<(OsString, OsString)>;

static LOGIN_SHELL_ENVIRONMENT: OnceLock<RwLock<Option<ShellEnvironment>>> = OnceLock::new();
static SHELL_ENV_CAPTURE_ID: AtomicU64 = AtomicU64::new(0);

/// Build a command with the environment a terminal-launched Raku normally
/// inherits. Apps opened through LaunchServices do not receive variables
/// exported by the user's shell, including the PATH needed by script-based
/// CLIs whose shebang uses `/usr/bin/env` (for example, an npm-installed Codex
/// launcher needs `node`). Callers can add provider-specific overrides after
/// this.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let program = program.as_ref();
    let search_path = child_search_path(Path::new(program));
    let mut command = Command::new(program);
    command.envs(shell_environment());
    if let Some(search_path) = search_path {
        command.env("PATH", search_path);
    }
    command
}

/// The `PATH` a provider CLI runs with: every directory Raku itself searched,
/// plus the one the binary was found in.
///
/// Detection resolves CLIs from more directories than the desktop process
/// inherits — a Bun or npm global prefix that the GUI `PATH` predates, for
/// example — so a CLI found in one of them has to *run* with them too.
/// For example, a launcher with a `/usr/bin/env node` shebang needs Node
/// on the child's `PATH` even when we know the launcher's absolute path.
fn child_search_path(program: &Path) -> Option<OsString> {
    let mut directories = executable_search_paths();
    // Last, not first: an install outside the known prefixes still finds its
    // runtime, while the user's own `PATH` order decides everything else.
    directories.extend(
        program
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf),
    );
    let mut seen = HashSet::new();
    directories.retain(|directory| seen.insert(directory.clone()));
    std::env::join_paths(directories).ok()
}

/// Spawn `command` with `SIGCHLD` unblocked in the child. On macOS, libdispatch
/// worker threads (which back GPUI's background executor) block `SIGCHLD`, and
/// a process spawned from such a thread inherits the blocked mask. That breaks
/// provider-side async process reapers. The caller's mask is restored as soon
/// as the child has been created.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    with_sigchld_unblocked(|| command.spawn())
}

/// Spawn `command` through [`spawn`] and collect its output.
///
/// `Command::spawn` inherits standard streams by default, unlike
/// `Command::output`. Own all three streams here so callers keep the latter's
/// behavior while the signal mask is changed only for the spawn itself.
pub fn output(command: &mut Command) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    spawn(command)?.wait_with_output()
}

/// Run `command` in its own process group, killing the group after `timeout`,
/// and return its interleaved stdout and stderr.
///
/// Output goes to an unlinked file rather than a pipe, because a background
/// process the command leaves behind would hold a pipe open forever.
pub(crate) fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<(ExitStatus, String)> {
    let path = std::env::temp_dir().join(format!("raku-output-{}", uuid::Uuid::new_v4()));
    let mut log = OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    fs::remove_file(&path)?;
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .process_group(0);
    let status = wait_for_child(&mut spawn(command)?, timeout)?;
    let mut output = Vec::new();
    log.seek(SeekFrom::Start(0))?;
    log.read_to_end(&mut output)?;
    Ok((status, String::from_utf8_lossy(&output).into_owned()))
}

/// Normalize a Raku-owned provider thread before a dependency spawns the child
/// internally. The ACP SDK owns its `async_process::Command`, so its dedicated
/// connection thread uses this once at startup instead of [`spawn`].
#[allow(dead_code)]
pub(crate) fn unblock_sigchld_for_current_thread() -> io::Result<()> {
    let sigchld = sigchld_set()?;
    pthread_result(unsafe {
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &sigchld, std::ptr::null_mut())
    })
}

fn with_sigchld_unblocked<T>(operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let _restore = SignalMaskRestore::unblock_sigchld()?;
    operation()
}

fn sigchld_set() -> io::Result<libc::sigset_t> {
    let mut set = MaybeUninit::<libc::sigset_t>::uninit();
    if unsafe { libc::sigemptyset(set.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut set = unsafe { set.assume_init() };
    if unsafe { libc::sigaddset(&mut set, libc::SIGCHLD) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(set)
}

fn pthread_result(status: libc::c_int) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        // pthread APIs return the error number directly instead of setting
        // errno, so `last_os_error` would report unrelated thread state.
        Err(io::Error::from_raw_os_error(status))
    }
}

struct SignalMaskRestore(libc::sigset_t);

impl SignalMaskRestore {
    fn unblock_sigchld() -> io::Result<Self> {
        let sigchld = sigchld_set()?;
        let mut previous = MaybeUninit::<libc::sigset_t>::uninit();
        pthread_result(unsafe {
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &sigchld, previous.as_mut_ptr())
        })?;
        Ok(Self(unsafe { previous.assume_init() }))
    }
}

impl Drop for SignalMaskRestore {
    fn drop(&mut self) {
        let _ = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut()) };
    }
}

pub fn find_executable(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    executable_search_paths()
        .into_iter()
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

/// Resolve a user-supplied binary override: `~` expands to the home
/// directory, a path must point at an existing file, and a bare name searches
/// the same directories as [`find_executable`].
pub fn resolve_binary_override(spec: &str) -> Option<PathBuf> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    if let Some(rest) = spec.strip_prefix("~/") {
        let candidate = dirs::home_dir()?.join(rest);
        return candidate.is_file().then_some(candidate);
    }
    find_executable(spec)
}

pub fn executable_search_path() -> Option<std::ffi::OsString> {
    std::env::join_paths(executable_search_paths()).ok()
}

/// Resolve the user's interactive login-shell environment and cache it for
/// provider discovery and every later child process. This starts a shell and
/// must therefore only be called from a background thread.
pub fn refresh_from_default_shell() -> bool {
    let Some(environment) = resolve_default_shell_environment(LOGIN_SHELL_ENV_TIMEOUT) else {
        return false;
    };
    *login_shell_environment()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(environment);
    true
}

fn executable_search_paths() -> Vec<PathBuf> {
    search_paths_from(
        cached_login_shell_variable(OsStr::new("PATH")).as_deref(),
        std::env::var_os("PATH").as_deref(),
        dirs::home_dir().as_deref(),
    )
}

fn login_shell_environment() -> &'static RwLock<Option<ShellEnvironment>> {
    LOGIN_SHELL_ENVIRONMENT.get_or_init(|| RwLock::new(None))
}

pub(crate) fn shell_environment() -> ShellEnvironment {
    login_shell_environment()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_default()
}

fn cached_login_shell_variable(name: &OsStr) -> Option<OsString> {
    login_shell_environment()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()?
        .iter()
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| value.clone())
}

fn search_paths_from(
    shell_path: Option<&OsStr>,
    inherited_path: Option<&OsStr>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for path in [shell_path, inherited_path].into_iter().flatten() {
        directories.extend(std::env::split_paths(path));
    }
    if let Some(home) = home {
        directories.extend(user_tool_directories(home));
    }
    directories.extend(system_tool_directories());

    let mut seen = HashSet::new();
    directories.retain(|directory| seen.insert(directory.clone()));
    directories
}

/// Where per-user package managers put the provider CLIs, in case the
/// inherited `PATH` predates the install.
fn user_tool_directories(home: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".local/bin"),
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        home.join(".local/share/mise/shims"),
        home.join(".volta/bin"),
    ]
}

fn system_tool_directories() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/sbin"),
        PathBuf::from("/sbin"),
    ]
}

fn resolve_default_shell_environment(timeout: Duration) -> Option<ShellEnvironment> {
    let started_at = Instant::now();
    for shell in default_shell_candidates() {
        for shell_args in [["-i", "-l", "-c"].as_slice(), ["-l", "-c"].as_slice()] {
            let remaining = timeout.checked_sub(started_at.elapsed())?;
            if remaining.is_zero() {
                return None;
            }
            // Leave part of the total budget for a non-interactive login-shell
            // fallback when an interactive rc file blocks or exits early.
            let attempt_timeout = if shell_args.first() == Some(&"-i") {
                remaining.min(INTERACTIVE_SHELL_ENV_TIMEOUT)
            } else {
                remaining
            };
            if let Some(environment) =
                capture_shell_environment(&shell, shell_args, attempt_timeout)
            {
                return Some(environment);
            }
        }
    }
    None
}

fn default_shell_candidates() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    candidates.extend(
        std::env::var_os("SHELL")
            .filter(|shell| !shell.is_empty())
            .map(PathBuf::from),
    );
    candidates.extend(account_default_shell());
    candidates.push(PathBuf::from("/bin/zsh"));

    let mut seen = HashSet::new();
    candidates.retain(|shell| seen.insert(shell.clone()));
    candidates
}

fn account_default_shell() -> Option<PathBuf> {
    let suggested_size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut buffer_size = if suggested_size > 0 {
        suggested_size as usize
    } else {
        16 * 1024
    };
    loop {
        let mut passwd = MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let mut buffer = vec![0_u8; buffer_size];
        let status = unsafe {
            libc::getpwuid_r(
                libc::geteuid(),
                passwd.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer_size < 1024 * 1024 {
            buffer_size *= 2;
            continue;
        }
        if status != 0 || result.is_null() {
            return None;
        }
        let shell = unsafe { (*result).pw_shell };
        if shell.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(shell) }.to_bytes();
        return (!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes.to_vec())));
    }
}

fn capture_shell_environment(
    shell: &Path,
    shell_args: &[&str],
    timeout: Duration,
) -> Option<ShellEnvironment> {
    let capture = ShellEnvironmentCapture::create()?;
    let mut command = Command::new(shell);
    command
        .args(shell_args)
        .arg(SHELL_ENV_COMMAND)
        .env("RAKU_SHELL_ENV_CAPTURE_FILE", capture.path())
        // Match shell-env's safeguards for common interactive zsh setups so
        // an update prompt or tmux auto-start cannot consume the probe budget.
        .env("DISABLE_AUTO_UPDATE", "true")
        .env("ZSH_TMUX_AUTOSTARTED", "true")
        .env("ZSH_TMUX_AUTOSTART", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.process_group(0);

    let mut child = spawn(&mut command).ok()?;
    if !wait_for_child(&mut child, timeout).ok()?.success() {
        return None;
    }
    parse_shell_environment(&fs::read(capture.path()).ok()?)
}

fn parse_shell_environment(bytes: &[u8]) -> Option<ShellEnvironment> {
    let environment = bytes
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let separator = entry.iter().position(|byte| *byte == b'=')?;
            if separator == 0 {
                return None;
            }
            let name = OsString::from_vec(entry[..separator].to_vec());
            if is_shell_capture_variable(&name) {
                return None;
            }
            let value = OsString::from_vec(entry[separator + 1..].to_vec());
            Some((name, value))
        })
        .collect::<Vec<_>>();
    (!environment.is_empty()).then_some(environment)
}

fn is_shell_capture_variable(name: &OsStr) -> bool {
    [
        "RAKU_SHELL_ENV_CAPTURE_FILE",
        "DISABLE_AUTO_UPDATE",
        "ZSH_TMUX_AUTOSTARTED",
        "ZSH_TMUX_AUTOSTART",
    ]
    .into_iter()
    .any(|candidate| name == OsStr::new(candidate))
}

fn wait_for_child(child: &mut Child, timeout: Duration) -> io::Result<ExitStatus> {
    let started_at = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if started_at.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                terminate_shell_capture(child);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("child process did not exit within {timeout:?}"),
                ));
            }
            Err(error) => {
                terminate_shell_capture(child);
                return Err(error);
            }
        }
    }
}

fn terminate_shell_capture(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

struct ShellEnvironmentCapture(PathBuf);

impl ShellEnvironmentCapture {
    fn create() -> Option<Self> {
        for _ in 0..16 {
            let id = SHELL_ENV_CAPTURE_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!(".raku-shell-env-{}-{id}", std::process::id()));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            options.mode(0o600);
            match options.open(&path) {
                Ok(_) => return Some(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ShellEnvironmentCapture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::PermissionsExt;

    fn command_search_path(command: &Command) -> Vec<PathBuf> {
        let path = command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("PATH"))
            .and_then(|(_, value)| value)
            .expect("a provider command sets PATH for its child");
        std::env::split_paths(path).collect()
    }

    #[test]
    fn output_with_timeout_ignores_processes_left_behind() {
        let started_at = Instant::now();
        let (status, output) = output_with_timeout(
            Command::new("/bin/sh").args(["-c", "sleep 5 & echo out; echo err >&2; exit 3"]),
            Duration::from_secs(4),
        )
        .unwrap();

        assert_eq!(status.code(), Some(3));
        assert_eq!(output, "out\nerr\n");
        assert!(started_at.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn output_with_timeout_stops_a_stuck_command() {
        let error = output_with_timeout(
            Command::new("/bin/sleep").arg("30"),
            Duration::from_millis(50),
        )
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// A CLI resolved from a directory the desktop `PATH` never had must run
    /// with that directory too so its launcher can find the runtime.
    #[test]
    fn a_provider_cli_runs_with_the_directories_detection_searched() {
        let program = PathBuf::from("/opt/raku-fixture/bin/pi");

        let directories = command_search_path(&command(&program));

        assert!(directories.contains(&program.parent().expect("fixture parent").to_path_buf()));
        for searched in executable_search_paths() {
            assert!(
                directories.contains(&searched),
                "{} is searched during detection but missing from the child PATH",
                searched.display()
            );
        }
    }

    #[test]
    fn a_bare_program_name_contributes_no_search_directory() {
        let directories = command_search_path(&command("git"));

        assert_eq!(directories, executable_search_paths());
    }

    #[test]
    fn output_captures_stdout_and_stderr() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf stdout; printf stderr >&2"]);

        let output = output(&mut command).expect("command should run");

        assert_eq!(output.stdout, b"stdout");
        assert_eq!(output.stderr, b"stderr");
    }

    #[test]
    fn child_wait_distinguishes_exit_status_from_timeout_and_reaps_the_child() {
        const CHILD_MODE: &str = "RAKU_CHILD_WAIT_TEST_MODE";
        if let Some(mode) = std::env::var_os(CHILD_MODE) {
            match mode.to_str().expect("child mode") {
                "success" => std::process::exit(0),
                "failure" => std::process::exit(23),
                "hang" => loop {
                    std::thread::park();
                },
                _ => panic!("unknown child mode"),
            }
        }

        for mode in ["success", "failure", "hang"] {
            let mut command = Command::new(std::env::current_exe().expect("test executable"));
            command
                .args([
                    "--exact",
                    "command_env::tests::child_wait_distinguishes_exit_status_from_timeout_and_reaps_the_child",
                ])
                .env(CHILD_MODE, mode)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command.process_group(0);
            let mut child = spawn(&mut command).expect("spawn child fixture");
            if mode == "hang" {
                let error = wait_for_child(&mut child, Duration::ZERO).expect_err("timeout");
                assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                assert!(
                    !child
                        .try_wait()
                        .expect("read killed child status")
                        .unwrap()
                        .success()
                );
            } else {
                let status = wait_for_child(&mut child, Duration::from_secs(60))
                    .expect("child fixture should exit");
                assert_eq!(status.code(), Some(if mode == "success" { 0 } else { 23 }));
            }
        }
    }

    fn sigchld_is_blocked() -> io::Result<bool> {
        let mut current = MaybeUninit::<libc::sigset_t>::uninit();
        pthread_result(unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), current.as_mut_ptr())
        })?;
        Ok(unsafe { libc::sigismember(current.as_ptr(), libc::SIGCHLD) } == 1)
    }

    fn block_sigchld() -> io::Result<SignalMaskRestore> {
        let sigchld = sigchld_set()?;
        let mut previous = MaybeUninit::<libc::sigset_t>::uninit();
        pthread_result(unsafe {
            libc::pthread_sigmask(libc::SIG_BLOCK, &sigchld, previous.as_mut_ptr())
        })?;
        Ok(SignalMaskRestore(unsafe { previous.assume_init() }))
    }

    #[test]
    fn spawn_unblocks_sigchld_in_the_child_and_restores_the_caller() {
        if std::env::var_os("RAKU_SIGCHLD_CHILD_PROBE").is_some() {
            assert!(!sigchld_is_blocked().expect("read child signal mask"));
            return;
        }

        let _restore_original = block_sigchld().expect("block SIGCHLD for the fixture");
        assert!(sigchld_is_blocked().expect("read blocked parent mask"));

        let mut command = Command::new(std::env::current_exe().expect("resolve test executable"));
        command
            .args([
                "--exact",
                "command_env::tests::spawn_unblocks_sigchld_in_the_child_and_restores_the_caller",
                "--nocapture",
            ])
            .env("RAKU_SIGCHLD_CHILD_PROBE", "1");
        let output = output(&mut command).expect("spawn child signal probe");

        assert!(
            output.status.success(),
            "child signal probe failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(sigchld_is_blocked().expect("read restored parent mask"));
    }

    #[test]
    fn dedicated_provider_thread_can_normalize_sigchld() {
        let _restore_original = block_sigchld().expect("block SIGCHLD for the fixture");

        unblock_sigchld_for_current_thread().expect("unblock provider thread");

        assert!(!sigchld_is_blocked().expect("read normalized signal mask"));
    }

    #[test]
    fn launch_services_path_is_extended_for_script_based_clis() {
        let home = Path::new("/Users/example");
        let paths = search_paths_from(None, Some(OsStr::new("/usr/bin:/bin")), Some(home));

        assert_eq!(paths[0], PathBuf::from("/usr/bin"));
        assert_eq!(paths[1], PathBuf::from("/bin"));
        assert!(paths.contains(&home.join(".bun/bin")));
        assert!(paths.contains(&home.join(".local/share/mise/shims")));
        assert!(paths.contains(&PathBuf::from("/opt/homebrew/bin")));
        assert_eq!(
            paths
                .iter()
                .filter(|path| *path == Path::new("/bin"))
                .count(),
            1
        );
    }

    #[test]
    fn login_shell_path_precedes_the_inherited_desktop_path() {
        let paths = search_paths_from(
            Some(OsStr::new(
                "/Users/example/.nvm/versions/node/v22.0.0/bin:/Users/example/.local/share/fnm/current/bin",
            )),
            Some(OsStr::new("/usr/bin:/bin")),
            None,
        );

        assert_eq!(
            paths[..4],
            [
                PathBuf::from("/Users/example/.nvm/versions/node/v22.0.0/bin"),
                PathBuf::from("/Users/example/.local/share/fnm/current/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin"),
            ]
        );
    }

    #[test]
    fn parses_null_delimited_environment_without_losing_value_contents() {
        let environment = parse_shell_environment(
            b"PATH=/Users/example/.fnm/current/bin:/usr/bin\0TOKEN=line one\nline two=rest\0EMPTY=\0RAKU_SHELL_ENV_CAPTURE_FILE=/tmp/capture\0",
        )
        .expect("parse shell environment");

        assert_eq!(
            environment,
            vec![
                (
                    OsString::from("PATH"),
                    OsString::from("/Users/example/.fnm/current/bin:/usr/bin"),
                ),
                (
                    OsString::from("TOKEN"),
                    OsString::from("line one\nline two=rest"),
                ),
                (OsString::from("EMPTY"), OsString::new()),
            ]
        );
    }

    #[test]
    fn captures_environment_when_noclobber_is_enabled() {
        let environment =
            capture_shell_environment(Path::new("/bin/sh"), &["-C", "-c"], LOGIN_SHELL_ENV_TIMEOUT)
                .expect("capture environment with noclobber enabled");

        assert_eq!(
            environment
                .iter()
                .find(|(name, _)| name == OsStr::new("PATH"))
                .map(|(_, value)| value.clone()),
            std::env::var_os("PATH"),
        );
    }

    #[test]
    fn captures_environment_from_a_shell_process() {
        let id = SHELL_ENV_CAPTURE_ID.fetch_add(1, Ordering::Relaxed);
        let directory =
            std::env::temp_dir().join(format!("raku-command-env-test-{}-{id}", std::process::id()));
        fs::create_dir(&directory).expect("create shell fixture directory");
        let shell = directory.join("fake-shell");
        fs::write(
            &shell,
            "#!/bin/sh\n/usr/bin/printf 'PATH=/Users/example/.fnm/current/bin:/usr/bin\\000RAKU_TEST_TOKEN=from-shell\\000' > \"$RAKU_SHELL_ENV_CAPTURE_FILE\"\n",
        )
        .expect("write shell fixture");
        let mut permissions = fs::metadata(&shell)
            .expect("read shell fixture")
            .permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&shell, permissions).expect("make shell fixture executable");

        let environment =
            capture_shell_environment(&shell, &["-i", "-l", "-c"], LOGIN_SHELL_ENV_TIMEOUT)
                .expect("capture shell environment");

        assert_eq!(
            environment,
            vec![
                (
                    OsString::from("PATH"),
                    OsString::from("/Users/example/.fnm/current/bin:/usr/bin"),
                ),
                (
                    OsString::from("RAKU_TEST_TOKEN"),
                    OsString::from("from-shell"),
                ),
            ]
        );
        let _ = fs::remove_file(shell);
        let _ = fs::remove_dir(directory);
    }
}
