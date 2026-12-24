//! Small, bounded diagnostics, retained even in GUI release builds where
//! stderr is /dev/null.

use std::backtrace::Backtrace;
use std::fmt::Display;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

const MAX_LOG_BYTES: u64 = 256 * 1024;
static LOG_WRITE: Mutex<()> = Mutex::new(());

/// Record every panic in `panic.log`, beside the task database, before the
/// default hook runs.
///
/// A panic under an AppKit callback cannot unwind, so the process aborts and
/// macOS's crash report shows only the abort: the message and the frames that
/// panicked are already gone. The hook runs before unwinding, while both exist.
pub fn install_panic_log(version: &'static str) {
    install_panic_log_at(
        crate::persistence::StateStore::default_path().with_file_name("panic.log"),
        version,
    );
}

fn install_panic_log_at(path: PathBuf, version: &'static str) {
    static PANIC_WRITE: Mutex<()> = Mutex::new(());

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Never create the data directory here: restore recovery and the
        // legacy migration both read its absence as state.
        if path.parent().is_some_and(Path::is_dir) {
            let thread = std::thread::current();
            let record = format!(
                "version={version} time={} thread={}\n{info}\n{}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %z"),
                thread.name().unwrap_or("<unnamed>"),
                Backtrace::force_capture(),
            );
            let _write = PANIC_WRITE.lock();
            let _ = append_record(&path, record);
        }
        previous(info);
    }));
}

/// Call only from the transport/supervisor threads.
pub(crate) fn log_daemon_event(message: impl Display) {
    eprintln!("{message}");
    let _write = LOG_WRITE.lock();
    let path =
        crate::persistence::StateStore::default_path().with_file_name("daemon-connection.log");
    let _ = append_record(&path, message);
}

fn append_record(path: &Path, message: impl Display) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() >= MAX_LOG_BYTES) {
        let previous = path.with_extension("log.1");
        let _ = std::fs::remove_file(&previous);
        std::fs::rename(path, previous)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    writeln!(
        file,
        "{}.{:03} pid={} {message}",
        elapsed.as_secs(),
        elapsed.subsec_millis(),
        std::process::id(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_diagnostics_rotate_instead_of_growing_without_bound() {
        let directory =
            std::env::temp_dir().join(format!("raku-diagnostics-{}", uuid::Uuid::new_v4()));
        let path = directory.join("daemon-connection.log");
        append_record(&path, "read failed: connection reset").unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.contains("read failed: connection reset"));
        std::fs::write(&path, vec![b'x'; MAX_LOG_BYTES as usize]).unwrap();
        append_record(&path, "reconnected to live daemon").unwrap();
        assert_eq!(
            std::fs::metadata(path.with_extension("log.1"))
                .unwrap()
                .len(),
            MAX_LOG_BYTES
        );
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.contains("reconnected to live daemon"));
        assert!(current.len() < 256);
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    const PANIC_LOG_ENV: &str = "RAKU_TEST_PANIC_LOG";

    #[inline(never)]
    fn panicking_frame() {
        panic!("original panic message");
    }

    /// Stands in for an AppKit callback, which aborts instead of unwinding.
    extern "C" fn callback_that_cannot_unwind() {
        panicking_frame();
    }

    #[test]
    #[ignore = "aborts; run by the panic log tests in a child process"]
    fn panic_log_child() {
        let path = std::env::var_os(PANIC_LOG_ENV).expect("run by the panic log tests");
        install_panic_log_at(path.into(), "1.2.3");
        callback_that_cannot_unwind();
    }

    /// The hook is process-wide and the panic aborts, so both need a child.
    fn abort_in_child(path: &Path) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "diagnostics::tests::panic_log_child"])
            .args(["--ignored", "--nocapture"])
            .env(PANIC_LOG_ENV, path)
            .output()
            .unwrap();
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(output.status.signal(), Some(libc::SIGABRT));
        // The default hook still reports to stderr.
        assert!(String::from_utf8_lossy(&output.stderr).contains("original panic message"));
    }

    #[test]
    fn panic_log_keeps_the_original_panic_when_a_callback_aborts() {
        let directory =
            std::env::temp_dir().join(format!("raku-panic-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("panic.log");
        abort_in_child(&path);
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.contains("version=1.2.3"), "{log}");
        assert!(
            log.contains("thread=diagnostics::tests::panic_log_child"),
            "{log}"
        );
        assert!(log.contains("diagnostics.rs:"), "{log}");
        assert!(log.contains("original panic message"), "{log}");
        assert!(log.contains("panicking_frame"), "{log}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn panic_log_never_creates_a_missing_data_directory() {
        let directory =
            std::env::temp_dir().join(format!("raku-panic-log-{}", uuid::Uuid::new_v4()));
        abort_in_child(&directory.join("panic.log"));
        assert!(!directory.exists());
    }
}
