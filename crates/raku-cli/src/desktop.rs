//! Reaches Raku Desktop, starting it when it is not running.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::Shutdown;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use raku_protocol::cli::{CliCommand, CliErrorCode, CliRequest, CliResponse, socket_path};
use raku_protocol::identity::APP_NAME;

use crate::Failure;

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_INTERVAL: Duration = Duration::from_millis(100);
/// Longer than Desktop holds a request while it is still finding providers.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

pub fn request(request: &CliRequest, foreground: bool) -> Result<CliResponse, Failure> {
    let stream = connect(&socket_path(), foreground)?;
    let app = foreground.then(|| running_app(&stream)).flatten();
    let response = exchange(stream, request).map_err(|error| {
        // Never resent from here: Raku may already have acted on it.
        let consequence = match request.command {
            CliCommand::Send { .. } => {
                ". The task may have started, so check Raku before sending it again"
            }
            CliCommand::Open { .. } => "",
        };
        Failure::new(
            CliErrorCode::ConnectionLost,
            format!("{APP_NAME} did not answer ({error}){consequence}"),
        )
    })?;
    // macOS ignores an app in the background that activates itself. The
    // terminal is in front, so a request from here is honored.
    if let Some(app) = app
        && !matches!(response, CliResponse::Error { .. })
        && let Err(failure) = launch(&app, true)
    {
        eprintln!("{}", failure.message);
    }
    Ok(response)
}

/// The bundle of the Raku that answers, which another copy of the app may have
/// started. Opening any other one would launch a second instance.
fn running_app(stream: &UnixStream) -> Option<PathBuf> {
    let mut pid: libc::pid_t = 0;
    let mut length = size_of::<libc::pid_t>() as libc::socklen_t;
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the descriptor is open, and both calls get the size of the
    // buffer they write to.
    let written = unsafe {
        if libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut length,
        ) != 0
        {
            return None;
        }
        libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32)
    };
    let path = path.get(..usize::try_from(written).ok()?)?;
    containing_bundle(Path::new(std::ffi::OsStr::from_bytes(path)))
}

fn connect(socket: &Path, foreground: bool) -> Result<UnixStream, Failure> {
    if let Ok(stream) = UnixStream::connect(socket) {
        return Ok(stream);
    }
    let app = app_bundle()?;
    eprintln!("Starting {APP_NAME}…");
    launch(&app, foreground)?;
    let deadline = Instant::now() + LAUNCH_TIMEOUT;
    loop {
        match UnixStream::connect(socket) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() >= deadline => {
                return Err(Failure::new(
                    CliErrorCode::Unavailable,
                    format!(
                        "{APP_NAME} is not accepting commands ({error}). \
                         If it is open, restart it and try again"
                    ),
                ));
            }
            Err(_) => std::thread::sleep(CONNECT_INTERVAL),
        }
    }
}

/// Launch Services starts the app, so it inherits neither this terminal's
/// environment nor its process group, and Ctrl-C here cannot stop it.
fn launch(app: &Path, foreground: bool) -> Result<(), Failure> {
    let mut command = Command::new("/usr/bin/open");
    if !foreground {
        command.arg("-g");
    }
    command.arg(app);
    if !foreground {
        command.args(["--args", raku_protocol::cli::BACKGROUND_ARGUMENT]);
    }
    let failed = |reason: String| {
        Failure::new(
            CliErrorCode::Unavailable,
            format!("could not open {}: {reason}", app.display()),
        )
    };
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed(error.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(failed(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

fn app_bundle() -> Result<PathBuf, Failure> {
    std::env::current_exe()
        .and_then(|executable| executable.canonicalize())
        .ok()
        .as_deref()
        .and_then(app_bundle_for)
        .ok_or_else(|| {
            Failure::new(
                CliErrorCode::Unavailable,
                format!("could not find {APP_NAME}. Open it and try again"),
            )
        })
}

/// The bundle an executable ships in, or during development the one Cargo's
/// output directory holds.
fn app_bundle_for(executable: &Path) -> Option<PathBuf> {
    containing_bundle(executable).or_else(|| {
        let bundle = executable.parent()?.join(format!("{APP_NAME}.app"));
        bundle.is_dir().then_some(bundle)
    })
}

fn containing_bundle(executable: &Path) -> Option<PathBuf> {
    executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .map(Path::to_owned)
}

fn exchange(mut stream: UnixStream, request: &CliRequest) -> anyhow::Result<CliResponse> {
    // These fail on macOS once the peer has closed, when neither can block.
    let _ = stream.set_write_timeout(Some(RESPONSE_TIMEOUT));
    let _ = stream.set_read_timeout(Some(RESPONSE_TIMEOUT));
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    // A Raku that refuses the request early may close its side before reading
    // all of it. Its answer is still there to read.
    let written = stream.write_all(&line);
    let _ = stream.shutdown(Shutdown::Write);
    let mut response = String::new();
    BufReader::new(stream.take(MAX_RESPONSE_BYTES)).read_line(&mut response)?;
    if response.is_empty() {
        written?;
        anyhow::bail!("the connection closed");
    }
    Ok(serde_json::from_str(&response)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use raku_protocol::cli::VERSION;
    use uuid::Uuid;

    fn open_request() -> CliRequest {
        CliRequest {
            version: VERSION,
            request_id: Uuid::nil(),
            command: CliCommand::Open {
                path: "/work/app".into(),
            },
        }
    }

    #[test]
    fn one_line_goes_out_and_one_comes_back() {
        let (client, server) = UnixStream::pair().unwrap();
        let answering = std::thread::spawn(move || {
            let mut line = String::new();
            BufReader::new(&server).read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<CliRequest>(&line).unwrap(),
                open_request()
            );
            (&server)
                .write_all(b"{\"type\":\"opened\",\"project\":\"app\"}\n")
                .unwrap();
        });
        assert_eq!(
            exchange(client, &open_request()).unwrap(),
            CliResponse::Opened {
                project: "app".into()
            }
        );
        answering.join().unwrap();
    }

    #[test]
    fn a_dropped_connection_is_an_error_and_an_early_refusal_is_not() {
        let (client, server) = UnixStream::pair().unwrap();
        drop(server);
        assert!(exchange(client, &open_request()).is_err());

        let (client, mut server) = UnixStream::pair().unwrap();
        server
            .write_all(b"{\"type\":\"error\",\"code\":\"notReady\",\"message\":\"no\"}\n")
            .unwrap();
        drop(server);
        assert_eq!(
            exchange(client, &open_request()).unwrap(),
            CliResponse::error(CliErrorCode::NotReady, "no")
        );
    }

    #[test]
    fn the_app_is_the_bundle_the_command_ships_in() {
        assert_eq!(
            app_bundle_for(Path::new("/Applications/Raku.app/Contents/MacOS/raku-cli")),
            Some("/Applications/Raku.app".into())
        );
        assert_eq!(app_bundle_for(Path::new("/nowhere/raku-cli")), None);
    }
}
