//! Puts the bundled command line tool on the user's `PATH`.

use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;

use anyhow::Context as _;

use super::*;

/// The tool's file name in the app bundle. A `raku` command that resolves to
/// it is ours, whichever copy of the app it points into.
const EXECUTABLE_NAME: &str = "raku-cli";

/// Debug gets its own name so development never takes over the installed
/// app's command.
const COMMAND_NAME: &str = if cfg!(debug_assertions) {
    "raku-debug"
} else {
    "raku"
};

/// Offered when another program, such as the Raku language, is already `raku`.
const FALLBACK_COMMAND_NAME: &str = "raku-app";

const LOGIN_SHELL_TIMEOUT: Duration = Duration::from_secs(5);
const PATH_MARKER: &str = "__RAKU_PATH__";

/// Where the command can go and what is already there.
#[derive(Clone, Debug, Eq, PartialEq)]
struct InstallPlan {
    /// The bundled tool the command will point to.
    executable: PathBuf,
    directory: PathBuf,
    name: &'static str,
    /// The other program that keeps `name` from being [`COMMAND_NAME`].
    conflict: Option<PathBuf>,
    /// `None` when the login shell did not say what its `PATH` is.
    on_path: Option<bool>,
}

impl Raku {
    pub(crate) fn install_command_line_tool(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.activate_window();
        cx.spawn_in(window, async move |raku, cx| {
            let plan = cx
                .background_executor()
                .spawn(async { plan_install() })
                .await;
            let plan = match plan {
                Ok(plan) => plan,
                Err(error) => return report(&raku, Err(error), cx),
            };
            if let Some(conflict) = &plan.conflict {
                let detail = tr!(
                    "cli.conflict_detail",
                    path = conflict.display(),
                    name = plan.name
                );
                let answer = raku.update_in(cx, |_, window, cx| {
                    window.prompt(
                        gpui::PromptLevel::Info,
                        &tr!("cli.conflict_title", name = COMMAND_NAME),
                        Some(&detail),
                        &[
                            gpui::PromptButton::cancel(tr!("common.cancel")),
                            gpui::PromptButton::new(tr!("cli.install_as", name = plan.name)),
                        ],
                        cx,
                    )
                });
                let Ok(answer) = answer else { return };
                if answer.await.ok() != Some(1) {
                    return;
                }
            }
            let installed = cx
                .background_executor()
                .spawn(async move { install(&plan).map(|_| plan) })
                .await;
            report(&raku, installed, cx);
        })
        .detach();
    }
}

fn report(
    raku: &WeakEntity<Raku>,
    installed: anyhow::Result<InstallPlan>,
    cx: &mut gpui::AsyncWindowContext,
) {
    let (level, title, detail) = match installed {
        Ok(plan) => {
            let command = plan.directory.join(plan.name);
            let detail = match plan.on_path {
                Some(true) => tr!(
                    "cli.installed_detail",
                    path = command.display(),
                    name = plan.name
                ),
                Some(false) => tr!(
                    "cli.installed_off_path_detail",
                    path = command.display(),
                    directory = plan.directory.display()
                ),
                None => tr!(
                    "cli.installed_unknown_path_detail",
                    path = command.display(),
                    directory = plan.directory.display()
                ),
            };
            (gpui::PromptLevel::Info, tr!("cli.installed_title"), detail)
        }
        Err(error) => (
            gpui::PromptLevel::Warning,
            tr!("cli.install_failed_title"),
            format!("{error:#}"),
        ),
    };
    let _ = raku.update_in(cx, |_, window, cx| {
        let answer = window.prompt(
            level,
            &title,
            Some(&detail),
            &[gpui::PromptButton::ok(tr!("common.ok"))],
            cx,
        );
        cx.spawn(async move |_, _| {
            let _ = answer.await;
        })
        .detach();
    });
}

/// Reads the filesystem and starts a login shell, so background only.
fn plan_install() -> anyhow::Result<InstallPlan> {
    let executable = bundled_executable()?;
    let home = dirs::home_dir().context("the home directory is unavailable")?;
    let shell = raku_client::command_env::default_terminal_shell();
    let search = login_shell_path(&shell, LOGIN_SHELL_TIMEOUT);
    // The usual places still reveal most conflicts when the shell cannot.
    let usual = || {
        raku_client::command_env::executable_search_path()
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default()
    };
    let mut plan = plan_install_in(
        executable,
        Path::new("/usr/local/bin"),
        &home.join(".local/bin"),
        &search.clone().unwrap_or_else(usual),
    )?;
    if search.is_none() {
        plan.on_path = None;
    }
    Ok(plan)
}

fn plan_install_in(
    executable: PathBuf,
    shared: &Path,
    personal: &Path,
    search: &[PathBuf],
) -> anyhow::Result<InstallPlan> {
    let directory = if is_writable_directory(shared) {
        shared
    } else {
        personal
    };
    // A command in any of these would shadow ours or be replaced by it.
    let other = |name: &str| {
        search
            .iter()
            .map(PathBuf::as_path)
            .chain([directory])
            .map(|directory| directory.join(name))
            .find(|command| is_other_program(command))
    };
    let conflict = other(COMMAND_NAME);
    let name = if conflict.is_some() {
        if let Some(path) = other(FALLBACK_COMMAND_NAME) {
            anyhow::bail!(tr!("cli.names_taken", path = path.display()));
        }
        FALLBACK_COMMAND_NAME
    } else {
        COMMAND_NAME
    };
    Ok(InstallPlan {
        executable,
        name,
        conflict,
        on_path: Some(search.iter().any(|entry| entry == directory)),
        directory: directory.to_owned(),
    })
}

fn bundled_executable() -> anyhow::Result<PathBuf> {
    let current = std::env::current_exe()?.canonicalize()?;
    // A disk image, or the randomized path macOS runs a quarantined app from,
    // is gone after the next restart and would leave a dead link behind.
    if is_on_read_only_volume(&current) {
        anyhow::bail!(tr!("cli.move_to_applications"));
    }
    current
        .ancestors()
        .skip(1)
        // Development keeps the tool in Cargo's output directory, around the
        // bundle rather than inside it.
        .take(if cfg!(debug_assertions) { 4 } else { 1 })
        .map(|directory| directory.join(EXECUTABLE_NAME))
        .find(|path| path.is_file())
        .context("raku-cli is missing from this build")
}

fn is_on_read_only_volume(path: &Path) -> bool {
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is NUL-terminated, and `statfs` only writes `stats`, for
    // which all zeroes is a valid value.
    unsafe {
        let mut stats: libc::statfs = std::mem::zeroed();
        libc::statfs(path.as_ptr(), &mut stats) == 0 && stats.f_flags & libc::MNT_RDONLY as u32 != 0
    }
}

fn is_writable_directory(path: &Path) -> bool {
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `name` is NUL-terminated and outlives the call.
    path.is_dir() && unsafe { libc::access(name.as_ptr(), libc::W_OK) == 0 }
}

/// Whether something that is not a link to our tool is at `command`. A link
/// whose app was moved or deleted still names it, so it can be replaced.
fn is_other_program(command: &Path) -> bool {
    match std::fs::read_link(command) {
        Ok(target) => {
            let target = command.canonicalize().unwrap_or(target);
            target
                .file_name()
                .is_none_or(|name| name != EXECUTABLE_NAME)
        }
        // Not a link: a real program, unless nothing is there.
        Err(_) => command.symlink_metadata().is_ok(),
    }
}

fn install(plan: &InstallPlan) -> anyhow::Result<()> {
    let link = || -> io::Result<()> {
        std::fs::create_dir_all(&plan.directory)?;
        // Renaming over an earlier link leaves no moment without a command.
        let staged = plan
            .directory
            .join(format!(".{}-{}", plan.name, Uuid::new_v4().simple()));
        std::os::unix::fs::symlink(&plan.executable, &staged)?;
        std::fs::rename(&staged, plan.directory.join(plan.name)).inspect_err(|_| {
            let _ = std::fs::remove_file(&staged);
        })
    };
    link().with_context(|| plan.directory.join(plan.name).display().to_string())
}

/// `PATH` as a new terminal would have it. An app started from the Dock gets
/// only the system's.
fn login_shell_path(shell: &Path, timeout: Duration) -> Option<Vec<PathBuf>> {
    // `printenv` rather than `$PATH`, which fish prints as a list.
    let mut child = std::process::Command::new(shell)
        .args(["-l", "-i", "-c"])
        .arg(format!(
            "echo {PATH_MARKER}; /usr/bin/printenv PATH; echo {PATH_MARKER}"
        ))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (sender, receiver) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = sender.send(read_marked_path(io::BufReader::new(stdout)));
    });
    let path = receiver.recv_timeout(timeout);
    if path.is_err() {
        // Whatever a startup file is waiting for has to go as well. It holds
        // the pipe, and the thread above reads until that closes.
        // SAFETY: the shell leads its own group and has not been waited for,
        // so the ID cannot have been reused.
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
    path.ok().flatten()
}

/// Stops at the closing marker rather than the end of the output, which a
/// background process started by the shell can hold open indefinitely.
fn read_marked_path(mut output: impl io::BufRead) -> Option<Vec<PathBuf>> {
    let mut read = Vec::new();
    while output.read_until(b'\n', &mut read).ok()? > 0 {
        let text = String::from_utf8_lossy(&read);
        let mut parts = text.split(PATH_MARKER).skip(1);
        if let (Some(path), Some(_)) = (parts.next(), parts.next()) {
            let path = path.trim();
            return (!path.is_empty()).then(|| std::env::split_paths(path).collect());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    struct Machine {
        root: PathBuf,
        executable: PathBuf,
        shared: PathBuf,
        personal: PathBuf,
    }

    impl Machine {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("raku-install-{}", Uuid::new_v4()));
            let executable = root.join("Raku.app/Contents/MacOS").join(EXECUTABLE_NAME);
            let shared = root.join("shared");
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::create_dir_all(&shared).unwrap();
            std::fs::write(&executable, "").unwrap();
            Self {
                executable: executable.canonicalize().unwrap(),
                personal: root.join("home/.local/bin"),
                shared,
                root,
            }
        }

        fn plan(&self, search: &[&Path]) -> anyhow::Result<InstallPlan> {
            let search = search
                .iter()
                .map(|path| path.to_path_buf())
                .collect::<Vec<_>>();
            plan_install_in(
                self.executable.clone(),
                &self.shared,
                &self.personal,
                &search,
            )
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.shared, std::fs::Permissions::from_mode(0o755));
            std::fs::remove_dir_all(&self.root).ok();
        }
    }

    #[test]
    fn a_link_is_created_and_later_moved_to_a_new_app() {
        let machine = Machine::new();
        let plan = machine.plan(&[&machine.shared]).unwrap();
        assert_eq!(plan.name, COMMAND_NAME);
        assert_eq!(plan.directory, machine.shared);
        assert_eq!(plan.on_path, Some(true));
        assert!(plan.conflict.is_none());
        install(&plan).unwrap();
        let command = machine.shared.join(COMMAND_NAME);
        assert_eq!(command.canonicalize().unwrap(), machine.executable);

        // The app was moved, which leaves a dead link that is still ours.
        std::fs::remove_file(&command).unwrap();
        symlink("/gone/Raku.app/Contents/MacOS/raku-cli", &command).unwrap();
        let plan = machine.plan(&[&machine.shared]).unwrap();
        assert_eq!(plan.name, COMMAND_NAME);
        install(&plan).unwrap();
        assert_eq!(command.canonicalize().unwrap(), machine.executable);
        assert_eq!(std::fs::read_dir(&machine.shared).unwrap().count(), 1);
    }

    #[test]
    fn another_program_keeps_its_name() {
        let machine = Machine::new();
        let rakudo = machine.root.join("homebrew");
        std::fs::create_dir_all(&rakudo).unwrap();
        // Homebrew links its commands, so a link alone does not make it ours.
        std::fs::write(rakudo.join("rakudo"), "language").unwrap();
        let theirs = rakudo.join(COMMAND_NAME);
        symlink(rakudo.join("rakudo"), &theirs).unwrap();

        let plan = machine.plan(&[&rakudo, &machine.shared]).unwrap();
        assert_eq!(plan.name, FALLBACK_COMMAND_NAME);
        assert_eq!(plan.conflict.as_deref(), Some(theirs.as_path()));
        install(&plan).unwrap();
        assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "language");
        assert!(!machine.shared.join(COMMAND_NAME).exists());

        std::fs::write(rakudo.join(FALLBACK_COMMAND_NAME), "").unwrap();
        assert!(machine.plan(&[&rakudo]).is_err());
    }

    #[test]
    fn an_unlisted_program_in_the_target_directory_is_not_replaced() {
        let machine = Machine::new();
        std::fs::write(machine.shared.join(COMMAND_NAME), "theirs").unwrap();
        let plan = machine.plan(&[]).unwrap();
        assert_eq!(plan.name, FALLBACK_COMMAND_NAME);
        assert_eq!(plan.on_path, Some(false));
    }

    #[test]
    fn a_protected_shared_directory_falls_back_to_the_users_own() {
        let machine = Machine::new();
        std::fs::set_permissions(&machine.shared, std::fs::Permissions::from_mode(0o555)).unwrap();
        let plan = machine.plan(&[&machine.shared]).unwrap();
        assert_eq!(plan.directory, machine.personal);
        assert_eq!(plan.on_path, Some(false));
        install(&plan).unwrap();
        assert!(machine.personal.join(COMMAND_NAME).exists());
    }

    #[test]
    fn the_path_is_read_from_between_shell_startup_noise() {
        let read = |output: String| read_marked_path(output.as_bytes());
        let marker = PATH_MARKER;
        assert_eq!(
            read(format!("motd: /x\n{marker}\n/a:/b c\n{marker}\nbye")),
            Some(vec!["/a".into(), "/b c".into()])
        );
        assert_eq!(read("no marker".into()), None);
        assert_eq!(read(format!("{marker}\n/a\n")), None);
    }

    /// A stand-in for the user's shell, run as `shell -l -i -c <command>`.
    fn shell(machine: &Machine, script: &str) -> PathBuf {
        let path = machine.root.join("shell");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_background_process_holding_the_output_does_not_delay_the_path() {
        let machine = Machine::new();
        let shell = shell(&machine, "sleep 8 &\nPATH=/a:/b\neval \"$4\"");
        let started = Instant::now();
        assert_eq!(
            login_shell_path(&shell, Duration::from_secs(20)),
            Some(vec!["/a".into(), "/b".into()])
        );
        assert!(started.elapsed() < Duration::from_secs(7));
    }

    #[test]
    fn a_stuck_startup_file_is_stopped_with_everything_it_started() {
        let machine = Machine::new();
        let started = machine.root.join("pid");
        let shell = shell(
            &machine,
            &format!("sleep 60 &\necho $! > '{}'\nwait", started.display()),
        );
        assert_eq!(login_shell_path(&shell, Duration::from_secs(2)), None);
        let pid: libc::pid_t = std::fs::read_to_string(started)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: signal 0 only checks whether the process exists.
        let alive = || unsafe { libc::kill(pid, 0) == 0 };
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive());
    }

    #[test]
    fn a_shell_that_rejects_the_flags_leaves_the_path_unknown() {
        let machine = Machine::new();
        let shell = shell(&machine, "exit 1");
        assert_eq!(login_shell_path(&shell, Duration::from_secs(20)), None);
    }
}
