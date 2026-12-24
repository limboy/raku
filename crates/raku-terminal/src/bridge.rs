//! Headless PTY tee, bounded ring buffer, and background inspection helpers
//! for `terminal_read` (and Phase 4 OSC 133 / shell-integration tracking).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::event_loop::{EventLoopSender, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point as TerminalPoint};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::LineLength;
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use alacritty_terminal::vte::{self, Params, Perform};
use parking_lot::{Mutex, RwLock};
use regex::Regex;
use smol::channel::TrySendError;

pub const TERMINAL_DELTA_RING_BYTES: usize = 256 * 1024;
const TERMINAL_DELTA_RING_HIGH_WATER: usize = TERMINAL_DELTA_RING_BYTES + 16 * 1024;
const TERMINAL_DELTA_NEWLINE_SCAN_LIMIT: usize = 4096;
pub const TERMINAL_READ_DEFAULT_MAX_CHARS: usize = 16 * 1024;
pub const TERMINAL_READ_MAX_CHARS: usize = 32 * 1024;
pub const TERMINAL_FAILED_COMMAND_MAX_CHARS: usize = TERMINAL_READ_MAX_CHARS;
pub const TERMINAL_SCROLLBACK_DEFAULT_LINES: usize = 200;
pub const TERMINAL_SCROLLBACK_MAX_LINES: usize = 2000;
pub const TERMINAL_WAIT_DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const TERMINAL_WAIT_MAX_TIMEOUT_MS: u64 = 30_000;
pub const TERMINAL_RUN_DEFAULT_WAIT_MS: u64 = 5_000;
pub const USER_INPUT_ACTIVE_COOLDOWN: Duration = Duration::from_secs(2);
const TERMINAL_WAIT_TAIL_CHARS: usize = 4 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandState {
    Unknown,
    Prompt,
    Running {
        seq: u64,
        started_at: Instant,
        command_line: Option<String>,
    },
}

impl CommandState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Prompt => "prompt",
            Self::Running { .. } => "running",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalReadMode {
    Screen,
    Scrollback,
    Delta,
}

#[derive(Clone, Debug)]
pub struct TerminalReadResult {
    pub mode: TerminalReadMode,
    pub text: String,
    pub cursor: u64,
    pub truncated: bool,
    pub alt_screen: bool,
    pub command_state: CommandState,
    pub last_exit_code: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct TerminalStatusSnapshot {
    pub cwd: PathBuf,
    pub fg_process: Option<String>,
    pub alt_screen: bool,
    pub bracketed_paste: bool,
    pub command_state: CommandState,
    pub last_exit_code: Option<i32>,
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub grid_size: (usize, usize),
    pub output_seq: u64,
}

#[derive(Clone, Debug)]
pub enum TerminalWaitCondition {
    CommandFinish,
    Pattern(Regex),
    Idle(Duration),
}

#[derive(Clone, Debug)]
pub struct TerminalWaitResult {
    pub matched: bool,
    pub timed_out: bool,
    pub cursor: u64,
    pub command_state: CommandState,
    pub last_exit_code: Option<i32>,
    pub tail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedCommandSnapshot {
    pub cwd: PathBuf,
    pub exit_code: i32,
    pub command_line: Option<String>,
    pub output: String,
}

#[derive(Clone, Debug)]
pub struct TerminalRunResult {
    pub command_seq: u64,
    pub settled: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cursor: u64,
    pub tail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalWriteError {
    Exited,
    AltScreenActive,
    AwaitingSecretInput,
    UserInputActive,
    CommandInProgress,
    Io(String),
}

impl TerminalWriteError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Exited => "cancelled",
            Self::AltScreenActive => "alt_screen_active",
            Self::AwaitingSecretInput => "awaiting_secret_input",
            Self::UserInputActive => "user_input_active",
            Self::CommandInProgress => "command_in_progress",
            Self::Io(_) => "action_failed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Exited => "Terminal process has exited".into(),
            Self::AltScreenActive => {
                "run_command refused: full-screen alternate buffer is active".into()
            }
            Self::AwaitingSecretInput => {
                "Terminal appears to be awaiting secret/password input".into()
            }
            Self::UserInputActive => "User typed into terminal within the last 2 seconds".into(),
            Self::CommandInProgress => {
                "run_command refused: a foreground command is already running".into()
            }
            Self::Io(msg) => msg.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalSignal {
    Int,
    Term,
    Eof,
}

/// Ties a cursor to a buffer position from the point where a rewrite made the
/// two diverge. Later cursors advance linearly from here.
#[derive(Clone, Copy)]
struct SeqAnchor {
    seq: u64,
    pos: u64,
}

pub(crate) struct DeltaRingState {
    /// Bytes ever appended. Cursors are values of this counter, so rewriting a
    /// line must never lower it: a reader holding a higher cursor would miss
    /// whatever replaced the erased text.
    written_seq: u64,
    /// Bytes trimmed from the front of `buf`: the position of `buf[0]`.
    base_pos: u64,
    /// Ascending in both fields; see [`Self::buf_index_for_seq`].
    seq_anchors: VecDeque<SeqAnchor>,
    buf: VecDeque<u8>,
    pending_cr: bool,
    /// Byte index in `buf` where the current visual row begins, and how many
    /// characters it holds. Rows follow terminal column wrapping, so `\r` /
    /// `CSI 2K` (such as zsh `PROMPT_SP` after partial-line output) only clears
    /// the wrapped continuation row rather than earlier wrapped text.
    active_row_start: usize,
    active_row_chars: usize,
    last_output_at: Instant,
    has_shell_integration: bool,
    command_state: CommandState,
    last_exit_code: Option<i32>,
    command_seq: u64,
    finished_command_seq: u64,
    prompt_line_start: usize,
    command_output_start: usize,
    last_failed_command: Option<FailedCommandSnapshot>,
    failed_command_dirty: bool,
    waiters: Vec<smol::channel::Sender<()>>,
}

impl DeltaRingState {
    fn new() -> Self {
        Self {
            written_seq: 0,
            base_pos: 0,
            seq_anchors: VecDeque::from([SeqAnchor { seq: 0, pos: 0 }]),
            buf: VecDeque::new(),
            pending_cr: false,
            active_row_start: 0,
            active_row_chars: 0,
            last_output_at: Instant::now(),
            has_shell_integration: false,
            command_state: CommandState::Unknown,
            last_exit_code: None,
            command_seq: 0,
            finished_command_seq: 0,
            prompt_line_start: 0,
            command_output_start: 0,
            last_failed_command: None,
            failed_command_dirty: false,
            waiters: Vec::new(),
        }
    }

    fn copy_range_to_string(&self, start: usize) -> String {
        let start = align_to_char_boundary(&self.buf, start);
        if start >= self.buf.len() {
            return String::new();
        }
        let mut out = Vec::with_capacity(self.buf.len() - start);
        let (front, back) = self.buf.as_slices();
        if start < front.len() {
            out.extend_from_slice(&front[start..]);
            out.extend_from_slice(back);
        } else {
            let back_start = start - front.len();
            out.extend_from_slice(&back[back_start..]);
        }
        String::from_utf8(out)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    }

    fn slice_from_buf_index(&self, start: usize, max_chars: usize) -> String {
        let text = self.copy_range_to_string(start);
        format_bounded_tail_with_flag(&text, max_chars).0
    }

    fn slice_from_seq(&self, seq: u64, max_chars: usize) -> String {
        self.slice_from_buf_index(self.buf_index_for_seq(seq).unwrap_or(0), max_chars)
    }

    fn extract_command_line_since(&self, start_idx: usize) -> Option<String> {
        let raw = self.slice_from_buf_index(start_idx, 512);
        let line = raw.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
        Some(line.to_owned())
    }

    fn output_seq(&self) -> u64 {
        self.written_seq
    }

    /// Index in `buf` of the first byte a reader at `seq` has not seen, or
    /// `None` when that byte was trimmed. Text rewritten since the cursor was
    /// issued counts as unseen, so the cursor resolves to where it was erased.
    fn buf_index_for_seq(&self, seq: u64) -> Option<usize> {
        let next = self.seq_anchors.partition_point(|anchor| anchor.seq <= seq);
        // A cursor older than every anchor had its own replaced by a rewrite,
        // so it resolves to that rewrite.
        let linear = next.checked_sub(1).map(|index| {
            let anchor = self.seq_anchors[index];
            anchor.pos + (seq - anchor.seq)
        });
        let rewritten = self.seq_anchors.get(next).map(|anchor| anchor.pos);
        let pos = linear.into_iter().chain(rewritten).min()?;
        let index = pos.checked_sub(self.base_pos)? as usize;
        Some(index.min(self.buf.len()))
    }

    fn erase_from(&mut self, start: usize) {
        if start >= self.buf.len() {
            return;
        }
        self.buf.truncate(start);
        self.prompt_line_start = self.prompt_line_start.min(start);
        self.command_output_start = self.command_output_start.min(start);
        let pos = self.base_pos + start as u64;
        while self.seq_anchors.back().is_some_and(|last| last.pos >= pos) {
            self.seq_anchors.pop_back();
        }
        self.seq_anchors.push_back(SeqAnchor {
            seq: self.written_seq,
            pos,
        });
    }

    fn erase_active_row(&mut self) {
        self.erase_from(self.active_row_start);
        self.active_row_chars = 0;
    }

    fn trim_to_cap(&mut self) {
        if self.buf.len() <= TERMINAL_DELTA_RING_BYTES {
            return;
        }
        let excess = self.buf.len() - TERMINAL_DELTA_RING_BYTES;
        let mut drop_bytes = align_to_char_boundary(&self.buf, excess);
        let scan_end = (drop_bytes + TERMINAL_DELTA_NEWLINE_SCAN_LIMIT).min(self.buf.len());
        for idx in drop_bytes..scan_end {
            if self.buf[idx] == b'\n' {
                drop_bytes = idx + 1;
                break;
            }
        }
        self.buf.drain(..drop_bytes);
        self.base_pos += drop_bytes as u64;
        while self
            .seq_anchors
            .get(1)
            .is_some_and(|next| next.pos < self.base_pos)
        {
            self.seq_anchors.pop_front();
        }
        self.active_row_start = self.active_row_start.saturating_sub(drop_bytes);
        self.prompt_line_start = self.prompt_line_start.saturating_sub(drop_bytes);
        self.command_output_start = self.command_output_start.saturating_sub(drop_bytes);
    }

    fn push_char(&mut self, ch: char, cols: usize) {
        if self.pending_cr {
            self.erase_active_row();
            self.pending_cr = false;
        }
        if cols > 0 && self.active_row_chars >= cols {
            self.active_row_start = self.buf.len();
            self.active_row_chars = 0;
        }
        self.active_row_chars += 1;
        let mut encoded = [0u8; 4];
        let bytes = ch.encode_utf8(&mut encoded).as_bytes();
        self.buf.extend(bytes);
        self.written_seq += bytes.len() as u64;
        if self.buf.len() > TERMINAL_DELTA_RING_HIGH_WATER {
            self.trim_to_cap();
        }
    }

    fn push_newline(&mut self) {
        self.pending_cr = false;
        self.buf.push_back(b'\n');
        self.written_seq += 1;
        if self.buf.len() > TERMINAL_DELTA_RING_HIGH_WATER {
            self.trim_to_cap();
        }
        self.active_row_start = self.buf.len();
        self.active_row_chars = 0;
    }

    fn backspace(&mut self) {
        if self.pending_cr {
            self.erase_active_row();
            self.pending_cr = false;
            return;
        }
        let mut start = self.buf.len();
        while start > self.active_row_start {
            start -= 1;
            if is_utf8_char_boundary_byte(self.buf[start]) {
                break;
            }
        }
        self.erase_from(start);
        self.active_row_chars = self.active_row_chars.saturating_sub(1);
    }

    fn clear_in_line(&mut self, mode: u16) {
        if mode == 2 || self.pending_cr {
            self.erase_active_row();
            self.pending_cr = false;
        }
    }

    fn notify_waiters(&mut self) {
        self.waiters.retain(|tx| match tx.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => true,
            Err(TrySendError::Closed(())) => false,
        });
    }

    fn register_waiter(&mut self) -> smol::channel::Receiver<()> {
        let (tx, rx) = smol::channel::bounded(1);
        self.waiters.push(tx);
        rx
    }

    fn tail(&self, max_chars: usize) -> String {
        let text = self.copy_range_to_string(0);
        format_bounded_tail_with_flag(&text, max_chars).0
    }
}

fn is_utf8_char_boundary_byte(b: u8) -> bool {
    (b as i8) >= -0x40
}

fn align_to_char_boundary(buf: &VecDeque<u8>, mut idx: usize) -> usize {
    idx = idx.min(buf.len());
    while idx < buf.len() && !is_utf8_char_boundary_byte(buf[idx]) {
        idx += 1;
    }
    idx
}

pub(crate) struct TeeShared {
    alt_screen: AtomicBool,
    bracketed_paste: AtomicBool,
    master_fd: RwLock<Option<File>>,
    shell_pid: Mutex<Option<libc::pid_t>>,
    last_user_input_at: Mutex<Option<Instant>>,
    live_cwd: Mutex<PathBuf>,
    cached_fg_process: Mutex<Option<String>>,
    grid_size: Mutex<(usize, usize)>,
    exit_status: Mutex<(bool, Option<i32>)>,
    delta: Mutex<DeltaRingState>,
    wake_hook: Mutex<Option<smol::channel::Sender<()>>>,
}

impl TeeShared {
    pub(crate) fn new(initial_cwd: PathBuf, grid_size: (usize, usize)) -> Arc<Self> {
        Arc::new(Self {
            alt_screen: AtomicBool::new(false),
            bracketed_paste: AtomicBool::new(false),
            master_fd: RwLock::new(None),
            shell_pid: Mutex::new(None),
            last_user_input_at: Mutex::new(None),
            live_cwd: Mutex::new(initial_cwd),
            cached_fg_process: Mutex::new(None),
            grid_size: Mutex::new(grid_size),
            exit_status: Mutex::new((false, None)),
            delta: Mutex::new(DeltaRingState::new()),
            wake_hook: Mutex::new(None),
        })
    }

    pub(crate) fn set_wake_hook(&self, wake: smol::channel::Sender<()>) {
        *self.wake_hook.lock() = Some(wake);
    }

    pub(crate) fn set_shell_pid(&self, pid: libc::pid_t) {
        if pid > 0 {
            *self.shell_pid.lock() = Some(pid);
        }
    }

    pub(crate) fn record_user_input(&self) {
        *self.last_user_input_at.lock() = Some(Instant::now());
    }

    pub(crate) fn is_user_input_active(&self) -> bool {
        self.last_user_input_at
            .lock()
            .is_some_and(|at| at.elapsed() < USER_INPUT_ACTIVE_COOLDOWN)
    }

    #[cfg(test)]
    pub(crate) fn clear_user_input_cooldown(&self) {
        *self.last_user_input_at.lock() = None;
    }

    pub(crate) fn take_failed_command_update(&self) -> Option<Option<FailedCommandSnapshot>> {
        let mut delta = self.delta.lock();
        if !delta.failed_command_dirty {
            return None;
        }
        delta.failed_command_dirty = false;
        Some(delta.last_failed_command.clone())
    }

    pub(crate) fn clear_failed_command(&self) {
        let mut delta = self.delta.lock();
        delta.last_failed_command = None;
        delta.failed_command_dirty = false;
    }

    pub(crate) fn live_cwd(&self) -> PathBuf {
        self.live_cwd.lock().clone()
    }

    pub(crate) fn set_grid_size(&self, grid_size: (usize, usize)) {
        *self.grid_size.lock() = grid_size;
    }

    pub(crate) fn alt_screen(&self) -> bool {
        self.alt_screen.load(Ordering::Acquire)
    }

    pub(crate) fn output_seq(&self) -> u64 {
        self.delta.lock().output_seq()
    }

    pub(crate) fn command_state(&self) -> CommandState {
        self.delta.lock().command_state.clone()
    }

    pub(crate) fn last_exit_code(&self) -> Option<i32> {
        self.delta.lock().last_exit_code
    }

    pub(crate) fn cached_fg_process(&self) -> Option<String> {
        self.cached_fg_process.lock().clone()
    }

    pub(crate) fn mark_exited(&self, code: Option<i32>) {
        let mut status = self.exit_status.lock();
        status.0 = true;
        if code.is_some() {
            status.1 = code;
        }
        drop(status);
        self.delta.lock().notify_waiters();
    }

    pub(crate) fn mark_child_exit_code(&self, code: Option<i32>) {
        let mut status = self.exit_status.lock();
        if code.is_some() {
            status.1 = code;
        }
    }

    pub(crate) fn feed_bytes(&self, parser: &mut vte::Parser, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let cols = self.grid_size.lock().0;
        let mut performer = TeePerformer {
            shared: self,
            cols,
            delta: None,
            did_activity: false,
            notify_view: false,
        };
        parser.advance(&mut performer, bytes);
        let did_activity = performer.did_activity;
        let notify_view = performer.notify_view;
        if let Some(mut delta) = performer.delta.take() {
            delta.trim_to_cap();
            if did_activity {
                delta.last_output_at = Instant::now();
                delta.notify_waiters();
            }
        } else if did_activity {
            let mut delta = self.delta.lock();
            delta.last_output_at = Instant::now();
            delta.notify_waiters();
        }
        if notify_view && let Some(wake) = self.wake_hook.lock().as_ref() {
            let _ = wake.try_send(());
        }
    }

    fn foreground_pgid(&self) -> Option<libc::pid_t> {
        let guard = self.master_fd.read();
        let file = guard.as_ref()?;
        let pgid = unsafe { libc::tcgetpgrp(file.as_raw_fd()) };
        (pgid > 0).then_some(pgid)
    }

    fn master_termios_lflag(&self) -> Option<libc::tcflag_t> {
        let guard = self.master_fd.read();
        let file = guard.as_ref()?;
        let mut termios: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(file.as_raw_fd(), &mut termios) } == 0 {
            Some(termios.c_lflag)
        } else {
            None
        }
    }

    fn foreground_is_shell(&self) -> bool {
        let Some(pgid) = self.foreground_pgid() else {
            return true;
        };
        let Some(shell_pid) = *self.shell_pid.lock() else {
            return true;
        };
        pgid == shell_pid
    }

    fn is_awaiting_secret_input(&self) -> bool {
        let cmd_state = self.command_state();
        if matches!(cmd_state, CommandState::Prompt) {
            return false;
        }
        let Some(lflag) = self.master_termios_lflag() else {
            return false;
        };
        let fg_is_shell = self.foreground_is_shell();
        classify_secret_prompt(lflag, &cmd_state, fg_is_shell)
    }

    fn foreground_process_name(&self) -> Option<String> {
        let pgid = self.foreground_pgid().unwrap_or(-1);
        let resolved = foreground_process_name_for_pgid(pgid);
        *self.cached_fg_process.lock() = resolved.clone();
        resolved
    }
}

pub fn classify_secret_prompt(
    lflag: libc::tcflag_t,
    command_state: &CommandState,
    fg_is_shell: bool,
) -> bool {
    if matches!(command_state, CommandState::Prompt) {
        return false;
    }
    let echo_off = (lflag & libc::ECHO) == 0;
    let icanon_on = (lflag & libc::ICANON) != 0;
    echo_off && icanon_on && (!fg_is_shell || matches!(command_state, CommandState::Running { .. }))
}

struct TeePerformer<'a> {
    shared: &'a TeeShared,
    cols: usize,
    delta: Option<parking_lot::MutexGuard<'a, DeltaRingState>>,
    did_activity: bool,
    notify_view: bool,
}

impl<'a> TeePerformer<'a> {
    fn delta(&mut self) -> &mut DeltaRingState {
        let shared = self.shared;
        self.delta.get_or_insert_with(|| shared.delta.lock())
    }
}

impl Perform for TeePerformer<'_> {
    fn print(&mut self, c: char) {
        self.did_activity = true;
        if !self.shared.alt_screen.load(Ordering::Acquire) {
            let cols = self.cols;
            self.delta().push_char(c, cols);
        }
    }

    fn execute(&mut self, byte: u8) {
        if self.shared.alt_screen.load(Ordering::Acquire) {
            if matches!(byte, b'\n' | b'\r' | b'\t') {
                self.did_activity = true;
            }
            return;
        }
        match byte {
            b'\n' => {
                self.did_activity = true;
                self.delta().push_newline();
            }
            b'\r' => {
                self.delta().pending_cr = true;
            }
            b'\x08' => {
                self.delta().backspace();
            }
            b'\t' => {
                self.did_activity = true;
                let cols = self.cols;
                self.delta().push_char('\t', cols);
            }
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        // RIS (`ESC c`) resets terminal state including alt-screen and bracketed paste.
        if intermediates.is_empty() && byte == b'c' {
            self.shared.alt_screen.store(false, Ordering::Release);
            self.shared.bracketed_paste.store(false, Ordering::Release);
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], _ignore: bool, action: char) {
        if intermediates == [b'?'] && matches!(action, 'h' | 'l') {
            let enabled = action == 'h';
            for sub in params.iter() {
                match sub.first().copied() {
                    Some(1049 | 1047 | 47) => {
                        self.shared.alt_screen.store(enabled, Ordering::Release);
                    }
                    Some(2004) => {
                        self.shared
                            .bracketed_paste
                            .store(enabled, Ordering::Release);
                    }
                    _ => {}
                }
            }
        } else if intermediates.is_empty()
            && action == 'K'
            && !self.shared.alt_screen.load(Ordering::Acquire)
        {
            let mode = params
                .iter()
                .next()
                .and_then(|sub| sub.first().copied())
                .unwrap_or(0);
            self.delta().clear_in_line(mode);
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        let Some(first) = params.first() else {
            return;
        };
        if *first == b"133" {
            let Some(kind) = params.get(1) else {
                return;
            };
            match *kind {
                b"A" => {
                    let delta = self.delta();
                    delta.has_shell_integration = true;
                    if matches!(delta.command_state, CommandState::Running { .. }) {
                        delta.command_state = CommandState::Prompt;
                        self.did_activity = true;
                    }
                }
                b"B" => {
                    let delta = self.delta();
                    delta.has_shell_integration = true;
                    delta.command_state = CommandState::Prompt;
                    delta.prompt_line_start = delta.buf.len();
                    self.did_activity = true;
                }
                b"C" => {
                    let explicit_cmd = params
                        .get(2)
                        .and_then(|raw| std::str::from_utf8(raw).ok())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let delta = self.delta();
                    delta.has_shell_integration = true;
                    delta.command_seq = delta.command_seq.saturating_add(1);
                    let seq = delta.command_seq;
                    let start_idx = delta.buf.len();
                    delta.command_output_start = start_idx;
                    let command_line = explicit_cmd
                        .or_else(|| delta.extract_command_line_since(delta.prompt_line_start));
                    delta.command_state = CommandState::Running {
                        seq,
                        started_at: Instant::now(),
                        command_line,
                    };
                    if delta.last_failed_command.take().is_some() {
                        delta.failed_command_dirty = true;
                        self.notify_view = true;
                    }
                    self.did_activity = true;
                }
                b"D" => {
                    let exit_code = params
                        .get(2)
                        .and_then(|raw| std::str::from_utf8(raw).ok())
                        .and_then(|s| s.trim().parse::<i32>().ok());
                    let cwd = self.shared.live_cwd();
                    let delta = self.delta();
                    delta.has_shell_integration = true;
                    delta.last_exit_code = exit_code;
                    let finished = delta.command_seq.max(delta.finished_command_seq + 1);
                    delta.finished_command_seq = finished;
                    let cmd_line = match &delta.command_state {
                        CommandState::Running { command_line, .. } => command_line.clone(),
                        _ => None,
                    };
                    let start_idx = delta.command_output_start;
                    delta.command_state = CommandState::Prompt;
                    if let Some(code) = exit_code
                        && code != 0
                    {
                        let output = delta
                            .slice_from_buf_index(start_idx, TERMINAL_FAILED_COMMAND_MAX_CHARS);
                        delta.last_failed_command = Some(FailedCommandSnapshot {
                            cwd,
                            exit_code: code,
                            command_line: cmd_line,
                            output,
                        });
                        delta.failed_command_dirty = true;
                        self.notify_view = true;
                    } else if exit_code == Some(0) && delta.last_failed_command.is_some() {
                        delta.last_failed_command = None;
                        delta.failed_command_dirty = true;
                        self.notify_view = true;
                    }
                    self.did_activity = true;
                }
                _ => {}
            }
        } else if *first == b"7"
            && let Some(raw_url) = params.get(1)
            && let Some(path) = parse_osc7_cwd(raw_url)
        {
            *self.shared.live_cwd.lock() = path;
        }
    }
}

fn parse_osc7_cwd(raw: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    let parsed = url::Url::parse(text).ok()?;
    if !parsed.scheme().eq_ignore_ascii_case("file") {
        return None;
    }
    if let Some(host) = parsed.host_str()
        && !host.is_empty()
        && !host.eq_ignore_ascii_case("localhost")
    {
        if let Some(local) = local_hostname()
            && !host.eq_ignore_ascii_case(&local)
        {
            return None;
        }
    }
    let path = parsed.to_file_path().ok()?;
    path.is_absolute().then_some(path)
}

fn local_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..len])
        .ok()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub(crate) struct TeeReader {
    file: File,
    shared: Arc<TeeShared>,
    parser: vte::Parser,
}

impl Read for TeeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let got = self.file.read(buf)?;
        if got > 0 {
            self.shared.feed_bytes(&mut self.parser, &buf[..got]);
        }
        Ok(got)
    }
}

pub(crate) struct TeePty {
    pty: tty::Pty,
    reader: TeeReader,
    shared: Arc<TeeShared>,
}

impl TeePty {
    pub(crate) fn new(pty: tty::Pty, shared: Arc<TeeShared>) -> io::Result<Self> {
        let read_file = pty.file().try_clone()?;
        let master_clone = pty.file().try_clone()?;
        *shared.master_fd.write() = Some(master_clone);
        shared.set_shell_pid(pty.child().id() as libc::pid_t);
        Ok(Self {
            pty,
            reader: TeeReader {
                file: read_file,
                shared: shared.clone(),
                parser: vte::Parser::new(),
            },
            shared,
        })
    }
}

impl Drop for TeePty {
    fn drop(&mut self) {
        *self.shared.master_fd.write() = None;
    }
}

impl EventedReadWrite for TeePty {
    type Reader = TeeReader;
    type Writer = File;

    unsafe fn register(
        &mut self,
        poll: &Arc<polling::Poller>,
        interest: polling::Event,
        poll_opts: polling::PollMode,
    ) -> io::Result<()> {
        unsafe { self.pty.register(poll, interest, poll_opts) }
    }

    fn reregister(
        &mut self,
        poll: &Arc<polling::Poller>,
        interest: polling::Event,
        poll_opts: polling::PollMode,
    ) -> io::Result<()> {
        self.pty.reregister(poll, interest, poll_opts)
    }

    fn deregister(&mut self, poll: &Arc<polling::Poller>) -> io::Result<()> {
        self.pty.deregister(poll)
    }

    fn reader(&mut self) -> &mut Self::Reader {
        &mut self.reader
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.pty.writer()
    }
}

impl EventedPty for TeePty {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        let event = self.pty.next_child_event();
        if let Some(ChildEvent::Exited(status)) = &event {
            self.shared.mark_exited(status.and_then(|s| s.code()));
        }
        event
    }
}

impl OnResize for TeePty {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.pty.on_resize(window_size);
    }
}

#[derive(Clone)]
pub(crate) enum TerminalInputSink {
    Pty(EventLoopSender),
    #[cfg(test)]
    Test(crossbeam_channel::Sender<Vec<u8>>),
}

/// Thread-safe handle cloned by `HostToolsState` so all read/status/wait work
/// can run on `cx.background_executor()` without holding GPUI borrows.
#[derive(Clone)]
pub struct TerminalReaderHandle {
    pub(crate) term: Arc<FairMutex<Term<super::TerminalEventProxy>>>,
    pub(crate) shared: Arc<TeeShared>,
    pub(crate) sender: TerminalInputSink,
}

impl TerminalReaderHandle {
    fn send_pty_bytes(&self, bytes: Vec<u8>, context: &str) -> Result<(), TerminalWriteError> {
        match &self.sender {
            TerminalInputSink::Pty(sender) => sender
                .send(Msg::Input(bytes.into()))
                .map_err(|err| TerminalWriteError::Io(format!("{context}: {err}"))),
            #[cfg(test)]
            TerminalInputSink::Test(tx) => tx
                .send(bytes)
                .map_err(|err| TerminalWriteError::Io(format!("{context}: {err}"))),
        }
    }

    pub fn live_cwd(&self) -> PathBuf {
        self.shared.live_cwd()
    }

    pub fn is_awaiting_secret_input(&self) -> bool {
        self.shared.is_awaiting_secret_input()
    }

    pub fn is_user_input_active(&self) -> bool {
        self.shared.is_user_input_active()
    }

    fn maybe_mask_tail(&self, tail: String) -> String {
        if self.is_awaiting_secret_input() {
            mask_secret_tail(&tail)
        } else {
            tail
        }
    }

    pub fn check_run_command_guards(&self) -> Result<bool, TerminalWriteError> {
        if self.shared.exit_status.lock().0 {
            return Err(TerminalWriteError::Exited);
        }
        let mode = *self.term.lock().mode();
        let alt_screen = mode.contains(TermMode::ALT_SCREEN) || self.shared.alt_screen();
        if alt_screen {
            return Err(TerminalWriteError::AltScreenActive);
        }
        if self.is_awaiting_secret_input() {
            return Err(TerminalWriteError::AwaitingSecretInput);
        }
        if self.is_user_input_active() {
            return Err(TerminalWriteError::UserInputActive);
        }
        let cmd_state = self.shared.command_state();
        if matches!(cmd_state, CommandState::Running { .. }) {
            return Err(TerminalWriteError::CommandInProgress);
        }
        if !matches!(cmd_state, CommandState::Prompt) && !self.shared.foreground_is_shell() {
            return Err(TerminalWriteError::CommandInProgress);
        }
        Ok(mode.contains(TermMode::BRACKETED_PASTE)
            || self.shared.bracketed_paste.load(Ordering::Acquire))
    }

    pub fn format_command_bytes(command: &str, bracketed_paste: bool) -> Vec<u8> {
        let trimmed = command.trim_end_matches(['\r', '\n']);
        if bracketed_paste && trimmed.contains('\n') {
            let mut sanitized = trimmed.to_owned();
            while sanitized.contains("\x1b[201~") || sanitized.contains("\x1b[200~") {
                sanitized = sanitized.replace("\x1b[201~", "").replace("\x1b[200~", "");
            }
            format!("\x1b[200~{sanitized}\x1b[201~\r").into_bytes()
        } else {
            format!("{trimmed}\r").into_bytes()
        }
    }

    pub async fn run_command(
        &self,
        command: &str,
        wait_ms: u64,
    ) -> Result<TerminalRunResult, TerminalWriteError> {
        let bracketed_paste = self.check_run_command_guards()?;
        let bytes = Self::format_command_bytes(command, bracketed_paste);
        let (prev_finished_seq, prev_cmd_seq, start_output_seq) = {
            let delta = self.shared.delta.lock();
            (
                delta.finished_command_seq,
                delta.command_seq,
                delta.output_seq(),
            )
        };
        let command_seq = prev_cmd_seq.saturating_add(1);
        self.send_pty_bytes(bytes, "Failed to write command to PTY")?;

        if wait_ms == 0 {
            return Ok(TerminalRunResult {
                command_seq,
                settled: false,
                exit_code: None,
                timed_out: false,
                cursor: start_output_seq,
                tail: String::new(),
            });
        }

        let wait_duration = Duration::from_millis(wait_ms.min(TERMINAL_WAIT_MAX_TIMEOUT_MS));
        let deadline = Instant::now() + wait_duration;
        loop {
            enum RunStep {
                Done(TerminalRunResult),
                Wait(smol::channel::Receiver<()>),
            }
            let step = {
                let mut delta = self.shared.delta.lock();
                let (exited, child_code) = *self.shared.exit_status.lock();
                if delta.finished_command_seq > prev_finished_seq {
                    RunStep::Done(TerminalRunResult {
                        command_seq: delta.command_seq.max(command_seq),
                        settled: true,
                        exit_code: delta.last_exit_code,
                        timed_out: false,
                        cursor: delta.output_seq(),
                        tail: delta.slice_from_seq(start_output_seq, TERMINAL_WAIT_TAIL_CHARS),
                    })
                } else if exited {
                    RunStep::Done(TerminalRunResult {
                        command_seq,
                        settled: true,
                        exit_code: child_code,
                        timed_out: false,
                        cursor: delta.output_seq(),
                        tail: delta.slice_from_seq(start_output_seq, TERMINAL_WAIT_TAIL_CHARS),
                    })
                } else if Instant::now() >= deadline {
                    RunStep::Done(TerminalRunResult {
                        command_seq,
                        settled: false,
                        exit_code: None,
                        timed_out: true,
                        cursor: delta.output_seq(),
                        tail: delta.slice_from_seq(start_output_seq, TERMINAL_WAIT_TAIL_CHARS),
                    })
                } else {
                    RunStep::Wait(delta.register_waiter())
                }
            };
            let waiter = match step {
                RunStep::Done(mut result) => {
                    result.tail = self.maybe_mask_tail(result.tail);
                    return Ok(result);
                }
                RunStep::Wait(waiter) => waiter,
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                continue;
            }
            futures_lite::future::or(
                async {
                    let _ = waiter.recv().await;
                },
                async {
                    smol::Timer::after(remaining).await;
                },
            )
            .await;
        }
    }

    pub fn send_keys(
        &self,
        keys: &str,
        bracketed_paste: bool,
    ) -> Result<(u64, bool), TerminalWriteError> {
        if self.shared.exit_status.lock().0 {
            return Err(TerminalWriteError::Exited);
        }
        if self.is_awaiting_secret_input() {
            return Err(TerminalWriteError::AwaitingSecretInput);
        }
        if self.is_user_input_active() {
            return Err(TerminalWriteError::UserInputActive);
        }
        let bytes = if bracketed_paste {
            let mut sanitized = keys.to_owned();
            while sanitized.contains("\x1b[201~") || sanitized.contains("\x1b[200~") {
                sanitized = sanitized.replace("\x1b[201~", "").replace("\x1b[200~", "");
            }
            format!("\x1b[200~{sanitized}\x1b[201~").into_bytes()
        } else {
            encode_send_keys(keys)
        };
        if !bytes.is_empty() {
            self.send_pty_bytes(bytes, "Failed to write keys to PTY")?;
        }
        Ok((self.shared.output_seq(), self.shared.alt_screen()))
    }

    pub fn send_signal(&self, signal: TerminalSignal) -> Result<(), TerminalWriteError> {
        if self.shared.exit_status.lock().0 {
            return Err(TerminalWriteError::Exited);
        }
        if self.is_user_input_active() {
            return Err(TerminalWriteError::UserInputActive);
        }
        match signal {
            TerminalSignal::Int => {
                self.send_pty_bytes(b"\x03".to_vec(), "Failed to send INT to PTY")?;
            }
            TerminalSignal::Eof => {
                self.send_pty_bytes(b"\x04".to_vec(), "Failed to send EOF to PTY")?;
            }
            TerminalSignal::Term => {
                if let Some(fg_pgid) = self.shared.foreground_pgid() {
                    let shell_pid = *self.shared.shell_pid.lock();
                    if shell_pid.is_none_or(|spid| fg_pgid != spid) {
                        unsafe {
                            libc::killpg(fg_pgid, libc::SIGTERM);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn read_bounded(
        &self,
        mode: TerminalReadMode,
        cursor: Option<u64>,
        tail_lines: usize,
        max_chars: usize,
    ) -> TerminalReadResult {
        let max_chars = max_chars.clamp(1, TERMINAL_READ_MAX_CHARS);
        let secret_active = self.is_awaiting_secret_input();
        match mode {
            TerminalReadMode::Screen => {
                let raw = {
                    let term = self.term.lock();
                    copy_visible_screen_from_term(&term)
                };
                let (mut text, truncated) = format_bounded_tail_with_flag(&raw, max_chars);
                if secret_active {
                    text = mask_secret_tail(&text);
                }
                let delta = self.shared.delta.lock();
                TerminalReadResult {
                    mode,
                    text,
                    cursor: delta.output_seq(),
                    truncated,
                    alt_screen: self.shared.alt_screen(),
                    command_state: delta.command_state.clone(),
                    last_exit_code: delta.last_exit_code,
                }
            }
            TerminalReadMode::Scrollback => {
                let tail_lines = tail_lines.clamp(1, TERMINAL_SCROLLBACK_MAX_LINES);
                let (raw, lines_truncated) = {
                    let term = self.term.lock();
                    copy_bounded_tail_with_flag(&term, tail_lines)
                };
                let (mut text, chars_truncated) = format_bounded_tail_with_flag(&raw, max_chars);
                if secret_active {
                    text = mask_secret_tail(&text);
                }
                let delta = self.shared.delta.lock();
                TerminalReadResult {
                    mode,
                    text,
                    cursor: delta.output_seq(),
                    truncated: lines_truncated || chars_truncated,
                    alt_screen: self.shared.alt_screen(),
                    command_state: delta.command_state.clone(),
                    last_exit_code: delta.last_exit_code,
                }
            }
            TerminalReadMode::Delta => {
                let delta = self.shared.delta.lock();
                let next_seq = delta.output_seq();
                let mut truncated = false;
                let start = match cursor {
                    Some(req) => delta.buf_index_for_seq(req).unwrap_or_else(|| {
                        truncated = true;
                        0
                    }),
                    None => 0,
                };
                let slice = delta.copy_range_to_string(start);
                let (mut text, chars_truncated) = truncate_chars_tail(&slice, max_chars);
                if secret_active {
                    text = mask_secret_tail(&text);
                }
                TerminalReadResult {
                    mode,
                    text,
                    cursor: next_seq,
                    truncated: truncated || chars_truncated,
                    alt_screen: self.shared.alt_screen(),
                    command_state: delta.command_state.clone(),
                    last_exit_code: delta.last_exit_code,
                }
            }
        }
    }

    pub fn status_snapshot(&self) -> TerminalStatusSnapshot {
        let fg_process = self.shared.foreground_process_name();
        let mode = *self.term.lock().mode();
        let alt_screen =
            mode.contains(TermMode::ALT_SCREEN) || self.shared.alt_screen.load(Ordering::Acquire);
        let bracketed_paste = mode.contains(TermMode::BRACKETED_PASTE)
            || self.shared.bracketed_paste.load(Ordering::Acquire);
        let (exited, exit_code) = *self.shared.exit_status.lock();
        let grid_size = *self.shared.grid_size.lock();
        let cwd = self.shared.live_cwd();
        let delta = self.shared.delta.lock();
        TerminalStatusSnapshot {
            cwd,
            fg_process,
            alt_screen,
            bracketed_paste,
            command_state: delta.command_state.clone(),
            last_exit_code: delta.last_exit_code,
            exited,
            exit_code,
            grid_size,
            output_seq: delta.output_seq(),
        }
    }

    pub async fn wait_for(
        &self,
        condition: TerminalWaitCondition,
        timeout: Duration,
    ) -> TerminalWaitResult {
        let timeout = timeout.min(Duration::from_millis(TERMINAL_WAIT_MAX_TIMEOUT_MS));
        if matches!(condition, TerminalWaitCondition::CommandFinish) {
            let immediate = {
                let delta = self.shared.delta.lock();
                if matches!(delta.command_state, CommandState::Unknown) {
                    Some(TerminalWaitResult {
                        matched: false,
                        timed_out: false,
                        cursor: delta.output_seq(),
                        command_state: delta.command_state.clone(),
                        last_exit_code: delta.last_exit_code,
                        tail: delta.tail(TERMINAL_WAIT_TAIL_CHARS),
                    })
                } else {
                    None
                }
            };
            if let Some(mut result) = immediate {
                result.tail = self.maybe_mask_tail(result.tail);
                return result;
            }
        }

        let deadline = Instant::now() + timeout;
        loop {
            enum WaitStep {
                Done(TerminalWaitResult),
                Wait(smol::channel::Receiver<()>),
            }
            let step = {
                let mut delta = self.shared.delta.lock();
                let exited = self.shared.exit_status.lock().0;
                let ready = match &condition {
                    TerminalWaitCondition::CommandFinish => {
                        if matches!(
                            delta.command_state,
                            CommandState::Prompt | CommandState::Unknown
                        ) || exited
                        {
                            Some(TerminalWaitResult {
                                matched: !matches!(delta.command_state, CommandState::Unknown)
                                    || delta.last_exit_code.is_some(),
                                timed_out: false,
                                cursor: delta.output_seq(),
                                command_state: delta.command_state.clone(),
                                last_exit_code: delta.last_exit_code,
                                tail: delta.tail(TERMINAL_WAIT_TAIL_CHARS),
                            })
                        } else {
                            None
                        }
                    }
                    TerminalWaitCondition::Pattern(regex) => {
                        let haystack = delta.copy_range_to_string(0);
                        if regex.is_match(&haystack) {
                            Some(TerminalWaitResult {
                                matched: true,
                                timed_out: false,
                                cursor: delta.output_seq(),
                                command_state: delta.command_state.clone(),
                                last_exit_code: delta.last_exit_code,
                                tail: delta.tail(TERMINAL_WAIT_TAIL_CHARS),
                            })
                        } else if exited {
                            Some(TerminalWaitResult {
                                matched: false,
                                timed_out: false,
                                cursor: delta.output_seq(),
                                command_state: delta.command_state.clone(),
                                last_exit_code: delta.last_exit_code,
                                tail: delta.tail(TERMINAL_WAIT_TAIL_CHARS),
                            })
                        } else {
                            None
                        }
                    }
                    TerminalWaitCondition::Idle(idle_duration) => {
                        let elapsed =
                            Instant::now().saturating_duration_since(delta.last_output_at);
                        if elapsed >= *idle_duration || exited {
                            Some(TerminalWaitResult {
                                matched: true,
                                timed_out: false,
                                cursor: delta.output_seq(),
                                command_state: delta.command_state.clone(),
                                last_exit_code: delta.last_exit_code,
                                tail: delta.tail(TERMINAL_WAIT_TAIL_CHARS),
                            })
                        } else {
                            None
                        }
                    }
                };
                if let Some(result) = ready {
                    WaitStep::Done(result)
                } else if Instant::now() >= deadline {
                    WaitStep::Done(TerminalWaitResult {
                        matched: false,
                        timed_out: true,
                        cursor: delta.output_seq(),
                        command_state: delta.command_state.clone(),
                        last_exit_code: delta.last_exit_code,
                        tail: delta.tail(TERMINAL_WAIT_TAIL_CHARS),
                    })
                } else {
                    WaitStep::Wait(delta.register_waiter())
                }
            };
            let waiter = match step {
                WaitStep::Done(mut result) => {
                    result.tail = self.maybe_mask_tail(result.tail);
                    return result;
                }
                WaitStep::Wait(waiter) => waiter,
            };

            let step_timeout = match &condition {
                TerminalWaitCondition::Idle(idle_duration) => {
                    let last = self.shared.delta.lock().last_output_at;
                    let remaining_idle = idle_duration.saturating_sub(last.elapsed());
                    let remaining_total = deadline.saturating_duration_since(Instant::now());
                    remaining_idle.min(remaining_total)
                }
                _ => deadline.saturating_duration_since(Instant::now()),
            };
            if step_timeout.is_zero() {
                continue;
            }
            futures_lite::future::or(
                async {
                    let _ = waiter.recv().await;
                },
                async {
                    smol::Timer::after(step_timeout).await;
                },
            )
            .await;
        }
    }
}

pub(crate) fn copy_visible_screen_from_term<T>(term: &Term<T>) -> String {
    let start = TerminalPoint::new(Line(0), Column(0));
    let end = TerminalPoint::new(term.bottommost_line(), term.last_column());
    term.bounds_to_string(start, end)
}

pub(crate) fn copy_bounded_tail_from_term<T>(term: &Term<T>, max_lines: usize) -> String {
    copy_bounded_tail_with_flag(term, max_lines).0
}

pub(crate) fn copy_bounded_tail_with_flag<T>(term: &Term<T>, max_lines: usize) -> (String, bool) {
    if max_lines == 0 {
        return (String::new(), false);
    }
    let grid = term.grid();
    let top = term.topmost_line();
    let bottom = term.bottommost_line();
    let cursor_line = grid.cursor.point.line;
    let mut end_line = bottom;
    while end_line > top && end_line > cursor_line && grid[end_line].line_length() == Column(0) {
        end_line = end_line - 1;
    }
    let span = (max_lines.saturating_sub(1)).min(i32::MAX as usize) as i32;
    let start_line = Line((end_line.0 - span).max(top.0));
    let start = TerminalPoint::new(start_line, Column(0));
    let end = TerminalPoint::new(end_line, term.last_column());
    (term.bounds_to_string(start, end), start_line > top)
}

pub(crate) fn format_bounded_tail(raw: &str, max_chars: usize) -> String {
    format_bounded_tail_with_flag(raw, max_chars).0
}

pub(crate) fn format_bounded_tail_with_flag(raw: &str, max_chars: usize) -> (String, bool) {
    let trimmed = raw
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned();
    truncate_chars_tail(&trimmed, max_chars)
}

fn truncate_chars_tail(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (text.to_owned(), false);
    }
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return (text.to_owned(), false);
    }
    let cut = text
        .char_indices()
        .nth(char_count - max_chars)
        .map_or(0, |(idx, _)| idx);
    (text[cut..].to_owned(), true)
}

#[cfg(target_os = "macos")]
fn foreground_process_name_for_pgid(pgid: libc::pid_t) -> Option<String> {
    if pgid <= 0 {
        return None;
    }
    if let Some(name) = process_name_for_pid(pgid) {
        return Some(name);
    }
    let mut pids = [0 as libc::pid_t; 32];
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    if count <= 0 {
        return None;
    }
    let len = (count as usize).min(pids.len());
    for &pid in &pids[..len] {
        if pid > 0
            && let Some(name) = process_name_for_pid(pid)
        {
            return Some(name);
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
fn foreground_process_name_for_pgid(_pgid: libc::pid_t) -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn process_name_for_pid(pid: libc::pid_t) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written <= 0 {
        return None;
    }
    let read_cstr = |bytes: &[libc::c_char]| -> Option<String> {
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        if len == 0 {
            return None;
        }
        let raw_bytes: Vec<u8> = bytes[..len].iter().map(|&b| b as u8).collect();
        let text = String::from_utf8_lossy(&raw_bytes).trim().to_owned();
        (!text.is_empty()).then_some(text)
    };
    read_cstr(&info.pbi_name).or_else(|| read_cstr(&info.pbi_comm))
}

pub fn mask_secret_tail(text: &str) -> String {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return "[input hidden]".into();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    if let Some(prompt_idx) = lines.iter().rposition(|line| {
        let l = line.trim();
        l.ends_with(':')
            || l.ends_with('?')
            || l.to_ascii_lowercase().contains("password")
            || l.to_ascii_lowercase().contains("passphrase")
    }) {
        let mut out = lines[..=prompt_idx].join("\n");
        out.push_str("\n[input hidden]");
        return out;
    }
    if lines.len() <= 1 {
        return "[input hidden]".into();
    }
    let mut out = lines[..lines.len() - 1].join("\n");
    out.push_str("\n[input hidden]");
    out
}

fn encode_send_keys(keys: &str) -> Vec<u8> {
    match keys {
        "Enter" | "Return" => b"\r".to_vec(),
        "Tab" => b"\t".to_vec(),
        "Escape" | "Esc" => b"\x1b".to_vec(),
        "Backspace" => b"\x7f".to_vec(),
        "Up" | "ArrowUp" => b"\x1b[A".to_vec(),
        "Down" | "ArrowDown" => b"\x1b[B".to_vec(),
        "Right" | "ArrowRight" => b"\x1b[C".to_vec(),
        "Left" | "ArrowLeft" => b"\x1b[D".to_vec(),
        "Home" => b"\x1b[H".to_vec(),
        "End" => b"\x1b[F".to_vec(),
        "PageUp" => b"\x1b[5~".to_vec(),
        "PageDown" => b"\x1b[6~".to_vec(),
        "Space" => b" ".to_vec(),
        "Ctrl+C" | "C-c" => b"\x03".to_vec(),
        "Ctrl+D" | "C-d" => b"\x04".to_vec(),
        "Ctrl+Z" | "C-z" => b"\x1a".to_vec(),
        other => other.as_bytes().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_ring_utf8_boundaries_backspace_erase_and_bounded_newline_scan() {
        let mut ring = DeltaRingState::new();
        for ch in "hello 🦀中".chars() {
            ring.push_char(ch, 0);
        }
        assert_eq!(ring.copy_range_to_string(0), "hello 🦀中");

        // Backspace removes complete multi-byte scalar cleanly.
        ring.backspace();
        assert_eq!(ring.copy_range_to_string(0), "hello 🦀");
        ring.backspace();
        assert_eq!(ring.copy_range_to_string(0), "hello ");

        // slice_from_seq landing in the middle of a multi-byte char aligns to next scalar.
        ring.push_char('🦀', 0);
        let start_of_crab = ring.output_seq() - 4;
        ring.push_char('Z', 0);
        assert_eq!(ring.slice_from_seq(start_of_crab + 1, 1024), "Z");

        // erase_active_row erases only the current line after last newline.
        ring.push_newline();
        for ch in "temp".chars() {
            ring.push_char(ch, 0);
        }
        ring.erase_active_row();
        assert_eq!(ring.copy_range_to_string(0), "hello 🦀Z\n");
    }

    #[test]
    fn delta_ring_handles_two_megabytes_and_bounded_no_newline_scan() {
        let mut ring = DeltaRingState::new();
        let target_bytes = 2 * 1024 * 1024;
        let line = "abcdefghij1234567890中\n";
        let mut fed = 0usize;
        while fed < target_bytes {
            for ch in line.chars() {
                if ch == '\n' {
                    ring.push_newline();
                } else {
                    ring.push_char(ch, 0);
                }
            }
            fed += line.len();
        }
        ring.trim_to_cap();
        assert!(ring.buf.len() <= TERMINAL_DELTA_RING_BYTES);
        assert!(ring.output_seq() >= target_bytes as u64);
        let text = ring.copy_range_to_string(0);
        assert!(!text.is_empty());

        // Long stream without any '\n' must trim within O(1) bounded scan window.
        let mut single_line = DeltaRingState::new();
        for _ in 0..(TERMINAL_DELTA_RING_BYTES + TERMINAL_DELTA_NEWLINE_SCAN_LIMIT * 4) {
            single_line.push_char('x', 0);
        }
        single_line.trim_to_cap();
        assert_eq!(single_line.buf.len(), TERMINAL_DELTA_RING_BYTES);
    }

    fn feed(ring: &mut DeltaRingState, text: &str, cols: usize) {
        for ch in text.chars() {
            match ch {
                '\n' => ring.push_newline(),
                '\r' => ring.pending_cr = true,
                '\x08' => ring.backspace(),
                _ => ring.push_char(ch, cols),
            }
        }
    }

    fn read_since(ring: &DeltaRingState, cursor: u64) -> Option<String> {
        ring.buf_index_for_seq(cursor)
            .map(|start| ring.copy_range_to_string(start))
    }

    #[test]
    fn delta_cursors_see_text_that_replaced_a_line() {
        // Rewriting the very first line is not a trim.
        let mut ring = DeltaRingState::new();
        feed(&mut ring, "10%", 80);
        let cursor = ring.output_seq();
        feed(&mut ring, "\r20%\r30%", 80);
        assert_eq!(read_since(&ring, 0).as_deref(), Some("30%"));
        assert_eq!(read_since(&ring, cursor).as_deref(), Some("30%"));

        // A rewrite of the same width.
        let mut ring = DeltaRingState::new();
        feed(&mut ring, "start\nProgress 10%", 80);
        let cursor = ring.output_seq();
        assert_eq!(read_since(&ring, cursor).as_deref(), Some(""));
        feed(&mut ring, "\rProgress 20%", 80);
        assert!(ring.output_seq() > cursor);
        assert_eq!(read_since(&ring, cursor).as_deref(), Some("Progress 20%"));

        // A shorter rewrite, then more lines. A cursor taken between them sees
        // only what follows it, and one from before both sees both.
        let first = ring.output_seq();
        feed(&mut ring, "\rDone\n", 80);
        let second = ring.output_seq();
        feed(&mut ring, "error: bad hash\nretry 1\rretry 2", 80);
        assert_eq!(
            read_since(&ring, first).as_deref(),
            Some("Done\nerror: bad hash\nretry 2")
        );
        assert_eq!(
            read_since(&ring, second).as_deref(),
            Some("error: bad hash\nretry 2")
        );
        assert_eq!(read_since(&ring, ring.output_seq()).as_deref(), Some(""));

        // Backspacing over text a reader has seen resends the changed part.
        let cursor = ring.output_seq();
        feed(&mut ring, "\x083", 80);
        assert_eq!(read_since(&ring, cursor).as_deref(), Some("3"));
    }

    #[test]
    fn delta_cursors_survive_trimming_and_long_rewritten_lines() {
        let mut ring = DeltaRingState::new();
        feed(&mut ring, "10%\r20%\n", 80);
        let trimmed = ring.output_seq();
        // Wider than the terminal, so every rewrite leaves a wrapped row behind.
        let status = format!("\r{}", "x".repeat(100));
        for _ in 0..6000 {
            feed(&mut ring, &status, 80);
        }
        feed(&mut ring, "\n", 80);
        ring.trim_to_cap();
        assert_eq!(read_since(&ring, trimmed), None);

        for step in 0..1000 {
            feed(&mut ring, &format!("{step}%\r"), 80);
        }
        // Rewrites of one row replace each other's anchor.
        assert!(ring.seq_anchors.len() <= 2 + ring.buf.len() / 80);
        let cursor = ring.output_seq();
        feed(&mut ring, "done\n", 80);
        assert_eq!(read_since(&ring, cursor).as_deref(), Some("done\n"));
    }

    #[test]
    fn line_rewrites_only_clear_the_wrapped_row() {
        let mut ring = DeltaRingState::new();
        feed(&mut ring, "abcdefgh\rXY", 5);
        assert_eq!(ring.copy_range_to_string(0), "abcdeXY");
        // Erasing an already empty row leaves the one above it alone.
        ring.erase_active_row();
        ring.erase_active_row();
        ring.backspace();
        assert_eq!(ring.copy_range_to_string(0), "abcde");
    }
}
