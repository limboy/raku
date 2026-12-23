//! The socket the command line tool connects to.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use raku_protocol::cli::{
    CliErrorCode, CliRequest, CliRequestHeader, CliResponse, MAX_REQUEST_BYTES, VERSION,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// How often to check whether the instance holding the socket has gone.
const RETRY_INTERVAL: Duration = Duration::from_secs(5);

pub(super) struct Call {
    pub(super) request: CliRequest,
    pub(super) reply: crossbeam_channel::Sender<CliResponse>,
}

/// Listen on a thread of its own. Raku works without the command line tool, so
/// a failure is only logged.
pub(super) fn start(path: PathBuf) -> smol::channel::Receiver<Call> {
    let (calls, received) = smol::channel::unbounded();
    let spawned = std::thread::Builder::new()
        .name("raku-cli-listener".into())
        .spawn(move || {
            let (listener, _lock) = loop {
                match bind(&path) {
                    Ok(Some(bound)) => break bound,
                    // Another instance answers for now. Take over when it quits.
                    Ok(None) => std::thread::sleep(RETRY_INTERVAL),
                    Err(error) => {
                        eprintln!(
                            "raku: the command line tool is unavailable, could not listen on {}: {error}",
                            path.display()
                        );
                        return;
                    }
                }
            };
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(error) => {
                        eprintln!("raku: could not accept a command: {error}");
                        // Out of descriptors, most likely. Do not spin on it.
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                };
                let calls = calls.clone();
                let _ = std::thread::Builder::new()
                    .name("raku-cli-request".into())
                    .spawn(move || serve(stream, &calls));
            }
        });
    if let Err(error) = spawned {
        eprintln!("raku: the command line tool is unavailable: {error}");
    }
    received
}

/// Take over the socket at `path`, or return `None` while another instance
/// holds it.
///
/// The lock decides ownership, because a socket file outlives its process and
/// says nothing about whether anyone is listening. The system releases the
/// lock however the process ends. The socket itself is left behind on exit, so
/// an instance that is quitting cannot delete its successor's.
fn bind(path: &Path) -> io::Result<Option<(UnixListener, File)>> {
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    // `serve` checks the peer as well, which covers the moment before this.
    std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
    Ok(Some((listener, lock)))
}

fn serve(mut stream: UnixStream, calls: &smol::channel::Sender<Call>) {
    if !peer_is_this_user(&stream) {
        return;
    }
    let response = match read_request(&mut stream) {
        // Connected and left without asking for anything.
        Ok(None) => return,
        Ok(Some(request)) => {
            let (reply, answered) = crossbeam_channel::bounded(1);
            if calls.send_blocking(Call { request, reply }).is_err() {
                return;
            }
            answered.recv_timeout(RESPONSE_TIMEOUT).unwrap_or_else(|_| {
                CliResponse::error(
                    CliErrorCode::NotReady,
                    "Raku took too long to respond. Check whether the task started",
                )
            })
        }
        Err(response) => response,
    };
    let Ok(mut line) = serde_json::to_vec(&response) else {
        return;
    };
    line.push(b'\n');
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.write_all(&line);
}

fn peer_is_this_user(stream: &UnixStream) -> bool {
    let (mut user, mut group) = (0, 0);
    // SAFETY: the descriptor is open for the length of the call, and both
    // pointers are valid for writes.
    unsafe {
        libc::getpeereid(stream.as_raw_fd(), &mut user, &mut group) == 0 && user == libc::geteuid()
    }
}

/// `Ok(None)` when the peer closed without sending anything.
fn read_request(stream: &mut UnixStream) -> Result<Option<CliRequest>, CliResponse> {
    let invalid = |message: String| CliResponse::error(CliErrorCode::InvalidRequest, message);
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut request = Vec::new();
    let mut buffer = [0; 16 * 1024];
    let end = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(invalid("the request did not arrive in time".into()));
        }
        // Fails on macOS once the peer has closed, when reads no longer block.
        let _ = stream.set_read_timeout(Some(remaining));
        let length = match stream.read(&mut buffer) {
            Ok(length) => length,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(invalid(format!("could not read the request: {error}"))),
        };
        if length == 0 {
            if request.is_empty() {
                return Ok(None);
            }
            return Err(invalid("the request is incomplete".into()));
        }
        let start = request.len();
        request.extend_from_slice(&buffer[..length]);
        if let Some(newline) = request[start..].iter().position(|byte| *byte == b'\n') {
            break start + newline;
        }
        if request.len() > MAX_REQUEST_BYTES {
            return Err(invalid("the request is too large".into()));
        }
    };
    parse_request(&request[..end]).map(Some)
}

fn parse_request(line: &[u8]) -> Result<CliRequest, CliResponse> {
    let invalid = |error: serde_json::Error| {
        CliResponse::error(
            CliErrorCode::InvalidRequest,
            format!("the request is not valid: {error}"),
        )
    };
    let header: CliRequestHeader = serde_json::from_slice(line).map_err(invalid)?;
    if header.version != VERSION {
        return Err(CliResponse::error(
            CliErrorCode::UnsupportedVersion,
            "this command and the running Raku are different versions. Restart Raku and try again",
        ));
    }
    serde_json::from_slice(line).map_err(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use raku_protocol::cli::CliCommand;
    use std::io::{BufRead as _, BufReader};
    use uuid::Uuid;

    struct Directory(PathBuf);

    impl Directory {
        fn new() -> Self {
            // Short, because socket paths are limited to 104 bytes.
            let id = Uuid::new_v4().simple().to_string();
            let path = PathBuf::from("/tmp").join(format!("raku-{}", &id[..12]));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("cli.sock")
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn open_request() -> CliRequest {
        CliRequest {
            version: VERSION,
            request_id: Uuid::new_v4(),
            command: CliCommand::Open {
                path: "/work/app".into(),
            },
        }
    }

    fn response(stream: UnixStream) -> CliResponse {
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn error_code(response: CliResponse) -> CliErrorCode {
        match response {
            CliResponse::Error { code, .. } => code,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn one_instance_owns_the_socket_until_it_goes() {
        let directory = Directory::new();
        let path = directory.socket();
        let first = bind(&path).unwrap().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(bind(&path).unwrap().is_none());
        assert!(UnixStream::connect(&path).is_ok());

        // Its socket file stays behind, as after a crash, and is replaced.
        drop(first);
        assert!(path.exists());
        assert!(UnixStream::connect(&path).is_err());
        let _second = bind(&path).unwrap().unwrap();
        assert!(UnixStream::connect(&path).is_ok());
    }

    #[test]
    fn requests_reach_the_app_and_its_answer_returns() {
        let directory = Directory::new();
        let calls = start(directory.socket());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match UnixStream::connect(directory.socket()) {
                Ok(stream) => break stream,
                Err(error) => {
                    assert!(Instant::now() < deadline, "{error}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        let request = open_request();
        let mut line = serde_json::to_vec(&request).unwrap();
        line.push(b'\n');
        // Split, to show the request is reassembled.
        stream.write_all(&line[..10]).unwrap();
        stream.write_all(&line[10..]).unwrap();
        let call = calls.recv_blocking().unwrap();
        assert_eq!(call.request, request);
        let opened = CliResponse::Opened {
            project: "app".into(),
        };
        call.reply.send(opened.clone()).unwrap();
        assert_eq!(response(stream), opened);
    }

    #[test]
    fn bad_requests_are_refused_without_reaching_the_app() {
        let refuse = |request: Vec<u8>| {
            let (mut client, server) = UnixStream::pair().unwrap();
            let (calls, received) = smol::channel::unbounded();
            let serving = std::thread::spawn(move || serve(server, &calls));
            let _ = client.write_all(&request);
            let _ = client.shutdown(std::net::Shutdown::Write);
            let code = error_code(response(client));
            serving.join().unwrap();
            assert!(received.try_recv().is_err());
            code
        };
        assert_eq!(refuse(b"nope\n".to_vec()), CliErrorCode::InvalidRequest);
        assert_eq!(
            refuse(br#"{"version":1"#.to_vec()),
            CliErrorCode::InvalidRequest
        );
        assert_eq!(
            refuse(b"{\"version\":999,\"command\":{\"type\":\"future\"}}\n".to_vec()),
            CliErrorCode::UnsupportedVersion
        );
        assert_eq!(
            refuse(vec![b'x'; MAX_REQUEST_BYTES + 64 * 1024]),
            CliErrorCode::InvalidRequest
        );
    }

    #[test]
    fn a_connection_that_asks_nothing_is_ignored() {
        let (client, server) = UnixStream::pair().unwrap();
        drop(client);
        let (calls, received) = smol::channel::unbounded();
        serve(server, &calls);
        assert!(received.try_recv().is_err());
    }
}
