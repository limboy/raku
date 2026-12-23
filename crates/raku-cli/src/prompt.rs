//! Combines the prompt argument with piped text.

use std::io::Read;
use std::sync::mpsc;
use std::time::Duration;

use raku_protocol::cli::MAX_PROMPT_BYTES;

/// How long an extra pipe may stay silent. A script can hand this process an
/// inherited pipe that nobody writes to or closes.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(3);

/// `piped` is `None` when stdin is a terminal.
pub fn assemble(
    argument: Option<&str>,
    piped: Option<impl Read + Send + 'static>,
) -> Result<String, String> {
    assemble_within(argument, piped, FIRST_BYTE_TIMEOUT)
}

fn assemble_within(
    argument: Option<&str>,
    piped: Option<impl Read + Send + 'static>,
    timeout: Duration,
) -> Result<String, String> {
    let argument = argument.map(str::trim).filter(|text| !text.is_empty());
    let piped = match piped {
        Some(piped) => read(piped, argument.is_some().then_some(timeout))?,
        None => None,
    };
    let piped = piped
        .as_deref()
        .map(str::trim_end)
        .filter(|text| !text.trim().is_empty());
    let prompt = match (argument, piped) {
        (Some(argument), Some(piped)) => format!("{argument}\n\n{piped}"),
        (Some(text), None) | (None, Some(text)) => text.to_owned(),
        (None, None) => {
            return Err("no prompt given. Try: raku send \"fix the failing test\"".into());
        }
    };
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(too_long());
    }
    Ok(prompt)
}

fn too_long() -> String {
    format!("the prompt is longer than {} KiB", MAX_PROMPT_BYTES / 1024)
}

/// Reads to the end, or gives up when nothing arrives within `timeout`. Once
/// text starts arriving the writer may take as long as it needs.
fn read(
    mut source: impl Read + Send + 'static,
    timeout: Option<Duration>,
) -> Result<Option<String>, String> {
    let (chunks, received) = mpsc::channel();
    // Left behind on a timeout: a blocked read cannot be interrupted, and the
    // process is about to finish anyway.
    std::thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let chunk = match source.read(&mut buffer) {
                Ok(0) => return,
                Ok(length) => Ok(buffer[..length].to_vec()),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => Err(error),
            };
            let failed = chunk.is_err();
            if chunks.send(chunk).is_err() || failed {
                return;
            }
        }
    });
    let first = match timeout {
        Some(timeout) => match received.recv_timeout(timeout) {
            Ok(chunk) => Some(chunk),
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                eprintln!(
                    "warning: nothing arrived on standard input, so only the prompt is sent. \
                     Add `< /dev/null` to skip the wait."
                );
                return Ok(None);
            }
        },
        None => received.recv().ok(),
    };
    let mut bytes = Vec::new();
    for chunk in first.into_iter().chain(received) {
        bytes.extend(chunk.map_err(|error| format!("could not read standard input: {error}"))?);
        if bytes.len() > MAX_PROMPT_BYTES {
            return Err(too_long());
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "standard input is not UTF-8 text".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn with(argument: Option<&str>, piped: Option<&[u8]>) -> Result<String, String> {
        assemble(argument, piped.map(|bytes| Cursor::new(bytes.to_vec())))
    }

    #[test]
    fn piped_text_follows_the_prompt_or_replaces_a_missing_one() {
        assert_eq!(with(Some("review"), None).unwrap(), "review");
        assert_eq!(
            with(Some("review"), Some(b"+a\n-b\n")).unwrap(),
            "review\n\n+a\n-b"
        );
        assert_eq!(with(None, Some(b"fix it\n")).unwrap(), "fix it");
        // `< /dev/null` and an empty diff add nothing.
        assert_eq!(with(Some("review"), Some(b"")).unwrap(), "review");
        assert_eq!(with(Some("review"), Some(b"\n")).unwrap(), "review");
    }

    #[test]
    fn a_prompt_is_required_and_bounded() {
        assert!(with(None, None).is_err());
        assert!(with(Some("  "), None).is_err());
        assert!(with(None, Some(b" \n")).is_err());
        assert!(with(None, Some(&[0xff, 0xfe])).is_err());
        let limit = vec![b'a'; MAX_PROMPT_BYTES];
        assert!(with(None, Some(&limit)).is_ok());
        assert!(with(Some("x"), Some(&limit)).is_err());
        assert!(with(None, Some(&vec![b'a'; MAX_PROMPT_BYTES + 1])).is_err());
    }

    #[test]
    fn a_silent_pipe_does_not_hold_up_a_prompt() {
        let (reader, _writer) = std::io::pipe().unwrap();
        assert_eq!(
            assemble_within(Some("go"), Some(reader), Duration::from_millis(20)).unwrap(),
            "go"
        );
    }

    #[test]
    fn a_slow_writer_is_read_to_the_end_once_it_starts() {
        use std::io::Write as _;
        let (reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"one ").unwrap();
        let writing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            writer.write_all(b"two").unwrap();
        });
        assert_eq!(
            assemble_within(Some("go"), Some(reader), Duration::from_millis(40)).unwrap(),
            "go\n\none two"
        );
        writing.join().unwrap();
    }
}
