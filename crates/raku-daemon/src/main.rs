use std::io::Write as _;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use raku_protocol::{DAEMON_TOKEN_ENV, DaemonReady, PROTOCOL_VERSION};

/// macOS's `OPEN_MAX`. It rejects a higher soft limit even when the hard limit
/// is unlimited.
const OPEN_MAX: libc::rlim_t = 10_240;

fn main() -> anyhow::Result<()> {
    run_daemon(std::env::args().skip(1))
}

fn run_daemon(args: impl IntoIterator<Item = String>) -> anyhow::Result<()> {
    let arguments = Arguments::parse(args)?;
    if let Err(error) = raise_open_file_limit() {
        eprintln!("could not raise the open file limit: {error}");
    }
    let token =
        std::env::var(DAEMON_TOKEN_ENV).context("Raku daemon authentication token is missing")?;
    // The bearer capability belongs only to this server process. Remove it
    // before any provider or workspace subprocess can inherit the daemon's
    // environment.
    unsafe { std::env::remove_var(DAEMON_TOKEN_ENV) };
    let listener = TcpListener::bind(&arguments.bind)
        .with_context(|| format!("could not bind Raku daemon to {}", arguments.bind))?;
    let address = listener.local_addr()?;
    ensure_bind_allowed(address)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    if let Some(parent_pid) = arguments.parent_pid {
        let monitor_shutdown = shutdown.clone();
        std::thread::Builder::new()
            .name("raku-daemon-parent".into())
            .spawn(move || {
                while !monitor_shutdown.load(Ordering::Acquire) {
                    if !process_is_alive(parent_pid) {
                        monitor_shutdown.store(true, Ordering::Release);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
    }

    let task_path = raku_core::persistence::StateStore::default_path();
    let mut legacy_settings = Vec::new();
    if cfg!(debug_assertions) {
        legacy_settings.push(raku_core::DaemonSettings::legacy_path());
    }
    legacy_settings.push(task_path.with_file_name("settings.json"));
    let settings = raku_core::DaemonSettingsStore::open_with_legacy(
        raku_core::DaemonSettings::default_path(),
        legacy_settings,
    )
    .context("could not load daemon settings")?;
    let task_store = raku_core::persistence::StateStore::daemon(task_path);
    let backend = Arc::new(raku_core::daemon::RakuBackend::new(settings, task_store)?);
    let ready = DaemonReady {
        address: address.to_string(),
        protocol_version: PROTOCOL_VERSION,
        pid: std::process::id(),
    };
    println!("{}", serde_json::to_string(&ready)?);
    std::io::stdout().flush()?;
    raku_core::serve(
        listener,
        token,
        backend,
        shutdown,
        raku_core::ServerOptions {
            allow_shutdown: arguments.parent_pid.is_some(),
        },
    )
}

fn ensure_bind_allowed(address: SocketAddr) -> anyhow::Result<()> {
    if address.ip().is_loopback() {
        return Ok(());
    }
    bail!("refusing non-loopback daemon bind {address}")
}

struct Arguments {
    bind: String,
    parent_pid: Option<u32>,
}

impl Arguments {
    fn parse(arguments: impl IntoIterator<Item = String>) -> anyhow::Result<Self> {
        let mut bind = "127.0.0.1:0".to_owned();
        let mut parent_pid = None;
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.as_str() {
                "--bind" => {
                    bind = arguments
                        .next()
                        .ok_or_else(|| anyhow!("--bind requires an address"))?;
                }
                "--parent-pid" => {
                    parent_pid = Some(
                        arguments
                            .next()
                            .ok_or_else(|| anyhow!("--parent-pid requires a process id"))?
                            .parse()
                            .context("--parent-pid is not a valid process id")?,
                    );
                }
                "--help" | "-h" => {
                    println!(
                        "usage: {} [--bind ADDRESS] [--parent-pid PID]",
                        env!("CARGO_BIN_NAME")
                    );
                    std::process::exit(0);
                }
                unknown => bail!("unknown argument {unknown:?}"),
            }
        }
        Ok(Self { bind, parent_pid })
    }
}

/// Raises the soft open file limit. Apps opened from Finder start with 256,
/// and every provider process takes several for its pipes and MCP listener.
fn raise_open_file_limit() -> std::io::Result<()> {
    let mut limit = open_file_limit()?;
    let target = limit.rlim_max.min(OPEN_MAX);
    if limit.rlim_cur >= target {
        return Ok(());
    }
    limit.rlim_cur = target;
    // SAFETY: `limit` is a valid `rlimit`.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn open_file_limit() -> std::io::Result<libc::rlimit> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(limit)
}

fn process_is_alive(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as i32, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Puts the test process's own limit back, even when an assertion fails.
    struct RestoreOpenFileLimit(libc::rlimit);

    impl Drop for RestoreOpenFileLimit {
        fn drop(&mut self) {
            // macOS reports an unlimited soft limit but does not accept one.
            self.0.rlim_cur = self.0.rlim_cur.min(OPEN_MAX);
            // SAFETY: the limit is a valid `rlimit`.
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &self.0) };
        }
    }

    #[test]
    fn open_file_limit_is_raised_from_the_finder_default() {
        let original = open_file_limit().unwrap();
        let _restore = RestoreOpenFileLimit(original);
        let mut limit = original;
        limit.rlim_cur = limit.rlim_max.min(256);
        // SAFETY: `limit` is a valid `rlimit`.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
        raise_open_file_limit().unwrap();
        assert_eq!(
            open_file_limit().unwrap().rlim_cur,
            limit.rlim_max.min(OPEN_MAX)
        );
    }

    #[test]
    fn non_loopback_listener_is_rejected() {
        assert!(ensure_bind_allowed("127.0.0.1:3000".parse().unwrap()).is_ok());
        assert!(ensure_bind_allowed("[::1]:3000".parse().unwrap()).is_ok());
        assert!(ensure_bind_allowed("0.0.0.0:3000".parse().unwrap()).is_err());
        assert!(ensure_bind_allowed("[::]:3000".parse().unwrap()).is_err());
    }
}
