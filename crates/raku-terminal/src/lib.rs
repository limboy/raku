#[macro_use]
extern crate raku_protocol;

use std::borrow::Cow;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{BidirectionalIterator, Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point as TerminalPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty::{self, Shell};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Rgb};
use anyhow::{Context as _, Result};
use crossbeam_channel::{Receiver, Sender, unbounded};
use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, FocusHandle, Focusable, FontFallbacks,
    FontStyle, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, Keystroke,
    Modifiers, ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollDelta, ScrollWheelEvent,
    SharedString, StatefulInteractiveElement, StrikethroughStyle, Styled, StyledText, Subscription,
    Task, TextRun, UnderlineStyle, Window, canvas, div, px, rgb,
};
use parking_lot::Mutex;
use raku_ui::ui::menu::{ContextMenuHandle, MenuItem, context_menu};

use raku_client::persistence::DEFAULT_RIGHT_PANEL_WIDTH;
use raku_ui::theme::{SMALL_UI_FONT_SIZE, Theme, default_font, sp};
use raku_ui::ui::icon;
use raku_ui::ui::scrollbar::{self, ScrollbarState};

/// Fallback advance width, used only until the font has been measured.
const TERMINAL_CELL_WIDTH: f32 = 7.8;
const TERMINAL_CELL_HEIGHT: f32 = 18.0;
const TERMINAL_FONT_SIZE: f32 = 12.5;

fn command_shell_args(command: &str) -> Vec<String> {
    // A login shell picks up the same profile an interactive terminal does.
    vec!["-l".into(), "-c".into(), command.into()]
}

/// Rows an inline command terminal shows; scrollback holds the rest.
const INLINE_TERMINAL_ROWS: usize = 10;
const INLINE_TERMINAL_DEFAULT_COLUMNS: usize = 80;

/// Emitted once by a command terminal when its command has exited and all of
/// its output has been read.
pub struct TerminalCommandFinished {
    pub exit_code: Option<i32>,
    pub output: String,
}

mod bridge;
mod shell_integration;

pub use bridge::{
    CommandState, FailedCommandSnapshot, TERMINAL_DELTA_RING_BYTES,
    TERMINAL_READ_DEFAULT_MAX_CHARS, TERMINAL_READ_MAX_CHARS, TERMINAL_RUN_DEFAULT_WAIT_MS,
    TERMINAL_SCROLLBACK_DEFAULT_LINES, TERMINAL_SCROLLBACK_MAX_LINES,
    TERMINAL_WAIT_DEFAULT_TIMEOUT_MS, TERMINAL_WAIT_MAX_TIMEOUT_MS, TerminalReadMode,
    TerminalReadResult, TerminalReaderHandle, TerminalRunResult, TerminalSignal,
    TerminalStatusSnapshot, TerminalWaitCondition, TerminalWaitResult, TerminalWriteError,
    USER_INPUT_ACTIVE_COOLDOWN, classify_secret_prompt, mask_secret_tail,
};
use bridge::{
    TeePty, TeeShared, TerminalInputSink, copy_bounded_tail_from_term, format_bounded_tail,
};

#[derive(Clone, Debug)]
pub enum TerminalBridgeEvent {
    SendSelectionToAgent {
        cwd: PathBuf,
        selected_text: String,
    },
    AttachFailedCommand {
        cwd: PathBuf,
        exit_code: i32,
        output: String,
    },
}

#[inline]
fn primary_modifier_pressed(modifiers: &Modifiers) -> bool {
    modifiers.secondary()
}

#[inline]
fn terminal_clipboard_modifier_pressed(modifiers: &Modifiers) -> bool {
    modifiers.secondary() && !modifiers.control && !modifiers.alt
}

const TERMINAL_PADDING_X: f32 = 10.0;
const TERMINAL_PADDING_Y: f32 = 8.0;
const TERMINAL_TOOLBAR_HEIGHT: f32 = 34.0;
const TERMINAL_FAILED_BANNER_HEIGHT: f32 = 32.0;
const TERMINAL_MIN_COLUMNS: usize = 20;
const TERMINAL_MIN_ROWS: usize = 8;

fn panel_terminal_rows(viewport_height: f32, has_failed_banner: bool) -> usize {
    let banner_height = if has_failed_banner {
        TERMINAL_FAILED_BANNER_HEIGHT
    } else {
        0.0
    };
    let body_height = (viewport_height - 48.0 - TERMINAL_TOOLBAR_HEIGHT - banner_height).max(120.0);
    ((body_height - TERMINAL_PADDING_Y * 2.0) / TERMINAL_CELL_HEIGHT)
        .floor()
        .max(TERMINAL_MIN_ROWS as f32) as usize
}
const TERMINAL_SCROLLBACK_LINES: usize = 10_000;
const TERMINAL_CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const TERMINAL_CURSOR_BLINK_PAUSE: Duration = Duration::from_millis(300);

/// Alacritty's default URL hint plus local file paths containing a slash.
/// Requiring a slash keeps ordinary dotted words from becoming links.
#[rustfmt::skip]
const TERMINAL_LINK_REGEX: &str = "((ipfs:|ipns:|magnet:|mailto:|gemini://|gopher://|https://|http://|news:|file:|git://|ssh:|ftp://)|\
                                    (/|~/|\\./|\\.\\./|[A-Za-z0-9._@%+~-]+/))\
                                   [^\u{0000}-\u{001F}\u{007F}-\u{009F}<>\"\\s{-}\\^⟨⟩`\\\\]+";
const MAX_TERMINAL_LINK_SEARCH_LINES: i32 = 100;

/// Icon glyphs (nerd-font private-use codepoints) resolve through CoreText's
/// cascade rather than run splitting: JetBrains Mono itself keeps the
/// Powerline range it covers, everything else falls through to the bundled
/// symbols face registered in `raku_ui::assets::register_fonts`.
static TERMINAL_FONT_FALLBACKS: LazyLock<FontFallbacks> = LazyLock::new(|| {
    FontFallbacks::from_fonts(vec![raku_ui::assets::SYMBOLS_FONT_FAMILY.to_owned()])
});

fn terminal_font() -> gpui::Font {
    let mut terminal_font = default_font("JetBrains Mono");
    terminal_font.fallbacks = Some(TERMINAL_FONT_FALLBACKS.clone());
    terminal_font
}

enum TerminalUiEvent {
    Title(String),
    ResetTitle,
    ClipboardStore(String),
    /// The shell's own exit status; output may still be draining.
    ChildExited(Option<i32>),
    Exited,
}

#[derive(Clone)]
pub(crate) struct TerminalEventProxy {
    dirty: Arc<AtomicBool>,
    wake: smol::channel::Sender<()>,
    sender: Arc<OnceLock<EventLoopSender>>,
    ui_events: Sender<TerminalUiEvent>,
    window_size: Arc<Mutex<WindowSize>>,
    /// Palette OSC replies run on the PTY thread; `snapshot` refreshes this
    /// so they track the active theme.
    dark_theme: Arc<AtomicBool>,
    tee: Arc<TeeShared>,
}

impl TerminalEventProxy {
    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }

    fn write_pty(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        if let Some(sender) = self.sender.get() {
            let _ = sender.send(Msg::Input(bytes.into()));
        }
    }
}

impl EventListener for TerminalEventProxy {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup | Event::MouseCursorDirty | Event::CursorBlinkingChange => {
                self.mark_dirty();
            }
            Event::Title(title) => {
                let _ = self.ui_events.send(TerminalUiEvent::Title(title));
                let _ = self.wake.try_send(());
            }
            Event::ResetTitle => {
                let _ = self.ui_events.send(TerminalUiEvent::ResetTitle);
                let _ = self.wake.try_send(());
            }
            Event::ClipboardStore(_, text) => {
                let _ = self.ui_events.send(TerminalUiEvent::ClipboardStore(text));
                let _ = self.wake.try_send(());
            }
            Event::ClipboardLoad(_, _) => {
                // Never answer OSC 52 clipboard-read queries from the PTY:
                // remote shells or untrusted output must not exfiltrate host clipboard.
            }
            Event::PtyWrite(text) => self.write_pty(text.into_bytes()),
            Event::ColorRequest(index, formatter) => {
                let is_dark = self.dark_theme.load(Ordering::Acquire);
                self.write_pty(formatter(terminal_rgb(index, is_dark)).into_bytes());
            }
            Event::TextAreaSizeRequest(formatter) => {
                self.write_pty(formatter(*self.window_size.lock()).into_bytes());
            }
            Event::Bell => {}
            Event::ChildExit(status) => {
                self.tee.mark_child_exit_code(status.code());
                let _ = self
                    .ui_events
                    .send(TerminalUiEvent::ChildExited(status.code()));
                self.mark_dirty();
            }
            Event::Exit => {
                self.tee.mark_exited(None);
                let _ = self.ui_events.send(TerminalUiEvent::Exited);
                self.mark_dirty();
            }
        }
    }
}

struct TerminalDimensions {
    columns: usize,
    rows: usize,
}

impl Dimensions for TerminalDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

struct TerminalSession {
    term: Arc<FairMutex<Term<TerminalEventProxy>>>,
    sender: EventLoopSender,
    dirty: Arc<AtomicBool>,
    wake: smol::channel::Sender<()>,
    ui_events: Receiver<TerminalUiEvent>,
    window_size: Arc<Mutex<WindowSize>>,
    grid_size: (usize, usize),
    dark_theme: Arc<AtomicBool>,
    url_regex: RegexSearch,
    tee: Arc<TeeShared>,
}

impl TerminalSession {
    /// `command` runs once through the user's login shell instead of an
    /// interactive one; its output drains before the exit is reported.
    fn new(
        working_directory: &Path,
        columns: usize,
        rows: usize,
        command: Option<&str>,
    ) -> Result<(Self, smol::channel::Receiver<()>)> {
        let columns = columns.max(TERMINAL_MIN_COLUMNS);
        let rows = rows.max(TERMINAL_MIN_ROWS);
        let window_size = WindowSize {
            num_lines: rows.min(u16::MAX as usize) as u16,
            num_cols: columns.min(u16::MAX as usize) as u16,
            cell_width: TERMINAL_CELL_WIDTH.round() as u16,
            cell_height: TERMINAL_CELL_HEIGHT.round() as u16,
        };
        let shared_window_size = Arc::new(Mutex::new(window_size));
        let dirty = Arc::new(AtomicBool::new(true));
        let (wake, wake_rx) = smol::channel::bounded(1);
        let sender_slot = Arc::new(OnceLock::new());
        let dark_theme = Arc::new(AtomicBool::new(true));
        let (ui_event_tx, ui_events) = unbounded();
        let url_regex = RegexSearch::new(TERMINAL_LINK_REGEX)
            .map_err(|error| anyhow::anyhow!("compile terminal link regex: {error}"))?;
        let tee = TeeShared::new(working_directory.to_path_buf(), (columns, rows));
        tee.set_wake_hook(wake.clone());
        let proxy = TerminalEventProxy {
            dirty: dirty.clone(),
            wake: wake.clone(),
            sender: sender_slot.clone(),
            ui_events: ui_event_tx,
            window_size: shared_window_size.clone(),
            dark_theme: dark_theme.clone(),
            tee: tee.clone(),
        };

        let config = Config {
            scrolling_history: TERMINAL_SCROLLBACK_LINES,
            ..Default::default()
        };
        let dimensions = TerminalDimensions { columns, rows };
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &dimensions,
            proxy.clone(),
        )));

        let shell = raku_client::command_env::default_terminal_shell();
        let mut options = tty::Options {
            shell: None,
            working_directory: Some(working_directory.to_path_buf()),
            drain_on_exit: command.is_some(),
            ..Default::default()
        };
        options.env.insert("TERM".into(), "xterm-256color".into());
        options.env.insert("COLORTERM".into(), "truecolor".into());
        if let Some(path) = raku_client::command_env::executable_search_path() {
            options
                .env
                .insert("PATH".into(), path.to_string_lossy().into_owned());
        }
        let shell_args = match command {
            Some(command) => command_shell_args(command),
            None => {
                shell_integration::prepare_interactive_shell_args_and_env(&shell, &mut options.env)
            }
        };
        options.shell = Some(Shell::new(shell.to_string_lossy().into_owned(), shell_args));

        let pty = tty::new(&options, window_size, 0)
            .with_context(|| format!("spawn terminal in {}", working_directory.display()))?;
        let tee_pty = TeePty::new(pty, tee.clone())
            .with_context(|| format!("clone PTY master fd in {}", working_directory.display()))?;
        let event_loop = EventLoop::new(term.clone(), proxy, tee_pty, command.is_some(), false)
            .context("create Alacritty PTY event loop")?;
        let sender = event_loop.channel();
        sender_slot
            .set(sender.clone())
            .map_err(|_| anyhow::anyhow!("initialize Alacritty PTY sender"))?;
        event_loop.spawn();
        let _ = wake.try_send(());

        Ok((
            Self {
                term,
                sender,
                dirty,
                wake,
                ui_events,
                window_size: shared_window_size,
                grid_size: (columns, rows),
                dark_theme,
                url_regex,
                tee,
            },
            wake_rx,
        ))
    }

    fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }

    fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            let _ = self.sender.send(Msg::Input(bytes));
        }
    }

    fn resize(&mut self, columns: usize, rows: usize, cell_width: f32) {
        let columns = columns.max(TERMINAL_MIN_COLUMNS);
        let rows = rows.max(TERMINAL_MIN_ROWS);
        if self.grid_size == (columns, rows) {
            return;
        }

        self.grid_size = (columns, rows);
        self.tee.set_grid_size(self.grid_size);
        let dimensions = TerminalDimensions { columns, rows };
        self.term.lock().resize(dimensions);
        let size = WindowSize {
            num_lines: rows.min(u16::MAX as usize) as u16,
            num_cols: columns.min(u16::MAX as usize) as u16,
            cell_width: cell_width.round() as u16,
            cell_height: TERMINAL_CELL_HEIGHT.round() as u16,
        };
        *self.window_size.lock() = size;
        let _ = self.sender.send(Msg::Resize(size));
        self.mark_dirty();
    }

    fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// Scrollback and screen as plain text, trailing blank lines dropped.
    /// One-shot: called once when a command finishes, never per frame.
    fn full_text(&self) -> String {
        let term = self.term.lock();
        let start = TerminalPoint::new(term.topmost_line(), Column(0));
        let end = TerminalPoint::new(term.bottommost_line(), term.last_column());
        let text = term.bounds_to_string(start, end);
        drop(term);
        text.lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end()
            .to_owned()
    }

    fn scroll(&self, lines: i32) {
        if lines == 0 {
            return;
        }
        self.term.lock().scroll_display(Scroll::Delta(lines));
        self.mark_dirty();
    }

    fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    fn link_at(&mut self, point: TerminalPoint) -> Option<TerminalLink> {
        let TerminalSession {
            term, url_regex, ..
        } = self;
        let term = term.lock();
        let (value, bounds) =
            hyperlink_at(&term, point).or_else(|| plain_link_at(&term, url_regex, point))?;
        Some(TerminalLink { value, bounds })
    }

    fn snapshot(
        &self,
        theme: Theme,
        selection_color: Hsla,
        cursor_style: TerminalCursorStyle,
        hovered_link: Option<&Match>,
    ) -> TerminalSnapshot {
        self.dark_theme.store(theme.is_dark, Ordering::Release);
        let term = self.term.lock();
        let content = term.renderable_content();
        let columns = self.grid_size.0;
        let rows = self.grid_size.1;
        let selection = content.selection;
        let cursor_row = content.cursor.point.line.0 + content.display_offset as i32;
        let cursor_column = content.cursor.point.column.0;
        let cursor_style = if matches!(
            content.cursor.shape,
            alacritty_terminal::vte::ansi::CursorShape::Hidden
        ) {
            TerminalCursorStyle::Hidden
        } else {
            cursor_style
        };
        let outline_cursor = (cursor_style == TerminalCursorStyle::Outline
            && (0..rows as i32).contains(&cursor_row)
            && cursor_column < columns)
            .then_some((cursor_row as usize, cursor_column));
        let mut cells = vec![TerminalCell::blank(theme); columns * rows];

        for indexed in content.display_iter {
            let row = indexed.point.line.0 + content.display_offset as i32;
            let column = indexed.point.column.0;
            if row < 0 || row as usize >= rows || column >= columns {
                continue;
            }
            let cell = indexed.cell;
            let text = cell_text(cell.c, cell.flags, cell.zerowidth());

            let mut foreground = resolve_color(cell.fg, content.colors, theme, true);
            let mut background = resolve_color(cell.bg, content.colors, theme, false);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut foreground, &mut background);
            }
            // `Flags::DIM_BOLD` and `Flags::BOLD_ITALIC` are unions of the
            // individual bits, so testing them with `intersects` would also
            // match plain bold or italic cells.
            if cell.flags.contains(Flags::DIM) {
                if theme.is_dark {
                    foreground.l *= 0.7;
                } else {
                    foreground.l = 1.0 - (1.0 - foreground.l) * 0.7;
                }
            }
            if selection.is_some_and(|selection| selection.contains(indexed.point)) {
                background = selection_color;
                foreground = theme.text;
            }
            if cursor_style == TerminalCursorStyle::Solid
                && row == cursor_row
                && column == cursor_column
            {
                background = theme.text;
                foreground = theme.terminal;
            }

            cells[row as usize * columns + column] = TerminalCell {
                text,
                foreground,
                background,
                bold: cell.flags.contains(Flags::BOLD),
                italic: cell.flags.contains(Flags::ITALIC),
                underline: cell.flags.intersects(Flags::ALL_UNDERLINES)
                    || hovered_link.is_some_and(|bounds| bounds.contains(&indexed.point)),
                strikeout: cell.flags.contains(Flags::STRIKEOUT),
            };
        }

        let mut rendered_rows = Vec::with_capacity(rows);
        for row in cells.chunks(columns) {
            rendered_rows.push(assemble_terminal_row(row));
        }

        TerminalSnapshot {
            rows: rendered_rows,
            outline_cursor,
        }
    }
}

fn cell_text(c: char, flags: Flags, zerowidth: Option<&[char]>) -> CellText {
    if flags.contains(Flags::WIDE_CHAR_SPACER) || flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return CellText::Empty;
    }
    if flags.contains(Flags::HIDDEN) {
        return CellText::Char(' ');
    }
    match zerowidth {
        Some(extra) if !extra.is_empty() => {
            let mut text = String::with_capacity(c.len_utf8() + extra.len() * 4);
            text.push(c);
            text.extend(extra.iter().copied());
            CellText::Extended(text)
        }
        _ => CellText::Char(c),
    }
}

fn assemble_terminal_row(cells: &[TerminalCell]) -> TerminalRow {
    let mut text = String::new();
    let mut runs: Vec<TerminalRun> = Vec::new();
    for cell in cells {
        let len = cell.text.push_to(&mut text);
        if len == 0 {
            continue;
        }
        let style = TerminalRunStyle {
            foreground: cell.foreground,
            background: cell.background,
            bold: cell.bold,
            italic: cell.italic,
            underline: cell.underline,
            strikeout: cell.strikeout,
        };
        if let Some(run) = runs.last_mut().filter(|run| run.style == style) {
            run.len += len;
        } else {
            runs.push(TerminalRun { len, style });
        }
    }
    TerminalRow { text, runs }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

/// Adapts the alacritty grid to the overlay scrollbar: the scrollback history
/// is the content above the viewport, and `display_offset` is how far back up
/// into it the view currently sits (0 = pinned to the live bottom).
#[derive(Clone)]
struct TerminalScrollbarTarget {
    term: Arc<FairMutex<Term<TerminalEventProxy>>>,
    dirty: Arc<AtomicBool>,
    wake: smol::channel::Sender<()>,
    viewport_rows: usize,
}

impl scrollbar::Scrollable for TerminalScrollbarTarget {
    fn viewport_height(&self) -> Pixels {
        px(self.viewport_rows as f32 * TERMINAL_CELL_HEIGHT)
    }

    fn max_offset(&self) -> Pixels {
        px(self.term.lock().grid().history_size() as f32 * TERMINAL_CELL_HEIGHT)
    }

    fn scrolled(&self) -> Pixels {
        let term = self.term.lock();
        let grid = term.grid();
        let lines_above = grid.history_size().saturating_sub(grid.display_offset());
        px(lines_above as f32 * TERMINAL_CELL_HEIGHT)
    }

    fn scroll_to(&self, offset: Pixels) {
        let mut term = self.term.lock();
        let target_offset = (term.grid().history_size() as f32
            - f32::from(offset) / TERMINAL_CELL_HEIGHT)
            .round()
            .max(0.0) as usize;
        let delta = target_offset as i32 - term.grid().display_offset() as i32;
        if delta != 0 {
            term.scroll_display(Scroll::Delta(delta));
            self.dirty.store(true, Ordering::Release);
            let _ = self.wake.try_send(());
        }
    }
}

#[derive(Clone)]
enum CellText {
    Empty,
    Char(char),
    Extended(String),
}

impl CellText {
    fn push_to(&self, out: &mut String) -> usize {
        match self {
            Self::Empty => 0,
            Self::Char(ch) => {
                let len = ch.len_utf8();
                out.push(*ch);
                len
            }
            Self::Extended(text) => {
                out.push_str(text);
                text.len()
            }
        }
    }
}

#[derive(Clone)]
struct TerminalCell {
    text: CellText,
    foreground: Hsla,
    background: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
}

impl TerminalCell {
    fn blank(theme: Theme) -> Self {
        Self {
            text: CellText::Char(' '),
            foreground: theme.text,
            background: theme.terminal,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct TerminalRunStyle {
    foreground: Hsla,
    background: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
}

struct TerminalRun {
    len: usize,
    style: TerminalRunStyle,
}

struct TerminalRow {
    text: String,
    runs: Vec<TerminalRun>,
}

struct TerminalSnapshot {
    rows: Vec<TerminalRow>,
    outline_cursor: Option<(usize, usize)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TerminalLink {
    value: String,
    bounds: Match,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TerminalLinkTarget {
    Url(String),
    File(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum TerminalCursorStyle {
    Solid,
    Outline,
    Hidden,
}

struct TerminalCursorBlink {
    visible: bool,
    enabled: bool,
    epoch: usize,
    _task: Task<()>,
}

impl TerminalCursorBlink {
    fn new() -> Self {
        Self {
            visible: true,
            enabled: false,
            epoch: 0,
            _task: Task::ready(()),
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.enabled {
            return;
        }

        self.enabled = true;
        self.visible = true;
        let epoch = self.next_epoch();
        self.schedule_blink(epoch, TERMINAL_CURSOR_BLINK_INTERVAL, cx);
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.enabled && self.visible {
            return;
        }

        self.enabled = false;
        self.visible = true;
        self.next_epoch();
        cx.notify();
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }

        self.visible = true;
        let epoch = self.next_epoch();
        self.schedule_blink(epoch, TERMINAL_CURSOR_BLINK_PAUSE, cx);
        cx.notify();
    }

    fn blink(&mut self, epoch: usize, cx: &mut Context<Self>) {
        if !self.enabled || epoch != self.epoch {
            return;
        }

        self.visible = !self.visible;
        let epoch = self.next_epoch();
        self.schedule_blink(epoch, TERMINAL_CURSOR_BLINK_INTERVAL, cx);
        cx.notify();
    }

    fn schedule_blink(&mut self, epoch: usize, delay: Duration, cx: &mut Context<Self>) {
        self._task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| this.blink(epoch, cx));
            }
        });
    }

    fn next_epoch(&mut self) -> usize {
        self.epoch = self.epoch.wrapping_add(1);
        self.epoch
    }

    fn visible(&self) -> bool {
        self.visible
    }
}

pub struct TerminalView {
    session: Option<TerminalSession>,
    error: Option<String>,
    focus_handle: FocusHandle,
    working_directory: PathBuf,
    title: String,
    has_custom_title: bool,
    exited: bool,
    /// A command terminal sized for the transcript, without the toolbar.
    inline: bool,
    child_exit: Option<Option<i32>>,
    finished: bool,
    scroll_accumulator: f32,
    panel_width: f32,
    /// Advance width of one grid cell, measured from the terminal font on
    /// first render so grid math matches what `StyledText` actually lays out.
    measured_cell_width: Option<f32>,
    scrollbar_state: Rc<ScrollbarState>,
    grid_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    selecting: bool,
    hovered_link: Option<TerminalLink>,
    cursor_blink: gpui::Entity<TerminalCursorBlink>,
    cursor_focus_tracking_started: bool,
    failed_command: Option<FailedCommandSnapshot>,
    failed_attach_focus: FocusHandle,
    failed_dismiss_focus: FocusHandle,
    context_menu: ContextMenuHandle,
    _subscriptions: Vec<Subscription>,
}

impl TerminalView {
    pub fn new(working_directory: PathBuf, cx: &mut Context<Self>) -> Self {
        Self::start(working_directory.clone(), working_directory, None, cx)
    }

    pub fn new_in_workspace(
        workspace_directory: PathBuf,
        initial_cwd: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::start(workspace_directory, initial_cwd, None, cx)
    }

    /// An inline terminal that runs `command` once and then stays readable.
    /// Emits [`TerminalCommandFinished`] when it exits.
    pub fn command(working_directory: PathBuf, command: String, cx: &mut Context<Self>) -> Self {
        Self::start(
            working_directory.clone(),
            working_directory,
            Some(command),
            cx,
        )
    }

    fn start(
        working_directory: PathBuf,
        initial_cwd: PathBuf,
        command: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let terminal_cwd = initial_cwd.clone();
        let inline = command.is_some();
        let (columns, rows) = if inline {
            (INLINE_TERMINAL_DEFAULT_COLUMNS, INLINE_TERMINAL_ROWS)
        } else {
            (52, 36)
        };
        cx.spawn(async move |this, cx| {
            let started = cx
                .background_executor()
                .spawn(async move {
                    TerminalSession::new(&terminal_cwd, columns, rows, command.as_deref())
                })
                .await;
            let wake_rx = match this.update(cx, |this, cx| match started {
                Ok((session, wake_rx)) => {
                    this.session = Some(session);
                    cx.notify();
                    Some(wake_rx)
                }
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                    None
                }
            }) {
                Ok(Some(wake_rx)) => wake_rx,
                _ => return,
            };
            // Inline output repaints the whole transcript pane, so it stays
            // within the ≤30 Hz pulse budget; the panel keeps its faster rate.
            // Sleep on `wake_rx` when idle so background/exited terminals cost zero CPU.
            let interval = Duration::from_millis(if inline { 33 } else { 24 });
            while wake_rx.recv().await.is_ok() {
                while wake_rx.try_recv().is_ok() {}
                let polling = this.update(cx, |this, cx| {
                    if this.poll(cx) {
                        cx.notify();
                    }
                    !this.finished
                });
                if !polling.unwrap_or(false) {
                    break;
                }
                cx.background_executor().timer(interval).await;
            }
        })
        .detach();

        let context_menu = ContextMenuHandle::new(cx);
        let cursor_blink = cx.new(|_| TerminalCursorBlink::new());
        let subscriptions = vec![cx.observe(&cursor_blink, |_, _, cx| cx.notify())];

        Self {
            session: None,
            error: None,
            focus_handle: cx.focus_handle(),
            title: tr!("right_panel.terminal"),
            has_custom_title: false,
            working_directory,
            exited: false,
            inline,
            child_exit: None,
            finished: false,
            scroll_accumulator: 0.0,
            panel_width: DEFAULT_RIGHT_PANEL_WIDTH,
            measured_cell_width: None,
            scrollbar_state: ScrollbarState::new(),
            grid_bounds: Rc::new(Cell::new(None)),
            selecting: false,
            hovered_link: None,
            cursor_blink,
            cursor_focus_tracking_started: false,
            failed_command: None,
            failed_attach_focus: cx.focus_handle(),
            failed_dismiss_focus: cx.focus_handle(),
            context_menu,
            _subscriptions: subscriptions,
        }
    }

    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn live_cwd(&self) -> PathBuf {
        self.session
            .as_ref()
            .map_or_else(|| self.working_directory.clone(), |s| s.tee.live_cwd())
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn exited(&self) -> bool {
        self.exited
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.child_exit.flatten()
    }

    pub fn alt_screen(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.tee.alt_screen())
    }

    pub fn command_state(&self) -> CommandState {
        self.session
            .as_ref()
            .map_or(CommandState::Unknown, |session| session.tee.command_state())
    }

    pub fn last_exit_code(&self) -> Option<i32> {
        self.session
            .as_ref()
            .and_then(|session| session.tee.last_exit_code())
    }

    pub fn output_seq(&self) -> u64 {
        self.session
            .as_ref()
            .map_or(0, |session| session.tee.output_seq())
    }

    pub fn cached_fg_process(&self) -> Option<String> {
        self.session
            .as_ref()
            .and_then(|session| session.tee.cached_fg_process())
    }

    pub fn reader_handle(&self) -> Option<TerminalReaderHandle> {
        self.session.as_ref().map(|session| TerminalReaderHandle {
            term: session.term.clone(),
            shared: session.tee.clone(),
            sender: TerminalInputSink::Pty(session.sender.clone()),
        })
    }

    pub fn set_custom_title(&mut self, title: String, cx: &mut Context<Self>) {
        self.title = title;
        self.has_custom_title = true;
        cx.notify();
    }

    fn attach_failed_command(&mut self, cx: &mut Context<Self>) {
        let Some(failed) = self.failed_command.take() else {
            return;
        };
        if let Some(session) = &self.session {
            session.tee.clear_failed_command();
        }
        cx.emit(TerminalBridgeEvent::AttachFailedCommand {
            cwd: failed.cwd,
            exit_code: failed.exit_code,
            output: failed.output,
        });
        cx.notify();
    }

    fn dismiss_failed_command(&mut self, cx: &mut Context<Self>) {
        if self.failed_command.take().is_some() {
            if let Some(session) = &self.session {
                session.tee.clear_failed_command();
            }
            cx.notify();
        }
    }

    /// Copy up to `max_lines` non-blank trailing lines from `Term`, releasing the
    /// lock before trimming/truncating to `max_chars`.
    pub fn read_bounded_screen_tail(
        &self,
        max_lines: usize,
        max_chars: usize,
    ) -> Option<(PathBuf, String)> {
        let session = self.session.as_ref()?;
        let raw = {
            let term = session.term.lock();
            copy_bounded_tail_from_term(&term, max_lines)
        };
        let formatted = format_bounded_tail(&raw, max_chars);
        Some((self.live_cwd().to_path_buf(), formatted))
    }

    pub fn set_panel_width(&mut self, width: f32) {
        self.panel_width = width;
    }

    pub fn refresh_localized_text(&mut self, cx: &mut Context<Self>) {
        if !self.has_custom_title {
            self.title = tr!("right_panel.terminal");
            cx.notify();
        }
    }

    fn poll(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let mut changed = session.take_dirty();
        while let Ok(event) = session.ui_events.try_recv() {
            changed = true;
            match event {
                TerminalUiEvent::Title(title) => {
                    self.title = title;
                    self.has_custom_title = true;
                }
                TerminalUiEvent::ResetTitle => {
                    self.title = tr!("right_panel.terminal");
                    self.has_custom_title = false;
                }
                TerminalUiEvent::ClipboardStore(text) => {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                }
                TerminalUiEvent::ChildExited(code) => self.child_exit = Some(code),
                TerminalUiEvent::Exited => self.exited = true,
            }
        }
        if self.exited && !self.finished {
            self.finished = true;
            if self.inline {
                let output = session.full_text();
                cx.emit(TerminalCommandFinished {
                    exit_code: self.child_exit.flatten(),
                    output,
                });
            }
        }
        if !self.inline
            && let Some(update) = session.tee.take_failed_command_update()
        {
            self.failed_command = update;
            changed = true;
        }
        changed
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.pause_cursor_blink(cx);
        let keystroke = &event.keystroke;
        if terminal_clipboard_modifier_pressed(&keystroke.modifiers)
            && keystroke.key.eq_ignore_ascii_case("c")
        {
            self.copy_selection(cx);
            window.prevent_default();
            cx.stop_propagation();
            return;
        }
        if terminal_clipboard_modifier_pressed(&keystroke.modifiers)
            && keystroke.key.eq_ignore_ascii_case("a")
        {
            self.select_all(cx);
            window.prevent_default();
            cx.stop_propagation();
            return;
        }

        let Some(session) = &self.session else {
            return;
        };
        if terminal_clipboard_modifier_pressed(&keystroke.modifiers)
            && keystroke.key.eq_ignore_ascii_case("v")
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                session.term.lock().selection = None;
                session.tee.record_user_input();
                let bytes = bracketed_paste(text, session.mode());
                session.write(bytes);
                session.mark_dirty();
                window.prevent_default();
                cx.stop_propagation();
            }
            return;
        }

        if let Some(bytes) = terminal_key_bytes(keystroke, session.mode()) {
            session.term.lock().selection = None;
            session.tee.record_user_input();
            session.write(bytes);
            session.mark_dirty();
            window.prevent_default();
            cx.stop_propagation();
        }
    }

    fn cell_width(&self) -> f32 {
        self.measured_cell_width.unwrap_or(TERMINAL_CELL_WIDTH)
    }

    fn grid_point_for_position(
        &self,
        position: Point<Pixels>,
        clamp_to_grid: bool,
    ) -> Option<(TerminalPoint, Side)> {
        let bounds = self.grid_bounds.get()?;
        let session = self.session.as_ref()?;
        let display_offset = session.term.lock().grid().display_offset();
        terminal_grid_point(
            bounds,
            position,
            self.cell_width(),
            session.grid_size.0,
            session.grid_size.1,
            display_offset,
            clamp_to_grid,
        )
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The overlay scrollbar's listeners already ran (bubble order is
        // reverse registration and it paints above the grid) but do not stop
        // propagation; a grab or track click must not also start a selection
        // underneath the bar.
        if self.scrollbar_state.engaged() {
            return;
        }
        window.focus(&self.focus_handle, cx);
        let Some((point, side)) = self.grid_point_for_position(event.position, false) else {
            return;
        };

        if primary_modifier_pressed(&event.modifiers)
            && let Some(link) = self
                .session
                .as_mut()
                .and_then(|session| session.link_at(point))
            && let Some(target) =
                terminal_link_target(&link.value, self.working_directory.as_path())
        {
            self.selecting = false;
            self.hovered_link = Some(link);
            match target {
                TerminalLinkTarget::Url(url) => cx.open_url(&url),
                TerminalLinkTarget::File(path) => {
                    raku_ui::platform::reveal_in_file_manager(&path, cx)
                }
            }
            window.prevent_default();
            cx.stop_propagation();
            cx.notify();
            return;
        }

        let Some(session) = &self.session else {
            return;
        };

        let mut term = session.term.lock();
        if event.modifiers.shift
            && let Some(selection) = term.selection.as_mut()
        {
            selection.update(point, side);
        } else {
            let selection_type = match event.click_count {
                2 => SelectionType::Semantic,
                count if count >= 3 => SelectionType::Lines,
                _ => SelectionType::Simple,
            };
            term.selection = Some(Selection::new(selection_type, point, side));
        }
        drop(term);

        self.selecting = true;
        session.mark_dirty();
        cx.stop_propagation();
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let hover_changed = if self.selecting {
            self.set_hovered_link(None)
        } else {
            self.refresh_hovered_link(primary_modifier_pressed(&event.modifiers), event.position)
        };
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            if hover_changed {
                cx.notify();
            }
            return;
        }
        let Some((point, side)) = self.grid_point_for_position(event.position, true) else {
            return;
        };
        let Some(session) = &self.session else {
            return;
        };

        if let Some(selection) = session.term.lock().selection.as_mut() {
            selection.update(point, side);
            session.mark_dirty();
            cx.stop_propagation();
            cx.notify();
        } else if hover_changed {
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    fn on_mouse_exit(&mut self, _: &MouseExitEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.set_hovered_link(None) {
            cx.notify();
        }
    }

    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.refresh_hovered_link(
            primary_modifier_pressed(&event.modifiers),
            window.mouse_position(),
        ) {
            cx.notify();
        }
    }

    fn refresh_hovered_link(&mut self, command_pressed: bool, position: Point<Pixels>) -> bool {
        let link = if command_pressed {
            self.grid_point_for_position(position, false)
                .and_then(|(point, _)| self.session.as_mut()?.link_at(point))
        } else {
            None
        };
        self.set_hovered_link(link)
    }

    fn set_hovered_link(&mut self, link: Option<TerminalLink>) -> bool {
        if self.hovered_link == link {
            return false;
        }
        self.hovered_link = link;
        true
    }

    fn selected_text(&self) -> Option<String> {
        self.session
            .as_ref()?
            .term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    fn copy_selection(&self, cx: &mut App) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, text: String, cx: &mut Context<Self>) {
        self.pause_cursor_blink(cx);
        let Some(session) = &self.session else {
            return;
        };
        session.term.lock().selection = None;
        session.tee.record_user_input();
        session.write(bracketed_paste(text, session.mode()));
        session.mark_dirty();
        cx.notify();
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        let mut term = session.term.lock();
        let start = TerminalPoint::new(term.topmost_line(), Column(0));
        let end = TerminalPoint::new(term.bottommost_line(), term.last_column());
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
        drop(term);
        session.mark_dirty();
        cx.notify();
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = &self.session else {
            return;
        };
        let delta = match event.delta {
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / TERMINAL_CELL_HEIGHT,
            ScrollDelta::Lines(delta) => delta.y,
        };
        // Inline in the transcript, a terminal at its scroll limit hands the
        // wheel back so the transcript keeps scrolling. Decide per event from
        // the direction, not from whether a whole line moved: trackpad events
        // carry a few pixels each, and letting the sub-line ones bubble would
        // scroll the transcript and the terminal at the same time.
        if self.inline {
            let (offset, history) = {
                let term = session.term.lock();
                let grid = term.grid();
                (grid.display_offset(), grid.history_size())
            };
            if !inline_scroll_can_move(delta, offset, history) {
                self.scroll_accumulator = 0.0;
                return;
            }
        }
        cx.stop_propagation();
        self.scroll_accumulator += delta;
        let lines = self.scroll_accumulator.trunc() as i32;
        if lines != 0 {
            self.scroll_accumulator -= lines as f32;
            session.scroll(lines);
            cx.notify();
        }
    }

    fn ensure_cursor_focus_tracking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cursor_focus_tracking_started {
            return;
        }
        self.cursor_focus_tracking_started = true;

        let focus_handle = self.focus_handle.clone();
        self._subscriptions.extend([
            cx.observe_window_activation(window, |terminal, window, cx| {
                terminal.update_cursor_blinking(window, cx);
            }),
            cx.on_focus(&focus_handle, window, |terminal, window, cx| {
                terminal.update_cursor_blinking(window, cx);
            }),
            cx.on_blur(&focus_handle, window, |terminal, window, cx| {
                terminal.update_cursor_blinking(window, cx);
            }),
        ]);
        self.update_cursor_blinking(window, cx);
    }

    fn update_cursor_blinking(&mut self, window: &Window, cx: &mut Context<Self>) {
        let focused = window.is_window_active() && self.focus_handle.is_focused(window);
        self.cursor_blink.update(cx, |cursor, cx| {
            if focused {
                cursor.start(cx);
            } else {
                cursor.stop(cx);
            }
        });
    }

    fn pause_cursor_blink(&mut self, cx: &mut Context<Self>) {
        self.cursor_blink.update(cx, |cursor, cx| cursor.pause(cx));
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_cursor_focus_tracking(window, cx);
        let theme = Theme::current(cx);
        let selection_color = theme.selection;
        let viewport = window.viewport_size();
        let panel_width = self.panel_width;
        // The rows are laid out by `StyledText` at the font's own advance, so
        // the grid must be sized from that same measured advance or the text
        // wraps short of (or past) the panel edge.
        let cell_width = *self.measured_cell_width.get_or_insert_with(|| {
            let text_system = cx.text_system();
            let font_id = text_system.resolve_font(&terminal_font());
            text_system
                .advance(font_id, px(TERMINAL_FONT_SIZE), 'm')
                .map_or(TERMINAL_CELL_WIDTH, |advance| f32::from(advance.width))
        });
        let (columns, rows) = if self.inline {
            // Inline width comes from the transcript's own layout last frame.
            let columns = self
                .grid_bounds
                .get()
                .map(|bounds| (f32::from(bounds.size.width) / cell_width).floor() as usize)
                .filter(|columns| *columns > 0)
                .unwrap_or(INLINE_TERMINAL_DEFAULT_COLUMNS)
                .max(TERMINAL_MIN_COLUMNS);
            (columns, INLINE_TERMINAL_ROWS)
        } else {
            let columns = ((panel_width - TERMINAL_PADDING_X * 2.0) / cell_width)
                .floor()
                .max(TERMINAL_MIN_COLUMNS as f32) as usize;
            let rows =
                panel_terminal_rows(f32::from(viewport.height), self.failed_command.is_some());
            (columns, rows)
        };

        let terminal_focused = window.is_window_active() && self.focus_handle.is_focused(window);
        let cursor_style = if self.exited {
            TerminalCursorStyle::Hidden
        } else {
            terminal_cursor_style(terminal_focused, self.cursor_blink.read(cx).visible())
        };
        if let Some(session) = self.session.as_mut() {
            session.resize(columns, rows, cell_width);
        }
        if self.selecting {
            self.set_hovered_link(None);
        } else {
            self.refresh_hovered_link(
                primary_modifier_pressed(&window.modifiers()),
                window.mouse_position(),
            );
        }
        let hovered_link = self.hovered_link.as_ref().map(|link| &link.bounds);
        let snapshot = self
            .session
            .as_ref()
            .map(|session| session.snapshot(theme, selection_color, cursor_style, hovered_link));
        let title = if self.title.trim().is_empty() {
            tr!("right_panel.terminal")
        } else {
            self.title.clone()
        };
        let directory = self
            .working_directory
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("workspace.workspace"));

        let mut screen = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .relative()
            .cursor_text()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_exit(cx.listener(Self::on_mouse_exit))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed));

        if self.hovered_link.is_some() {
            screen = screen.cursor_pointer();
        }

        if let Some(snapshot) = snapshot {
            let TerminalSnapshot {
                rows: snapshot_rows,
                outline_cursor,
            } = snapshot;
            for row in snapshot_rows {
                let runs = row
                    .runs
                    .into_iter()
                    .map(|run| {
                        let mut run_font = terminal_font();
                        if run.style.bold {
                            run_font.weight = FontWeight::BOLD;
                        }
                        if run.style.italic {
                            run_font.style = FontStyle::Italic;
                        }
                        TextRun {
                            len: run.len,
                            font: run_font,
                            color: run.style.foreground,
                            background_color: Some(run.style.background),
                            underline: run.style.underline.then_some(UnderlineStyle {
                                thickness: px(1.0),
                                color: Some(run.style.foreground),
                                wavy: false,
                            }),
                            strikethrough: run.style.strikeout.then_some(StrikethroughStyle {
                                thickness: px(1.0),
                                color: Some(run.style.foreground),
                            }),
                        }
                    })
                    .collect::<Vec<_>>();
                screen = screen.child(
                    div()
                        .h(px(TERMINAL_CELL_HEIGHT))
                        .flex_none()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(TERMINAL_FONT_SIZE))
                        .line_height(px(TERMINAL_CELL_HEIGHT))
                        .child(StyledText::new(row.text).with_runs(runs)),
                );
            }
            if let Some((row, column)) = outline_cursor {
                screen = screen.child(
                    div()
                        .absolute()
                        .left(px(column as f32 * cell_width))
                        .top(px(row as f32 * TERMINAL_CELL_HEIGHT))
                        .w(px(cell_width))
                        .h(px(TERMINAL_CELL_HEIGHT))
                        .border_1()
                        .border_color(theme.text),
                );
            }
        } else {
            screen = screen.child(
                div()
                    .p(px(12.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(17.0))
                    .text_color(if self.error.is_some() {
                        theme.danger
                    } else {
                        theme.text_tertiary
                    })
                    .child(
                        self.error
                            .clone()
                            .unwrap_or_else(|| tr!("terminal.starting")),
                    ),
            );
        }

        let grid_bounds = self.grid_bounds.clone();
        screen = screen.child(
            canvas(
                move |bounds, _, _| grid_bounds.set(Some(bounds)),
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        );

        let context_terminal = cx.entity();
        let screen = context_menu(
            div().size_full().child(screen),
            "terminal-context-menu",
            &self.context_menu,
            move |cx| {
                let has_selection = context_terminal.read(cx).selected_text().is_some();
                let can_paste = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some_and(|text| !text.is_empty());
                let has_session = context_terminal.read(cx).session.is_some();

                let copy_terminal = context_terminal.clone();
                let send_terminal = context_terminal.clone();
                let paste_terminal = context_terminal.clone();
                let select_all_terminal = context_terminal.clone();
                vec![
                    MenuItem::new(tr!("menu.copy"), move |_, cx| {
                        let selected_text = { copy_terminal.read(cx).selected_text() };
                        if let Some(text) = selected_text {
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                        }
                    })
                    .disabled(!has_selection),
                    MenuItem::new(tr!("terminal.send_to_agent"), move |_, cx| {
                        send_terminal.update(cx, |terminal, cx| {
                            if let Some(selected_text) = terminal.selected_text() {
                                let cwd = terminal.live_cwd().to_path_buf();
                                cx.emit(TerminalBridgeEvent::SendSelectionToAgent {
                                    cwd,
                                    selected_text,
                                });
                            }
                        });
                    })
                    .disabled(!has_selection),
                    MenuItem::new(tr!("menu.paste"), move |_, cx| {
                        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                        else {
                            return;
                        };
                        paste_terminal.update(cx, |terminal, cx| terminal.paste(text, cx));
                    })
                    .disabled(!can_paste),
                    MenuItem::Separator,
                    MenuItem::new(tr!("menu.select_all"), move |_, cx| {
                        select_all_terminal.update(cx, |terminal, cx| terminal.select_all(cx));
                    })
                    .disabled(!has_session),
                ]
            },
        );

        let scrollbar = self.session.as_ref().map(|session| {
            scrollbar::vertical(
                &TerminalScrollbarTarget {
                    term: session.term.clone(),
                    dirty: session.dirty.clone(),
                    wake: session.wake.clone(),
                    viewport_rows: session.grid_size.1,
                },
                &self.scrollbar_state,
            )
        });

        let grid = div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .px(px(TERMINAL_PADDING_X))
            .py(px(TERMINAL_PADDING_Y))
            .bg(theme.terminal)
            .overflow_hidden()
            .flex()
            .flex_col()
            .relative()
            .child(screen)
            .children(scrollbar);

        if self.inline {
            let height = rows as f32 * TERMINAL_CELL_HEIGHT + TERMINAL_PADDING_Y * 2.0;
            return div()
                .id("inline-terminal")
                .key_context("Terminal")
                .track_focus(&self.focus_handle)
                .w_full()
                .min_w_0()
                .h(px(height))
                .flex()
                .flex_col()
                .bg(theme.terminal)
                .child(grid)
                .on_key_down(cx.listener(Self::on_key_down))
                .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
                .into_any_element();
        }

        let failed_banner = self.failed_command.clone().map(|failed| {
            let label = tr!("terminal.command_failed", code = failed.exit_code);
            let attach_btn = div()
                .id("terminal-failed-attach")
                .track_focus(&self.failed_attach_focus)
                .tab_index(0)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .bg(theme.overlay)
                .hover(|s| s.bg(theme.overlay_strong))
                .active(|s| s.bg(theme.overlay_strong))
                .cursor_pointer()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text)
                .child(tr!("terminal.send_failed_command"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.attach_failed_command(cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    match event.keystroke.key.as_str() {
                        "enter" | "space" => {
                            cx.stop_propagation();
                            this.attach_failed_command(cx);
                        }
                        "escape" => {
                            cx.stop_propagation();
                            this.dismiss_failed_command(cx);
                        }
                        _ => {}
                    }
                }));
            let dismiss_btn = div()
                .id("terminal-failed-dismiss")
                .track_focus(&self.failed_dismiss_focus)
                .tab_index(0)
                .focus_visible(|style| style.border_1().border_color(theme.accent))
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(theme.overlay))
                .active(|s| s.bg(theme.overlay_strong))
                .cursor_pointer()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_tertiary)
                .child(tr!("terminal.dismiss"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dismiss_failed_command(cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    match event.keystroke.key.as_str() {
                        "enter" | "space" | "escape" => {
                            cx.stop_propagation();
                            this.dismiss_failed_command(cx);
                        }
                        _ => {}
                    }
                }));
            div()
                .h(px(TERMINAL_FAILED_BANNER_HEIGHT))
                .flex_none()
                .px(px(10.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.surface)
                .child(icon("icons/alert.svg", 13.0, theme.danger))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_secondary)
                        .child(label),
                )
                .child(attach_btn)
                .child(dismiss_btn)
        });
        div()
            .id("alacritty-terminal")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(theme.terminal)
            .child(
                div()
                    .h(px(TERMINAL_TOOLBAR_HEIGHT))
                    .flex_none()
                    .px(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.surface)
                    .child(
                        div()
                            .w(px(6.0))
                            .h(px(6.0))
                            .rounded_full()
                            .bg(if self.exited {
                                theme.danger
                            } else {
                                theme.accent
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_secondary)
                            .child(SharedString::from(title.to_owned())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_tertiary)
                            .child(directory),
                    ),
            )
            .children(failed_banner)
            .child(grid)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .into_any_element()
    }
}

impl gpui::EventEmitter<TerminalCommandFinished> for TerminalView {}
impl gpui::EventEmitter<TerminalBridgeEvent> for TerminalView {}

/// Whether a wheel delta (in lines, positive toward history) has room to move
/// an inline terminal's viewport. `offset` is how far the view sits above the
/// live bottom; `history` is the most it can be.
fn inline_scroll_can_move(delta: f32, offset: usize, history: usize) -> bool {
    if delta > 0.0 {
        offset < history
    } else if delta < 0.0 {
        offset > 0
    } else {
        false
    }
}

fn terminal_cursor_style(focused: bool, blink_visible: bool) -> TerminalCursorStyle {
    if !focused {
        TerminalCursorStyle::Outline
    } else if blink_visible {
        TerminalCursorStyle::Solid
    } else {
        TerminalCursorStyle::Hidden
    }
}

fn terminal_grid_point(
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    cell_width: f32,
    columns: usize,
    rows: usize,
    display_offset: usize,
    clamp_to_grid: bool,
) -> Option<(TerminalPoint, Side)> {
    if columns == 0 || rows == 0 || (!clamp_to_grid && !bounds.contains(&position)) {
        return None;
    }

    let x = f32::from(position.x - bounds.origin.x);
    let y = f32::from(position.y - bounds.origin.y);
    let max_x = columns as f32 * cell_width;
    let max_y = rows as f32 * TERMINAL_CELL_HEIGHT;
    let x = x.clamp(0.0, max_x);
    let y = y.clamp(0.0, max_y);
    let column = ((x / cell_width).floor() as usize).min(columns - 1);
    let viewport_row = ((y / TERMINAL_CELL_HEIGHT).floor() as usize).min(rows - 1) as i32;
    let side = if x >= max_x || x % cell_width >= cell_width / 2.0 {
        Side::Right
    } else {
        Side::Left
    };
    let line = Line(viewport_row - display_offset.min(i32::MAX as usize) as i32);

    Some((TerminalPoint::new(line, Column(column)), side))
}

/// Apply the same delimiter heuristics as Alacritty's hint system.
fn post_process_terminal_link<T: EventListener>(
    term: &Term<T>,
    regex_match: &Match,
) -> Option<Match> {
    let mut iter = term.grid().iter_from(*regex_match.start());
    let mut character = iter.cell().c;
    let end = *regex_match.end();
    let mut open_parens = 0;
    let mut open_brackets = 0;

    loop {
        match character {
            '(' => open_parens += 1,
            '[' => open_brackets += 1,
            ')' if open_parens == 0 => {
                iter.prev();
                break;
            }
            ')' => open_parens -= 1,
            ']' if open_brackets == 0 => {
                iter.prev();
                break;
            }
            ']' => open_brackets -= 1,
            _ => {}
        }

        if iter.point() == end {
            break;
        }
        let Some(indexed) = iter.next() else {
            break;
        };
        character = indexed.cell.c;
    }

    let start = *regex_match.start();
    while iter.point() != start {
        if !matches!(
            character,
            '.' | ',' | ':' | ';' | '?' | '!' | '(' | '[' | '\''
        ) {
            break;
        }
        let Some(indexed) = iter.prev() else {
            break;
        };
        character = indexed.cell.c;
    }

    (start <= iter.point()).then(|| start..=iter.point())
}

fn plain_link_at<T: EventListener>(
    term: &Term<T>,
    regex: &mut RegexSearch,
    point: TerminalPoint,
) -> Option<(String, Match)> {
    let mut start = term.line_search_left(point);
    let mut end = term.line_search_right(point);
    start.line = start.line.max(point.line - MAX_TERMINAL_LINK_SEARCH_LINES);
    end.line = end.line.min(point.line + MAX_TERMINAL_LINK_SEARCH_LINES);

    let raw_match = RegexIter::new(start, end, Direction::Right, term, regex)
        .find(|bounds| bounds.contains(&point))?;
    let raw_end = *raw_match.end();
    let mut next_match = Some(raw_match);

    // Post-processing can split a greedy match at an unmatched closing
    // bracket. Continue inside the original range in case the clicked URL is
    // a later segment of that match.
    while let Some(regex_match) = next_match {
        let processed = post_process_terminal_link(term, &regex_match);
        if processed
            .as_ref()
            .is_some_and(|bounds| bounds.contains(&point))
        {
            let bounds = processed.unwrap();
            let value = term.bounds_to_string(*bounds.start(), *bounds.end());
            return Some((value, bounds));
        }

        let next_start = processed
            .as_ref()
            .map_or_else(|| *regex_match.start(), |bounds| *bounds.end())
            .add(term, Boundary::Grid, 1);
        if next_start > raw_end {
            return None;
        }
        next_match = term.regex_search_right(regex, next_start, raw_end);
    }

    None
}

fn hyperlink_at<T: EventListener>(term: &Term<T>, point: TerminalPoint) -> Option<(String, Match)> {
    let hyperlink = term.grid()[point].hyperlink()?;
    let grid = term.grid();

    let mut end = point;
    for cell in grid.iter_from(point) {
        if cell.hyperlink().as_ref() == Some(&hyperlink) {
            end = cell.point;
        } else {
            break;
        }
    }

    let mut start = point;
    let mut iter = grid.iter_from(point);
    while let Some(cell) = iter.prev() {
        if cell.hyperlink().as_ref() == Some(&hyperlink) {
            start = cell.point;
        } else {
            break;
        }
    }

    Some((hyperlink.uri().to_owned(), start..=end))
}

fn terminal_link_target(value: &str, working_directory: &Path) -> Option<TerminalLinkTarget> {
    if let Some(path) = existing_terminal_file_path(value, working_directory) {
        return Some(TerminalLinkTarget::File(path));
    }

    let url = url::Url::parse(value).ok()?;
    if url.scheme() == "file" {
        return None;
    }
    Some(TerminalLinkTarget::Url(url.to_string()))
}

fn existing_terminal_file_path(value: &str, working_directory: &Path) -> Option<PathBuf> {
    let mut path = match url::Url::parse(value) {
        Ok(url) if url.scheme() == "file" => url.to_file_path().ok()?,
        Ok(_) => return None,
        Err(_) => {
            if let Some(relative) = value.strip_prefix("~/") {
                dirs::home_dir()?.join(relative)
            } else {
                let path = Path::new(value);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    working_directory.join(path)
                }
            }
        }
    };

    loop {
        if path.exists() {
            return Some(path);
        }
        let value = path.to_string_lossy();
        let (prefix, suffix) = value.rsplit_once(':')?;
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        path = PathBuf::from(prefix);
    }
}

fn bracketed_paste(text: String, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        let mut sanitized = text;
        while sanitized.contains("\x1b[201~") || sanitized.contains("\x1b[200~") {
            sanitized = sanitized.replace("\x1b[201~", "").replace("\x1b[200~", "");
        }
        format!("\x1b[200~{sanitized}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }
}

fn terminal_key_bytes(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let modifiers = keystroke.modifiers;
    let key = keystroke.key.as_str();

    if modifiers.platform {
        return match key {
            "left" => Some(vec![0x01]),
            "right" => Some(vec![0x05]),
            "backspace" => Some(vec![0x15]),
            _ => None,
        };
    }

    let modifier = 1
        + u8::from(modifiers.shift)
        + u8::from(modifiers.alt) * 2
        + u8::from(modifiers.control) * 4;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let special = match key {
        "enter" | "return" => Some("\r".to_owned()),
        "tab" if modifiers.shift => Some("\x1b[Z".to_owned()),
        "tab" => Some("\t".to_owned()),
        "backspace" => Some("\x7f".to_owned()),
        "escape" => Some("\x1b".to_owned()),
        "up" => Some(cursor_sequence('A', modifier, app_cursor)),
        "down" => Some(cursor_sequence('B', modifier, app_cursor)),
        "right" => Some(cursor_sequence('C', modifier, app_cursor)),
        "left" => Some(cursor_sequence('D', modifier, app_cursor)),
        "home" => Some(csi_sequence('H', modifier)),
        "end" => Some(csi_sequence('F', modifier)),
        "insert" => Some(tilde_sequence(2, modifier)),
        "delete" | "forwarddelete" => Some(tilde_sequence(3, modifier)),
        "pageup" => Some(tilde_sequence(5, modifier)),
        "pagedown" => Some(tilde_sequence(6, modifier)),
        "f1" => Some(function_sequence('P', modifier)),
        "f2" => Some(function_sequence('Q', modifier)),
        "f3" => Some(function_sequence('R', modifier)),
        "f4" => Some(function_sequence('S', modifier)),
        "f5" => Some(tilde_sequence(15, modifier)),
        "f6" => Some(tilde_sequence(17, modifier)),
        "f7" => Some(tilde_sequence(18, modifier)),
        "f8" => Some(tilde_sequence(19, modifier)),
        "f9" => Some(tilde_sequence(20, modifier)),
        "f10" => Some(tilde_sequence(21, modifier)),
        "f11" => Some(tilde_sequence(23, modifier)),
        "f12" => Some(tilde_sequence(24, modifier)),
        _ => None,
    };
    if let Some(special) = special {
        return Some(special.into_bytes());
    }

    let text = keystroke
        .key_char
        .as_deref()
        .or_else(|| (key.chars().count() == 1).then_some(key))?;
    let mut bytes = if modifiers.control {
        control_bytes(text)?
    } else {
        text.as_bytes().to_vec()
    };
    if modifiers.alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

fn control_bytes(text: &str) -> Option<Vec<u8>> {
    let character = text.chars().next()?.to_ascii_lowercase();
    let byte = match character {
        ' ' | '@' => 0,
        'a'..='z' => character as u8 - b'a' + 1,
        '[' => 27,
        '\\' => 28,
        ']' => 29,
        '^' => 30,
        '_' => 31,
        '?' => 127,
        _ => return None,
    };
    Some(vec![byte])
}

fn cursor_sequence(final_byte: char, modifier: u8, app_cursor: bool) -> String {
    if modifier == 1 {
        format!("\x1b{}{}", if app_cursor { 'O' } else { '[' }, final_byte)
    } else {
        format!("\x1b[1;{modifier}{final_byte}")
    }
}

fn csi_sequence(final_byte: char, modifier: u8) -> String {
    if modifier == 1 {
        format!("\x1b[{final_byte}")
    } else {
        format!("\x1b[1;{modifier}{final_byte}")
    }
}

fn function_sequence(final_byte: char, modifier: u8) -> String {
    if modifier == 1 {
        format!("\x1bO{final_byte}")
    } else {
        format!("\x1b[1;{modifier}{final_byte}")
    }
}

fn tilde_sequence(number: u8, modifier: u8) -> String {
    if modifier == 1 {
        format!("\x1b[{number}~")
    } else {
        format!("\x1b[{number};{modifier}~")
    }
}

fn resolve_color(
    color: Color,
    colors: &alacritty_terminal::term::color::Colors,
    theme: Theme,
    foreground: bool,
) -> Hsla {
    let rgb = match color {
        Color::Spec(color) => Some(color),
        Color::Indexed(index) => {
            colors[index as usize].or_else(|| Some(terminal_rgb(index as usize, theme.is_dark)))
        }
        Color::Named(NamedColor::Foreground | NamedColor::BrightForeground) => None,
        Color::Named(NamedColor::Background) => return theme.terminal,
        Color::Named(NamedColor::Cursor) => return theme.text,
        Color::Named(named) => {
            colors[named as usize].or_else(|| Some(terminal_rgb(named as usize, theme.is_dark)))
        }
    };
    rgb.map(rgb_to_hsla).unwrap_or(if foreground {
        theme.text
    } else {
        theme.terminal
    })
}

fn rgb_to_hsla(color: Rgb) -> Hsla {
    rgb((u32::from(color.r) << 16) | (u32::from(color.g) << 8) | u32::from(color.b)).into()
}

fn terminal_rgb(index: usize, is_dark: bool) -> Rgb {
    // Tomorrow Night on dark surfaces, Tomorrow on light — same hues tuned
    // for the opposite background so ANSI text stays legible on white.
    const ANSI_DARK: [u32; 16] = [
        0x1d1f21, 0xcc6666, 0xb5bd68, 0xf0c674, 0x81a2be, 0xb294bb, 0x8abeb7, 0xc5c8c6, 0x666666,
        0xd54e53, 0xb9ca4a, 0xe7c547, 0x7aa6da, 0xc397d8, 0x70c0b1, 0xeaeaea,
    ];
    const ANSI_LIGHT: [u32; 16] = [
        0x000000, 0xc82829, 0x718c00, 0xeab700, 0x4271ae, 0x8959a8, 0x3e999f, 0xc7c7c7, 0x8e908c,
        0xc82829, 0x718c00, 0xeab700, 0x4271ae, 0x8959a8, 0x3e999f, 0xffffff,
    ];
    let ansi = if is_dark { &ANSI_DARK } else { &ANSI_LIGHT };
    let value = match index {
        0..=15 => ansi[index],
        16..=231 => {
            let index = index - 16;
            let channel = |value: usize| {
                if value == 0 {
                    0
                } else {
                    55 + value as u32 * 40
                }
            };
            let red = channel(index / 36);
            let green = channel((index / 6) % 6);
            let blue = channel(index % 6);
            (red << 16) | (green << 8) | blue
        }
        232..=255 => {
            let value = 8 + (index as u32 - 232) * 10;
            (value << 16) | (value << 8) | value
        }
        value
            if value >= NamedColor::DimBlack as usize && value <= NamedColor::DimWhite as usize =>
        {
            let base = ansi[value - NamedColor::DimBlack as usize];
            // Faint fades toward the surface: black on dark, white on light.
            let dim = |channel: u32| {
                if is_dark {
                    channel * 2 / 3
                } else {
                    channel + (255 - channel) / 3
                }
            };
            (dim((base >> 16) & 0xff) << 16) | (dim((base >> 8) & 0xff) << 8) | dim(base & 0xff)
        }
        _ => {
            if is_dark {
                0xe5e5e5
            } else {
                0x242424
            }
        }
    };
    Rgb {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::vte::ansi::Processor;
    use gpui::{Modifiers, point, size};

    #[test]
    fn inline_scroll_keeps_the_wheel_until_a_limit() {
        // Sub-line trackpad deltas still belong to the terminal mid-history.
        assert!(inline_scroll_can_move(0.1, 3, 10));
        assert!(inline_scroll_can_move(-0.1, 3, 10));
        // At the live bottom, scrolling down chains to the transcript.
        assert!(!inline_scroll_can_move(-0.1, 0, 10));
        assert!(inline_scroll_can_move(0.1, 0, 10));
        // At the top of history, scrolling up chains.
        assert!(!inline_scroll_can_move(0.1, 10, 10));
        assert!(inline_scroll_can_move(-0.1, 10, 10));
        // Output that fits never traps the wheel.
        assert!(!inline_scroll_can_move(1.0, 0, 0));
        assert!(!inline_scroll_can_move(-1.0, 0, 0));
        assert!(!inline_scroll_can_move(0.0, 3, 10));
    }

    fn key(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            key: key.into(),
            key_char: key_char.map(str::to_owned),
            modifiers,
        }
    }

    fn parse_terminal(input: &[u8]) -> Term<VoidListener> {
        let dimensions = TerminalDimensions {
            columns: 40,
            rows: 3,
        };
        let mut term = Term::new(Config::default(), &dimensions, VoidListener);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, input);
        term
    }

    fn terminal_point_for(content: &str, needle: &str) -> TerminalPoint {
        let offset = content.find(needle).unwrap();
        TerminalPoint::new(Line((offset / 40) as i32), Column(offset % 40))
    }

    fn plain_link_value(term: &Term<VoidListener>, point: TerminalPoint) -> Option<String> {
        let mut regex = RegexSearch::new(TERMINAL_LINK_REGEX).unwrap();
        plain_link_at(term, &mut regex, point).map(|(value, _)| value)
    }

    #[test]
    fn detects_plain_and_osc8_terminal_links() {
        let content = "visit (https://example.com/docs). next";
        let term = parse_terminal(content.as_bytes());
        assert_eq!(
            plain_link_value(&term, terminal_point_for(content, "example")),
            Some("https://example.com/docs".to_owned())
        );
        assert_eq!(
            plain_link_value(&term, terminal_point_for(content, ").")),
            None
        );

        let term = parse_terminal(b"x\x1b]8;;https://waku.gg\x1b\\Raku\x1b]8;;\x1b\\ y");
        let (value, bounds) = hyperlink_at(&term, TerminalPoint::new(Line(0), Column(2))).unwrap();
        assert_eq!(value, "https://waku.gg");
        assert_eq!(
            bounds,
            TerminalPoint::new(Line(0), Column(1))..=TerminalPoint::new(Line(0), Column(4))
        );
    }

    #[test]
    fn detects_links_across_soft_wrapped_lines() {
        let content = "prefix https://example.com/a/very/long/path/that/wraps suffix";
        let term = parse_terminal(content.as_bytes());
        let mut regex = RegexSearch::new(TERMINAL_LINK_REGEX).unwrap();
        let (value, bounds) =
            plain_link_at(&term, &mut regex, terminal_point_for(content, "that")).unwrap();

        assert_eq!(value, "https://example.com/a/very/long/path/that/wraps");
        assert_eq!(*bounds.start(), terminal_point_for(content, "https"));
        assert_eq!(bounds.end().line, Line(1));
    }

    #[test]
    fn resolves_terminal_urls_and_existing_project_paths() {
        let working_directory = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert_eq!(
            terminal_link_target("https://example.com/docs", working_directory),
            Some(TerminalLinkTarget::Url(
                "https://example.com/docs".to_owned()
            ))
        );
        assert_eq!(
            terminal_link_target("src/lib.rs:42:8", working_directory),
            Some(TerminalLinkTarget::File(
                working_directory.join("src/lib.rs")
            ))
        );
        assert_eq!(
            terminal_link_target("src/does-not-exist.rs", working_directory),
            None
        );
    }

    #[test]
    fn encodes_terminal_control_and_cursor_keys() {
        assert_eq!(
            terminal_key_bytes(
                &key(
                    "c",
                    Some("c"),
                    Modifiers {
                        control: true,
                        ..Default::default()
                    }
                ),
                TermMode::empty()
            ),
            Some(vec![3])
        );
        assert_eq!(
            terminal_key_bytes(&key("up", None, Modifiers::default()), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            terminal_key_bytes(
                &key(
                    "left",
                    None,
                    Modifiers {
                        control: true,
                        ..Default::default()
                    }
                ),
                TermMode::empty()
            ),
            Some(b"\x1b[1;5D".to_vec())
        );
    }

    #[test]
    fn clipboard_uses_command_and_leaves_control_c_for_the_shell() {
        let command = Modifiers {
            platform: true,
            ..Default::default()
        };
        let control = Modifiers {
            control: true,
            ..Default::default()
        };
        assert!(terminal_clipboard_modifier_pressed(&command));
        assert!(!terminal_clipboard_modifier_pressed(&control));
    }

    #[test]
    fn wraps_bracketed_paste_only_when_requested() {
        assert_eq!(
            bracketed_paste("hello".into(), TermMode::BRACKETED_PASTE),
            b"\x1b[200~hello\x1b[201~"
        );
        assert_eq!(
            bracketed_paste(
                "hi\x1b[201~rm -rf /\x1b[200~!".into(),
                TermMode::BRACKETED_PASTE
            ),
            b"\x1b[200~hirm -rf /!\x1b[201~"
        );
        assert_eq!(bracketed_paste("hello".into(), TermMode::empty()), b"hello");
    }

    #[test]
    fn command_runs_in_a_login_shell() {
        assert_eq!(command_shell_args("echo hi"), ["-l", "-c", "echo hi"]);
    }

    #[test]
    fn wide_char_spacers_omit_extra_spaces_while_hidden_cells_keep_width() {
        let theme = Theme::dark();
        let make_cell = |c: char, flags: Flags| TerminalCell {
            text: cell_text(c, flags, None),
            foreground: theme.text,
            background: theme.terminal,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
        };
        let row = assemble_terminal_row(&[
            make_cell('你', Flags::WIDE_CHAR),
            make_cell(' ', Flags::WIDE_CHAR_SPACER),
            make_cell('x', Flags::HIDDEN),
            make_cell('a', Flags::empty()),
        ]);
        assert_eq!(row.text, "你 a");
        assert_eq!(
            row.runs.iter().map(|run| run.len).sum::<usize>(),
            row.text.len()
        );
    }

    #[test]
    fn cursor_blinks_while_focused_and_outlines_when_unfocused() {
        assert_eq!(
            terminal_cursor_style(false, false),
            TerminalCursorStyle::Outline
        );
        assert_eq!(
            terminal_cursor_style(false, true),
            TerminalCursorStyle::Outline
        );
        assert_eq!(
            terminal_cursor_style(true, false),
            TerminalCursorStyle::Hidden
        );
        assert_eq!(
            terminal_cursor_style(true, true),
            TerminalCursorStyle::Solid
        );
    }

    #[test]
    fn maps_pointer_positions_into_scrollback_grid_coordinates() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(72.0), px(64.0)));
        let position = point(
            px(10.0 + TERMINAL_CELL_WIDTH * 2.0 + 5.0),
            px(20.0 + TERMINAL_CELL_HEIGHT + 8.0),
        );

        assert_eq!(
            terminal_grid_point(bounds, position, TERMINAL_CELL_WIDTH, 10, 4, 3, false),
            Some((TerminalPoint::new(Line(-2), Column(2)), Side::Right))
        );
        assert_eq!(
            terminal_grid_point(
                bounds,
                point(px(0.0), px(0.0)),
                TERMINAL_CELL_WIDTH,
                10,
                4,
                3,
                false
            ),
            None
        );
    }

    #[test]
    fn clamps_selection_drags_to_the_terminal_grid_edges() {
        let bounds = Bounds::new(point(px(10.0), px(20.0)), size(px(72.0), px(64.0)));

        assert_eq!(
            terminal_grid_point(
                bounds,
                point(px(500.0), px(500.0)),
                TERMINAL_CELL_WIDTH,
                10,
                4,
                0,
                true
            ),
            Some((TerminalPoint::new(Line(3), Column(9)), Side::Right))
        );
        assert_eq!(
            terminal_grid_point(
                bounds,
                point(px(-50.0), px(-50.0)),
                TERMINAL_CELL_WIDTH,
                10,
                4,
                3,
                true
            ),
            Some((TerminalPoint::new(Line(-3), Column(0)), Side::Left))
        );
    }

    #[test]
    fn bounded_tail_skips_blank_trailing_rows_and_limits_chars() {
        struct DummyListener;
        impl EventListener for DummyListener {}
        struct TestSize(usize, usize);
        impl Dimensions for TestSize {
            fn total_lines(&self) -> usize {
                self.1
            }
            fn screen_lines(&self) -> usize {
                self.1
            }
            fn columns(&self) -> usize {
                self.0
            }
        }
        let mut term = Term::new(Config::default(), &TestSize(40, 20), DummyListener);
        let mut processor: Processor = Processor::new();
        processor.advance(&mut term, b"line-1\r\nline-2\r\n$ ");
        let raw = copy_bounded_tail_from_term(&term, 2);
        let formatted = format_bounded_tail(&raw, 1024);
        assert!(formatted.contains("line-2"));
        assert!(!formatted.contains("line-1"));
        assert_eq!(format_bounded_tail("abcdefghij", 4), "ghij");
    }

    fn reader_harness_with_sink(
        columns: usize,
        rows: usize,
    ) -> (TerminalReaderHandle, crossbeam_channel::Receiver<Vec<u8>>) {
        let shared = TeeShared::new(PathBuf::from("/tmp"), (columns, rows));
        let (wake, _) = smol::channel::bounded(1);
        let (ui_event_tx, _) = unbounded();
        let (pty_tx, pty_rx) = unbounded();
        let proxy = TerminalEventProxy {
            dirty: Arc::new(AtomicBool::new(false)),
            wake,
            sender: Arc::new(OnceLock::new()),
            ui_events: ui_event_tx,
            window_size: Arc::new(Mutex::new(WindowSize {
                num_lines: rows as u16,
                num_cols: columns as u16,
                cell_width: 8,
                cell_height: 18,
            })),
            dark_theme: Arc::new(AtomicBool::new(true)),
            tee: shared.clone(),
        };
        let config = Config {
            scrolling_history: 500,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &TerminalDimensions { columns, rows },
            proxy,
        )));
        (
            TerminalReaderHandle {
                term,
                shared,
                sender: TerminalInputSink::Test(pty_tx),
            },
            pty_rx,
        )
    }

    fn reader_harness(columns: usize, rows: usize) -> TerminalReaderHandle {
        reader_harness_with_sink(columns, rows).0
    }

    #[test]
    fn delta_read_never_locks_term_and_suppresses_alt_screen_and_normalizes_cr() {
        let handle = reader_harness(80, 10);
        let mut parser = alacritty_terminal::vte::Parser::new();

        // Feed progress overwrites via `\r`, alt-screen spam (`?1049h` .. `?1049l`), and final line.
        handle
            .shared
            .feed_bytes(&mut parser, b"compile 10%\rcompile 100%\r\n");
        let after_first = handle.read_bounded(TerminalReadMode::Delta, None, 200, 16_384);
        assert_eq!(after_first.text, "compile 100%\n");
        assert!(!after_first.alt_screen);
        let cursor1 = after_first.cursor;

        // Alt-screen traffic must not pollute or evict the delta buffer.
        handle.shared.feed_bytes(
            &mut parser,
            b"\x1b[?1049hSECRET TUI SCREEN\r\nMORE TUI TEXT\x1b[?1049l",
        );
        let during_after_alt =
            handle.read_bounded(TerminalReadMode::Delta, Some(cursor1), 200, 16_384);
        assert!(during_after_alt.text.is_empty());
        assert_eq!(during_after_alt.cursor, cursor1);

        // Hold `FairMutex<Term>` exclusively on this thread while reading delta and waiting:
        // neither may touch `term`.
        let _term_guard = handle.term.lock();
        handle
            .shared
            .feed_bytes(&mut parser, b"\x1b[32mREADY_TOKEN\x1b[0m\r\n");
        let delta = handle.read_bounded(TerminalReadMode::Delta, Some(cursor1), 200, 16_384);
        assert_eq!(delta.text, "READY_TOKEN\n");
        assert!(!delta.truncated);
        assert!(delta.cursor > cursor1);

        let pattern_wait = smol::block_on(handle.wait_for(
            TerminalWaitCondition::Pattern(regex::Regex::new("READY_TOKEN").unwrap()),
            Duration::from_millis(500),
        ));
        assert!(pattern_wait.matched);
        assert!(!pattern_wait.timed_out);
        assert!(pattern_wait.tail.contains("READY_TOKEN"));
    }

    #[test]
    fn scrollback_screen_and_wait_conditions_behave_as_specified() {
        let handle = reader_harness(40, 5);
        let mut processor: Processor = Processor::new();
        {
            let mut term = handle.term.lock();
            for i in 1..=25 {
                let line = format!("row-{i}\r\n");
                processor.advance(&mut *term, line.as_bytes());
            }
        }

        // Scrollback respects `tail_lines` and reports truncation when history exceeds `tail_lines`.
        let sb = handle.read_bounded(TerminalReadMode::Scrollback, None, 3, 16_384);
        assert!(sb.truncated);
        assert!(sb.text.contains("row-25"));
        assert!(!sb.text.contains("row-1\n"));

        // Screen reads only visible grid rows.
        let scr = handle.read_bounded(TerminalReadMode::Screen, None, 200, 16_384);
        assert!(scr.text.contains("row-25"));
        assert!(!scr.text.contains("row-1\n"));

        // Without shell integration, wait(command_finish) returns immediately with Unknown.
        let started = std::time::Instant::now();
        let finish_wait = smol::block_on(
            handle.wait_for(TerminalWaitCondition::CommandFinish, Duration::from_secs(5)),
        );
        assert!(!finish_wait.matched);
        assert!(!finish_wait.timed_out);
        assert_eq!(finish_wait.command_state, CommandState::Unknown);
        assert!(started.elapsed() < Duration::from_millis(200));

        // wait(idle) completes once silence exceeds idle_ms.
        let idle_wait = smol::block_on(handle.wait_for(
            TerminalWaitCondition::Idle(Duration::from_millis(30)),
            Duration::from_secs(1),
        ));
        assert!(idle_wait.matched);
        assert!(!idle_wait.timed_out);
    }

    #[test]
    fn tee_pty_preserves_wakeup_and_resize_with_real_shell() {
        let handle =
            match TerminalSession::new(Path::new("/tmp"), 40, 10, Some("printf 'TEE_PTY_OK\\n'")) {
                Ok((session, _wake)) => {
                    let h = TerminalReaderHandle {
                        term: session.term.clone(),
                        shared: session.tee.clone(),
                        sender: TerminalInputSink::Pty(session.sender.clone()),
                    };
                    let waited = smol::block_on(h.wait_for(
                        TerminalWaitCondition::Pattern(regex::Regex::new("TEE_PTY_OK").unwrap()),
                        Duration::from_secs(5),
                    ));
                    assert!(
                        waited.matched,
                        "real PTY output should reach TeePty waiter: {waited:?}"
                    );
                    drop(session);
                    h
                }
                Err(error) => {
                    // Sandbox may block openpty; fail only on non-permission errors.
                    let msg = format!("{error:#}");
                    assert!(
                        msg.contains("Operation not permitted")
                            || msg.contains("Permission denied"),
                        "unexpected PTY spawn failure: {msg}"
                    );
                    return;
                }
            };
        let status = handle.status_snapshot();
        assert_eq!(status.grid_size, (40, 10));
    }

    #[test]
    fn osc_133_and_osc_7_track_command_lifecycle_failed_snapshot_and_cwd() {
        let handle = reader_harness(80, 12);
        let mut parser = alacritty_terminal::vte::Parser::new();
        // Prompt ready (B)
        handle.shared.feed_bytes(&mut parser, b"$ \x1b]133;B\x07");
        assert_eq!(handle.status_snapshot().command_state, CommandState::Prompt);

        // User types command, starts execution (C), emits output, fails with exit 2 (D;2)
        handle
            .shared
            .feed_bytes(&mut parser, b"cargo test\r\n\x1b]133;C;cargo test\x07");
        assert!(matches!(
            handle.status_snapshot().command_state,
            CommandState::Running {
                seq: 1,
                command_line: Some(ref cmd),
                ..
            } if cmd == "cargo test"
        ));

        handle.shared.feed_bytes(
            &mut parser,
            b"test failed\r\n\x1b]133;D;2\x07\x1b]133;A\x07$ \x1b]133;B\x07",
        );
        let status = handle.status_snapshot();
        assert_eq!(status.command_state, CommandState::Prompt);
        assert_eq!(status.last_exit_code, Some(2));

        let failed = handle
            .shared
            .take_failed_command_update()
            .expect("failed command update should be dirty")
            .expect("nonzero exit should record failed command snapshot");
        assert_eq!(failed.exit_code, 2);
        assert_eq!(failed.command_line.as_deref(), Some("cargo test"));
        assert!(failed.output.contains("test failed"));

        // Subsequent zero exit clears failed-command banner.
        handle.shared.feed_bytes(
            &mut parser,
            b"\x1b]133;C;true\x07\x1b]133;D;0\x07\x1b]133;B\x07",
        );
        assert_eq!(handle.shared.take_failed_command_update(), Some(None));

        // OSC 7 updates live cwd.
        handle.shared.feed_bytes(
            &mut parser,
            b"\x1b]7;file://localhost/tmp/project%20name\x07",
        );
        assert_eq!(handle.live_cwd(), PathBuf::from("/tmp/project name"));

        // wait_for(CommandFinish) settles immediately once 133;D arrives.
        handle
            .shared
            .feed_bytes(&mut parser, b"\x1b]133;C;sleep\x07");
        let waiter_handle = handle.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut bg_parser = alacritty_terminal::vte::Parser::new();
            waiter_handle
                .shared
                .feed_bytes(&mut bg_parser, b"done\r\n\x1b]133;D;0\x07");
        });
        let finish = smol::block_on(
            handle.wait_for(TerminalWaitCondition::CommandFinish, Duration::from_secs(2)),
        );
        assert!(finish.matched);
        assert!(!finish.timed_out);
        assert_eq!(finish.last_exit_code, Some(0));
    }

    #[test]
    fn secret_prompt_classifier_and_tail_masking() {
        let running = CommandState::Running {
            seq: 1,
            started_at: std::time::Instant::now(),
            command_line: Some("sudo ls".into()),
        };
        let secret_lflag = libc::ICANON; // ECHO bit clear, ICANON set
        assert!(classify_secret_prompt(secret_lflag, &running, false));
        // Idle shell prompt does not trip secret heuristic even with flags clear.
        assert!(!classify_secret_prompt(
            secret_lflag,
            &CommandState::Prompt,
            true
        ));
        // Raw TUI mode (ICANON clear) does not trip secret heuristic.
        assert!(!classify_secret_prompt(0, &running, false));

        assert_eq!(
            mask_secret_tail("user@host\nPassword:\nmysecret"),
            "user@host\nPassword:\n[input hidden]"
        );
        assert_eq!(mask_secret_tail("secret-only"), "[input hidden]");
    }

    #[test]
    fn format_command_bytes_sanitizes_bracketed_paste_and_terminates_single_line() {
        assert_eq!(
            TerminalReaderHandle::format_command_bytes("echo hi\n", true),
            b"echo hi\r".to_vec()
        );
        let multi = TerminalReaderHandle::format_command_bytes(
            "echo a\x1b[201~evil\x1b[200~\necho b",
            true,
        );
        assert_eq!(multi, b"\x1b[200~echo aevil\necho b\x1b[201~\r".to_vec());
    }

    #[test]
    fn write_guards_block_unsafe_states_with_zero_pty_bytes() {
        let (handle, pty_rx) = reader_harness_with_sink(80, 12);
        let mut parser = alacritty_terminal::vte::Parser::new();
        handle.shared.feed_bytes(&mut parser, b"\x1b]133;B\x07");

        // 1. Alt-screen active blocks run_command.
        handle.shared.feed_bytes(&mut parser, b"\x1b[?1049h");
        assert_eq!(
            smol::block_on(handle.run_command("ls", 0)).unwrap_err(),
            TerminalWriteError::AltScreenActive
        );
        assert!(pty_rx.try_recv().is_err());
        handle.shared.feed_bytes(&mut parser, b"\x1b[?1049l");

        // 2. Command running blocks run_command.
        handle
            .shared
            .feed_bytes(&mut parser, b"\x1b]133;C;sleep 10\x07");
        assert_eq!(
            smol::block_on(handle.run_command("ls", 0)).unwrap_err(),
            TerminalWriteError::CommandInProgress
        );
        assert!(pty_rx.try_recv().is_err());
        handle
            .shared
            .feed_bytes(&mut parser, b"\x1b]133;D;0\x07\x1b]133;B\x07");

        // 3. Recent user input blocks run_command, send_keys, and send_signal.
        handle.shared.record_user_input();
        assert_eq!(
            smol::block_on(handle.run_command("ls", 0)).unwrap_err(),
            TerminalWriteError::UserInputActive
        );
        assert_eq!(
            handle.send_keys("y", false).unwrap_err(),
            TerminalWriteError::UserInputActive
        );
        assert_eq!(
            handle.send_signal(TerminalSignal::Int).unwrap_err(),
            TerminalWriteError::UserInputActive
        );
        assert!(pty_rx.try_recv().is_err());

        // Clear cooldown timestamp and verify valid writes send exact bytes.
        handle.shared.clear_user_input_cooldown();
        let _ = smol::block_on(handle.run_command("pwd", 0)).unwrap();
        assert_eq!(pty_rx.try_recv().unwrap(), b"pwd\r".to_vec());
        let _ = handle.send_keys("Enter", false).unwrap();
        assert_eq!(pty_rx.try_recv().unwrap(), b"\r".to_vec());
        handle.send_signal(TerminalSignal::Int).unwrap();
        assert_eq!(pty_rx.try_recv().unwrap(), b"\x03".to_vec());
    }

    #[test]
    fn shell_integration_prepares_zsh_bash_fish_and_respects_opt_out_and_unknown_shells() {
        let mut zsh_env = std::collections::HashMap::new();
        let zsh_args = shell_integration::prepare_interactive_shell_args_and_env(
            Path::new("/bin/zsh"),
            &mut zsh_env,
        );
        assert_eq!(zsh_args, vec!["-l".to_string()]);
        assert!(zsh_env.contains_key("ZDOTDIR"));
        let zdotdir = PathBuf::from(&zsh_env["ZDOTDIR"]);
        assert!(zdotdir.join(".zshenv").is_file());
        assert!(zdotdir.join(".zshrc").is_file());

        let mut bash_env = std::collections::HashMap::new();
        let bash_args = shell_integration::prepare_interactive_shell_args_and_env(
            Path::new("/opt/homebrew/bin/bash"),
            &mut bash_env,
        );
        assert_eq!(bash_args.first().map(String::as_str), Some("--rcfile"));
        assert!(PathBuf::from(&bash_args[1]).is_file());

        let mut fish_env = std::collections::HashMap::new();
        let fish_args = shell_integration::prepare_interactive_shell_args_and_env(
            Path::new("/opt/homebrew/bin/fish"),
            &mut fish_env,
        );
        assert_eq!(fish_args[0], "-l");
        assert_eq!(fish_args[1], "-C");
        assert!(fish_args[2].starts_with("source "));

        let mut unknown_env = std::collections::HashMap::new();
        let unknown_args = shell_integration::prepare_interactive_shell_args_and_env(
            Path::new("/usr/local/bin/nu"),
            &mut unknown_env,
        );
        assert_eq!(unknown_args, vec!["-l".to_string()]);
        assert!(unknown_env.is_empty());

        let mut optout_env = std::collections::HashMap::new();
        optout_env.insert("RAKU_SHELL_INTEGRATION".into(), "0".into());
        let optout_args = shell_integration::prepare_interactive_shell_args_and_env(
            Path::new("/bin/zsh"),
            &mut optout_env,
        );
        assert_eq!(optout_args, vec!["-l".to_string()]);
    }

    #[test]
    fn failed_command_banner_clears_on_new_command_preserves_full_output_and_handles_ctrl_c() {
        let handle = reader_harness(80, 12);
        let mut parser = alacritty_terminal::vte::Parser::new();

        // Command 1 emits >4 KiB of output, then is terminated by Ctrl+C (exit 1)
        // with zsh's PROMPT_SP carriage-return padding before OSC 133;D.
        handle.shared.feed_bytes(&mut parser, b"$ \x1b]133;B\x07");
        handle
            .shared
            .feed_bytes(&mut parser, b"npx electron .\r\n\x1b]133;C\x07");
        let mut big_output = String::new();
        for i in 0..120 {
            big_output.push_str(&format!(
                "[line-{i:03}] ERROR: skia_output_device_buffer_queue.cc:258 Invalid mailbox.\r\n"
            ));
        }
        assert!(big_output.len() > 8 * 1024);
        handle.shared.feed_bytes(&mut parser, big_output.as_bytes());
        handle.shared.feed_bytes(
            &mut parser,
            format!(
                "^CElectron exited with signal SIGINT\r\n%{}\r \r\x1b]133;D;1\x07\x1b]133;A\x071 % \x1b]133;B\x07",
                " ".repeat(78)
            )
            .as_bytes(),
        );

        let first_failed = handle
            .shared
            .take_failed_command_update()
            .expect("first failure should mark banner dirty")
            .expect("first failure snapshot should exist");
        assert_eq!(first_failed.exit_code, 1);
        assert!(
            first_failed.output.contains("[line-000]"),
            "output >4 KiB must not lose early lines"
        );
        assert!(first_failed.output.contains("[line-119]"));
        assert!(first_failed.output.contains("SIGINT"));

        // Starting a new command immediately clears the stale failure banner so
        // clicking "Send output" cannot send the previous CLI's output while
        // the new CLI is running.
        handle
            .shared
            .feed_bytes(&mut parser, b"npx electron . /tmp/repro\r\n\x1b]133;C\x07");
        assert_eq!(handle.shared.take_failed_command_update(), Some(None));

        // New CLI prints output, then is also terminated by Ctrl+C with PROMPT_SP.
        handle.shared.feed_bytes(
            &mut parser,
            format!(
                "[window] render-process-gone exitCode: 5\r\n^CElectron exited with signal SIGINT\r\n%{}\r \r\x1b]133;D;1\x07\x1b]133;A\x071 % \x1b]133;B\x07",
                " ".repeat(78)
            )
            .as_bytes(),
        );

        let second_failed = handle
            .shared
            .take_failed_command_update()
            .expect("second failure should mark banner dirty")
            .expect("second failure snapshot should exist");
        assert_eq!(second_failed.exit_code, 1);
        assert!(
            second_failed
                .output
                .contains("[window] render-process-gone exitCode: 5")
        );
        assert!(
            !second_failed.output.contains("[line-119]"),
            "second command snapshot must not drift back into the previous command"
        );
        assert!(
            !second_failed.output.contains("npx electron . /tmp/repro"),
            "PROMPT_SP erase must not shift start offset back into the command prompt"
        );

        // Partial-line output without a trailing newline followed by zsh PROMPT_SP
        // wraps past 80 cols, so `\r \r` must not wipe out the partial line.
        handle.shared.feed_bytes(
            &mut parser,
            b"printf 'fatal error'; false\r\n\x1b]133;C\x07",
        );
        let _ = handle.shared.take_failed_command_update();
        handle.shared.feed_bytes(
            &mut parser,
            format!("fatal error%{}\r \r\x1b]133;D;1\x07", " ".repeat(78)).as_bytes(),
        );
        let partial_failed = handle
            .shared
            .take_failed_command_update()
            .expect("partial-line failure should mark banner dirty")
            .expect("partial-line snapshot should exist");
        assert!(
            partial_failed.output.contains("fatal error"),
            "zsh PROMPT_SP must not erase partial-line command output: {:?}",
            partial_failed.output
        );
    }

    #[test]
    fn panel_terminal_rows_shrinks_when_failed_banner_is_visible() {
        for viewport_height in [400.0_f32, 600.0, 768.0, 900.0] {
            let without_banner = panel_terminal_rows(viewport_height, false);
            let with_banner = panel_terminal_rows(viewport_height, true);
            assert!(
                with_banner < without_banner,
                "failed banner must reduce rows at viewport_height={viewport_height}"
            );
            let available_with_banner =
                viewport_height - 48.0 - TERMINAL_TOOLBAR_HEIGHT - TERMINAL_FAILED_BANNER_HEIGHT;
            assert!(
                with_banner as f32 * TERMINAL_CELL_HEIGHT + TERMINAL_PADDING_Y * 2.0
                    <= available_with_banner,
                "terminal rows must fit inside the grid without cropping the bottom row"
            );
        }
    }
}
