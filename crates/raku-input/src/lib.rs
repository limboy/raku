#[macro_use]
extern crate raku_protocol;

pub mod text_field;
pub use text_field::TextField;

use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle, DispatchPhase, Element,
    ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, GlobalElementId, Hsla, InspectorElementId, IntoElement, KeyBinding, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point,
    ScrollHandle, SharedString, StyledText, Subscription, Task, TextLayout, TextRun,
    UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, prelude::*, px, size,
};
use raku_client::composer_complete::PromptToken;
use raku_md::highlight::{self, Lang, TokenClass};
use raku_md::selection::{SelectionGranularity, word_range as md_word_range};
use raku_ui::platform::{LookUpRequest, utf8_offset_to_utf16, utf16_offset_to_utf8};
use raku_ui::ui::menu::{ContextMenuHandle, MenuItem, context_menu};
use raku_ui::ui::scrollbar::{self, ScrollbarState};
use unicode_segmentation::UnicodeSegmentation;

use raku_ui::theme::{Theme, sp};

actions!(
    composer,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Home,
        End,
        LineStart,
        LineEnd,
        ParagraphStart,
        ParagraphEnd,
        ParagraphBackward,
        ParagraphForward,
        MoveToPreviousWord,
        MoveToNextWord,
        SelectToStart,
        SelectToEnd,
        SelectToLineStart,
        SelectToLineEnd,
        SelectToParagraphStart,
        SelectToParagraphEnd,
        SelectParagraphBackward,
        SelectParagraphForward,
        SelectToPreviousWord,
        SelectToNextWord,
        DeleteToLineStart,
        DeleteToLineEnd,
        DeleteToParagraphStart,
        DeleteToParagraphEnd,
        DeleteToPreviousWord,
        DeleteToNextWord,
        Paste,
        Cut,
        Copy,
        Undo,
        Redo,
        Enter,
        Newline,
        SubmitSteer,
        Clear,
    ]
);

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const CURSOR_BLINK_PAUSE: Duration = Duration::from_millis(300);

/// The full table, with the AppKit selector each chord answers to, is in
/// `docs/text-field-keys.md`.
pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, Some("TextInput")),
        KeyBinding::new("delete", Delete, Some("TextInput")),
        // Bindings match modifiers exactly, so an unbound shift chord would
        // swallow the keystroke; native fields treat it as a plain delete.
        KeyBinding::new("shift-backspace", Backspace, Some("TextInput")),
        KeyBinding::new("shift-delete", Delete, Some("TextInput")),
        KeyBinding::new("alt-backspace", DeleteToPreviousWord, Some("TextInput")),
        KeyBinding::new("alt-delete", DeleteToNextWord, Some("TextInput")),
        KeyBinding::new("left", Left, Some("TextInput")),
        KeyBinding::new("right", Right, Some("TextInput")),
        KeyBinding::new("up", Up, Some("TextInput")),
        KeyBinding::new("down", Down, Some("TextInput")),
        KeyBinding::new("shift-left", SelectLeft, Some("TextInput")),
        KeyBinding::new("shift-right", SelectRight, Some("TextInput")),
        // Shift extends by one rendered row, and past the first or last row it
        // reaches the field's own start or end the way a native field does.
        KeyBinding::new("shift-up", SelectUp, Some("TextInput")),
        KeyBinding::new("shift-down", SelectDown, Some("TextInput")),
        KeyBinding::new("alt-left", MoveToPreviousWord, Some("TextInput")),
        KeyBinding::new("alt-right", MoveToNextWord, Some("TextInput")),
        KeyBinding::new("alt-shift-left", SelectToPreviousWord, Some("TextInput")),
        KeyBinding::new("alt-shift-right", SelectToNextWord, Some("TextInput")),
        KeyBinding::new("secondary-a", SelectAll, Some("TextInput")),
        KeyBinding::new("secondary-v", Paste, Some("TextInput")),
        KeyBinding::new("secondary-c", Copy, Some("TextInput")),
        KeyBinding::new("secondary-x", Cut, Some("TextInput")),
        KeyBinding::new("secondary-z", Undo, Some("TextInput")),
        KeyBinding::new("secondary-shift-z", Redo, Some("TextInput")),
        KeyBinding::new("enter", Enter, Some("TextInput")),
        KeyBinding::new("shift-enter", Newline, Some("TextInput")),
        // Native field editors take ctrl-enter and alt-enter as a literal line
        // break where Enter itself would submit.
        KeyBinding::new("ctrl-enter", Newline, Some("TextInput")),
        KeyBinding::new("alt-enter", Newline, Some("TextInput")),
        // While a turn is running, Enter queues a follow-up; the platform's
        // primary modifier + Enter injects it when the provider supports it.
        KeyBinding::new("secondary-enter", SubmitSteer, Some("TextInput")),
        // Two-stage escape for fields that opt in via `clear_on_escape`:
        // the handler propagates when the field is empty (or not opted in),
        // and the keystroke falls through to the surface's own escape —
        // dismiss a popover, close the palette, cancel the turn.
        KeyBinding::new("escape", Clear, Some("TextInput")),
        // Home and End reach the document ends on macOS; the line ends live on
        // the cmd and emacs chords below.
        KeyBinding::new("home", Home, Some("TextInput")),
        KeyBinding::new("end", End, Some("TextInput")),
        KeyBinding::new("shift-home", SelectToStart, Some("TextInput")),
        KeyBinding::new("shift-end", SelectToEnd, Some("TextInput")),
        // cmd-backspace clears the line, not the whole field: a stray chord in
        // a long draft should cost one line, not the draft.
        KeyBinding::new("cmd-backspace", DeleteToLineStart, Some("TextInput")),
        KeyBinding::new("cmd-delete", DeleteToLineEnd, Some("TextInput")),
        KeyBinding::new("ctrl-h", Backspace, Some("TextInput")),
        KeyBinding::new("ctrl-d", Delete, Some("TextInput")),
        // Native macOS maps ctrl-backspace to a (decomposing) backspace and
        // ctrl-forward-delete to a plain forward delete; with shift held as
        // well the chord still deletes.
        KeyBinding::new("ctrl-backspace", Backspace, Some("TextInput")),
        KeyBinding::new("ctrl-delete", Delete, Some("TextInput")),
        KeyBinding::new("ctrl-shift-backspace", Backspace, Some("TextInput")),
        KeyBinding::new("ctrl-shift-delete", Delete, Some("TextInput")),
        // The emacs kills work on the logical line — `deleteToEndOfParagraph:`
        // in AppKit, the whole input line in readline — so a soft wrap does
        // not stop them; only cmd-backspace/cmd-delete are row-scoped.
        KeyBinding::new("ctrl-u", DeleteToParagraphStart, Some("TextInput")),
        KeyBinding::new("ctrl-k", DeleteToParagraphEnd, Some("TextInput")),
        // Emacs word motion and the ctrl-alt spelling of the word backspace.
        KeyBinding::new(
            "ctrl-alt-backspace",
            DeleteToPreviousWord,
            Some("TextInput"),
        ),
        KeyBinding::new("ctrl-alt-b", MoveToPreviousWord, Some("TextInput")),
        KeyBinding::new("ctrl-alt-f", MoveToNextWord, Some("TextInput")),
        KeyBinding::new("ctrl-alt-shift-b", SelectToPreviousWord, Some("TextInput")),
        KeyBinding::new("ctrl-alt-shift-f", SelectToNextWord, Some("TextInput")),
        KeyBinding::new("ctrl-b", Left, Some("TextInput")),
        KeyBinding::new("ctrl-f", Right, Some("TextInput")),
        // The vertical half of the emacs motion set, bound system-wide on
        // macOS and previously the only part of it missing here.
        KeyBinding::new("ctrl-p", Up, Some("TextInput")),
        KeyBinding::new("ctrl-n", Down, Some("TextInput")),
        KeyBinding::new("cmd-left", LineStart, Some("TextInput")),
        KeyBinding::new("cmd-right", LineEnd, Some("TextInput")),
        KeyBinding::new("cmd-up", Home, Some("TextInput")),
        KeyBinding::new("cmd-down", End, Some("TextInput")),
        // Like the kills, ctrl-a/ctrl-e are paragraph motion in AppKit
        // (`moveToBeginningOfParagraph:`, which stays put at a start); the row
        // ends belong to cmd-left/right. alt-up/alt-down are the stepping
        // pair (`moveParagraphBackward:`) that keeps going from a start.
        KeyBinding::new("ctrl-a", ParagraphStart, Some("TextInput")),
        KeyBinding::new("ctrl-e", ParagraphEnd, Some("TextInput")),
        KeyBinding::new("alt-up", ParagraphBackward, Some("TextInput")),
        KeyBinding::new("alt-down", ParagraphForward, Some("TextInput")),
        KeyBinding::new("shift-cmd-left", SelectToLineStart, Some("TextInput")),
        KeyBinding::new("shift-cmd-right", SelectToLineEnd, Some("TextInput")),
        KeyBinding::new("cmd-shift-up", SelectToStart, Some("TextInput")),
        KeyBinding::new("cmd-shift-down", SelectToEnd, Some("TextInput")),
        KeyBinding::new("ctrl-shift-a", SelectToParagraphStart, Some("TextInput")),
        KeyBinding::new("ctrl-shift-e", SelectToParagraphEnd, Some("TextInput")),
        KeyBinding::new("ctrl-shift-b", SelectLeft, Some("TextInput")),
        KeyBinding::new("ctrl-shift-f", SelectRight, Some("TextInput")),
        KeyBinding::new("ctrl-shift-p", SelectUp, Some("TextInput")),
        KeyBinding::new("ctrl-shift-n", SelectDown, Some("TextInput")),
        KeyBinding::new("alt-shift-up", SelectParagraphBackward, Some("TextInput")),
        KeyBinding::new("alt-shift-down", SelectParagraphForward, Some("TextInput")),
        // AppKit's ctrl-shift-left/right select to the row ends
        // (`moveToLeftEndOfLineAndModifySelection:`).
        KeyBinding::new("ctrl-shift-left", SelectToLineStart, Some("TextInput")),
        KeyBinding::new("ctrl-shift-right", SelectToLineEnd, Some("TextInput")),
    ]);
}

struct BlinkCursor {
    visible: bool,
    paused: bool,
    epoch: usize,
    _task: Task<()>,
}

impl BlinkCursor {
    fn new() -> Self {
        Self {
            visible: false,
            paused: false,
            epoch: 0,
            _task: Task::ready(()),
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.blink(self.epoch, cx);
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.epoch = 0;
        cx.notify();
    }

    fn visible(&self) -> bool {
        self.paused || self.visible
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        self.paused = true;
        self.visible = true;
        cx.notify();

        let epoch = self.next_epoch();
        self._task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CURSOR_BLINK_PAUSE).await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| {
                    this.paused = false;
                    this.blink(epoch, cx);
                });
            }
        });
    }

    fn next_epoch(&mut self) -> usize {
        self.epoch += 1;
        self.epoch
    }

    fn blink(&mut self, epoch: usize, cx: &mut Context<Self>) {
        if self.paused || epoch != self.epoch {
            self.visible = true;
            return;
        }

        self.visible = !self.visible;
        cx.notify();

        let epoch = self.next_epoch();
        self._task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| this.blink(epoch, cx));
            }
        });
    }
}

/// How long after the previous edit a new one may still coalesce into the
/// same undo step — Zed's transaction group interval.
const UNDO_GROUP_INTERVAL: Duration = Duration::from_millis(300);

/// Undo steps kept before the oldest fall off. Steps are whole coalesced
/// gestures, so this is far more editing than anyone steps back through.
const UNDO_HISTORY_CAP: usize = 1000;

/// One undo step: the text at `start` was `old` and is now `new`. Undoing
/// splices `old` back over `new`; redoing reverses that. A step grows in
/// place while a run of typing or deleting coalesces into it, so the stack
/// stays proportional to gestures, not keystrokes.
struct EditRecord {
    start: usize,
    old: String,
    new: String,
    /// Selection to restore when the step is undone.
    selection_before: Range<usize>,
    selection_reversed_before: bool,
    /// When the newest coalesced edit landed, bounding the group interval.
    edited_at: Instant,
    /// A sealed step never coalesces with later edits. Set at gesture
    /// boundaries: cut, paste, a completion insert, a finished composition.
    sealed: bool,
    /// An IME composition still underway, amended in place as the marked
    /// text changes so the whole entry undoes as one step.
    composing: bool,
    /// The field's atomic tokens before the step and after its newest edit,
    /// restored by undo and redo. Atoms are not text, so the splice alone
    /// cannot bring them back.
    atoms_before: Vec<PromptToken>,
    atoms_after: Vec<PromptToken>,
}

/// What undo or redo restores: content, selection, its direction, and atoms.
type HistoryStep = (String, Range<usize>, bool, Vec<PromptToken>);

#[derive(Default)]
struct EditHistory {
    undo: Vec<EditRecord>,
    redo: Vec<EditRecord>,
}

impl EditHistory {
    /// Record a splice of `new_text` over `range`, called with the content
    /// the splice has not yet been applied to. Coalesces with the newest
    /// step where the pair reads as one gesture: an insertion continuing at
    /// the end of an insertion, or a deletion extending a deletion run in
    /// either direction.
    #[allow(clippy::too_many_arguments)]
    fn record(
        &mut self,
        content: &str,
        range: &Range<usize>,
        new_text: &str,
        selection: Range<usize>,
        selection_reversed: bool,
        atoms: &[PromptToken],
        now: Instant,
    ) {
        // A whole-content replace (Replace All) arrives as one huge splice;
        // trimming the shared affixes stores only the span that changed.
        let (start, old, new) = trimmed_splice(content, range, new_text);
        if old.is_empty() && new.is_empty() {
            return;
        }
        self.redo.clear();
        if let Some(last) = self.undo.last_mut()
            && !last.sealed
            && !last.composing
            && now.duration_since(last.edited_at) < UNDO_GROUP_INTERVAL
        {
            // Typing run: this insertion continues where the last edit's text
            // ended, which also lets typing extend a replaced selection.
            if old.is_empty() && !last.new.is_empty() && start == last.start + last.new.len() {
                last.new.push_str(&new);
                last.edited_at = now;
                return;
            }
            if new.is_empty() && last.new.is_empty() && !last.old.is_empty() {
                // Backspace run: this deletion ends where the last one started.
                if start + old.len() == last.start {
                    last.start = start;
                    last.old.insert_str(0, &old);
                    last.edited_at = now;
                    return;
                }
                // Forward-delete run: this deletion starts where the last did.
                if start == last.start {
                    last.old.push_str(&old);
                    last.edited_at = now;
                    return;
                }
            }
        }
        self.push(EditRecord {
            start,
            old,
            new,
            selection_before: selection,
            selection_reversed_before: selection_reversed,
            edited_at: now,
            sealed: false,
            composing: false,
            atoms_before: atoms.to_vec(),
            atoms_after: atoms.to_vec(),
        });
    }

    /// Record an IME splice. The whole composition — every marked-text
    /// revision and the final commit — stays one step, amended in place.
    #[allow(clippy::too_many_arguments)]
    fn record_composition(
        &mut self,
        content: &str,
        range: &Range<usize>,
        new_text: &str,
        selection: Range<usize>,
        selection_reversed: bool,
        atoms: &[PromptToken],
        now: Instant,
    ) {
        self.redo.clear();
        if let Some(last) = self.undo.last_mut()
            && last.composing
        {
            let span = last.start..last.start + last.new.len();
            if range.start >= span.start && range.end <= span.end {
                last.new
                    .replace_range(range.start - last.start..range.end - last.start, new_text);
                last.edited_at = now;
                return;
            }
            // A splice outside the open composition should not happen; close
            // the step rather than corrupt it.
            last.composing = false;
            last.sealed = true;
        }
        self.push(EditRecord {
            start: range.start,
            old: content[range.clone()].to_owned(),
            new: new_text.to_owned(),
            selection_before: selection,
            selection_reversed_before: selection_reversed,
            edited_at: now,
            sealed: false,
            composing: true,
            atoms_before: atoms.to_vec(),
            atoms_after: atoms.to_vec(),
        });
    }

    /// Close the open composition step, if any. A canceled composition that
    /// nets no change records nothing.
    fn finalize_composition(&mut self) {
        if let Some(last) = self.undo.last_mut()
            && last.composing
        {
            last.composing = false;
            last.sealed = true;
            if last.old == last.new {
                self.undo.pop();
            }
        }
    }

    /// Stop later edits from coalescing into the newest step — a gesture
    /// boundary such as cut, paste, or a completion insert.
    fn seal(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.sealed = true;
        }
    }

    fn record_metadata(
        &mut self,
        caret: usize,
        selection: Range<usize>,
        selection_reversed: bool,
        before: Vec<PromptToken>,
        after: Vec<PromptToken>,
    ) {
        self.redo.clear();
        self.push(EditRecord {
            start: caret,
            old: String::new(),
            new: String::new(),
            selection_before: selection,
            selection_reversed_before: selection_reversed,
            edited_at: Instant::now(),
            sealed: true,
            composing: false,
            atoms_before: before,
            atoms_after: after,
        });
    }

    fn push(&mut self, record: EditRecord) {
        self.undo.push(record);
        if self.undo.len() > UNDO_HISTORY_CAP {
            let excess = self.undo.len() - UNDO_HISTORY_CAP;
            self.undo.drain(..excess);
        }
    }

    /// Apply the newest undo step to `content`, returning the restored
    /// content and the selection to show. The step must still verifiably
    /// describe `content`; on any mismatch the history is corrupt and is
    /// dropped whole rather than applied wrong.
    fn undo(&mut self, content: &str) -> Option<HistoryStep> {
        let record = self.undo.pop()?;
        let span = record.start..record.start + record.new.len();
        if content.get(span.clone()) != Some(record.new.as_str()) {
            self.undo.clear();
            self.redo.clear();
            return None;
        }
        let restored = [&content[..span.start], &record.old, &content[span.end..]].concat();
        let selection = record.selection_before.start.min(restored.len())
            ..record.selection_before.end.min(restored.len());
        let selection_reversed = record.selection_reversed_before;
        let atoms = record.atoms_before.clone();
        self.redo.push(record);
        Some((restored, selection, selection_reversed, atoms))
    }

    /// Reapply the newest undone step, with the caret after the re-applied
    /// text — where the original edit left it.
    fn redo(&mut self, content: &str) -> Option<HistoryStep> {
        let record = self.redo.pop()?;
        let span = record.start..record.start + record.old.len();
        if content.get(span.clone()) != Some(record.old.as_str()) {
            self.undo.clear();
            self.redo.clear();
            return None;
        }
        let applied = [&content[..span.start], &record.new, &content[span.end..]].concat();
        let caret = record.start + record.new.len();
        let atoms = record.atoms_after.clone();
        self.undo.push(record);
        Some((applied, caret..caret, false, atoms))
    }
}

/// The splice with its common affixes removed: where `range` in `content` is
/// replaced by `new_text`, the returned offset and (old, new) pair cover only
/// the bytes that actually differ. Keeps a whole-content replace from storing
/// two copies of the file when only a few spans changed.
fn trimmed_splice(content: &str, range: &Range<usize>, new_text: &str) -> (usize, String, String) {
    let old = &content[range.clone()];
    let prefix = common_prefix_len(old, new_text);
    let (old, new_text) = (&old[prefix..], &new_text[prefix..]);
    let suffix = common_suffix_len(old, new_text);
    (
        range.start + prefix,
        old[..old.len() - suffix].to_owned(),
        new_text[..new_text.len() - suffix].to_owned(),
    )
}

/// Bytes shared at the start of both strings, backed off to a character
/// boundary so a partially shared code point is not split.
fn common_prefix_len(a: &str, b: &str) -> usize {
    let mut len = a
        .as_bytes()
        .iter()
        .zip(b.as_bytes())
        .take_while(|(x, y)| x == y)
        .count();
    while !a.is_char_boundary(len) {
        len -= 1;
    }
    len
}

/// Bytes shared at the end of both strings. The shared bytes are identical,
/// so a boundary found in one is a boundary in the other.
fn common_suffix_len(a: &str, b: &str) -> usize {
    let mut len = a
        .as_bytes()
        .iter()
        .rev()
        .zip(b.as_bytes().iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    while !a.is_char_boundary(a.len() - len) {
        len -= 1;
    }
    len
}

#[derive(Clone)]
pub enum InputEvent {
    /// Enter — or, in a one-line field, the primary-modifier chord too. The
    /// content is delivered as-is and survives the submission; an owner that
    /// consumes what it submits (the composer) trims and clears itself.
    Submit(String),
    /// The field took focus. A file editor uses this to re-read its file, so
    /// clicking back into it picks up changes made on disk meanwhile.
    Focus,
    /// The text content actually changed. Parents that derive UI from the
    /// content — filter lists, draft state, dirty markers — react to this,
    /// never to raw notifies: the field also notifies for caret blinks and
    /// selection changes, and re-rendering an owner twice a second for a
    /// blinking caret is exactly the per-frame waste the field exists to
    /// contain.
    Edited,
    /// Backspace with nothing left to delete. Owners with something staged
    /// behind the field — the composer's attachments — listen for this;
    /// everyone else ignores it.
    BackspaceOnEmpty,
}

/// Clipboard payloads whose primary representation is an image or file list,
/// emitted instead of a text splice by fields that opted in via
/// [`TextInput::media_paste`]. The composer persists them and presents
/// them as attachment chips.
#[derive(Clone)]
pub struct MediaPaste(pub Vec<ClipboardEntry>);

/// Long text payload emitted by fields that opted in via
/// [`TextInput::set_text_snippet_paste`], presented as a staged text snippet card.
#[derive(Clone, Debug)]
pub struct TextSnippetPaste(pub String);

/// A complete Raku session link, staged only by the main composer.
#[derive(Clone, Debug)]
pub struct SessionLinkPaste(pub uuid::Uuid);

pub const PASTED_TEXT_LINE_THRESHOLD: usize = 10;
pub const PASTED_TEXT_CHAR_THRESHOLD: usize = 1000;

pub fn is_pasted_text_snippet(text: &str) -> bool {
    let line_count = text.lines().count();
    line_count >= PASTED_TEXT_LINE_THRESHOLD || text.chars().count() >= PASTED_TEXT_CHAR_THRESHOLD
}

pub fn pasted_text_title(text: &str) -> String {
    let first_line = text
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return tr!("composer.pasted_text");
    }
    let mut chars = first_line.chars();
    let truncated: String = chars.by_ref().take(28).collect();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

/// Respect the representation priority chosen by the source application.
/// Finder puts paths first (and a text fallback second), while screenshots put
/// an image first. Text-first clipboard content remains ordinary text paste.
fn media_paste_entries(clipboard: &ClipboardItem) -> Option<Vec<ClipboardEntry>> {
    if !matches!(
        clipboard.entries().first(),
        Some(ClipboardEntry::Image(_) | ClipboardEntry::ExternalPaths(_))
    ) {
        return None;
    }
    let entries = clipboard
        .entries()
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                ClipboardEntry::Image(_) | ClipboardEntry::ExternalPaths(_)
            )
        })
        .cloned()
        .collect::<Vec<_>>();
    (!entries.is_empty()).then_some(entries)
}

/// The web's input/textarea split, because it is the load-bearing one: a
/// single-line field never wraps — overlong text slides horizontally under a
/// clipped viewport, pasted breaks collapse to spaces, and Enter always
/// submits, keeping the content the way a find bar keeps its query — while a
/// multi-line field wraps, keeps pasted breaks, and gives vertical arrows to
/// the caret. Everything else a specialised field wants layers on through
/// explicit options ([`multi_line`](TextInput::multi_line),
/// [`submit_on_enter`](TextInput::submit_on_enter),
/// [`auto_height`](TextInput::auto_height),
/// [`media_paste`](TextInput::media_paste)) or a wrapper component.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FieldMode {
    #[default]
    SingleLine,
    MultiLine,
}

/// Normalise clipboard text for the field it lands in: a single-line field
/// collapses breaks to spaces, a multi-line field keeps them, with CRLF and
/// lone CR folded to the `\n` the layout shapes its lines on.
fn pasted_text_for_mode(mode: FieldMode, text: &str) -> String {
    match mode {
        FieldMode::SingleLine => text.replace(['\n', '\r'], " "),
        FieldMode::MultiLine => text.replace("\r\n", "\n").replace('\r', "\n"),
    }
}

/// Tallest an [`auto_height`](TextInput::auto_height) field grows before
/// its text scrolls under an overlay scrollbar instead of growing the card.
const AUTO_HEIGHT_MAX: Pixels = px(300.);
/// Shortest an [`auto_height`](TextInput::auto_height) field shrinks to:
/// one line of the default metrics.
const AUTO_HEIGHT_MIN: Pixels = px(24.);

/// The shared text engine under every box that takes typing — search inputs,
/// the address bar, file editors, and the composer wrapper: native macOS
/// editing and IME composition, grouped undo history, mouse selection, and
/// paint-only syntax colouring, specialised through config rather than forks.
pub struct TextInput {
    focus_handle: FocusHandle,
    mode: FieldMode,
    read_only: bool,
    masked: bool,
    /// Enter submits this multi-line field instead of inserting a newline;
    /// Shift+Enter still breaks the line. (One-line fields always submit.)
    submit_on_enter: bool,
    /// The field owns its height and text metrics, growing with its content
    /// up to [`AUTO_HEIGHT_MAX`] before it scrolls; otherwise a
    /// multi-line field inherits the embedding view's metrics.
    auto_height: bool,
    /// Height range an auto-height field's viewport stays within; defaults
    /// to [`AUTO_HEIGHT_MIN`]..=[`AUTO_HEIGHT_MAX`]. A dialog narrows it so
    /// long text scrolls inside the field instead of pushing the card
    /// past its controls.
    auto_height_min: Pixels,
    auto_height_max: Pixels,
    /// Text size an auto-height field renders at, replacing its 13.5px
    /// default. The line height follows at `size + 8`.
    auto_height_text_size: Option<Pixels>,
    /// Image and file pastes surface as [`MediaPaste`] instead of being
    /// swallowed by the text path.
    accepts_media_paste: bool,
    /// Long text pastes surface as [`TextSnippetPaste`] instead of being
    /// inserted directly into the text field.
    accepts_text_snippet_paste: bool,
    accepts_session_link_paste: bool,
    /// Escape clears the field when it has content; an empty field lets the
    /// keystroke fall through to the surface's own escape.
    clear_on_escape: bool,
    /// Keep focus when a press lands outside the field. Off by default: an
    /// editable field gives up focus to a click elsewhere, the way a web
    /// form's background click ends the edit.
    keep_focus_on_outside_click: bool,
    /// The focusing click selects the whole content on release, the way a
    /// browser address bar arms its URL for retyping.
    select_all_on_focus_click: bool,
    /// A plain click landed while the field was unfocused; unless it grows
    /// into a drag-selection first, the release selects everything.
    focus_click_select_all: bool,
    /// Optional keyboard Tab index so hosts like dialogs and Quick Entry can
    /// include the field in Tab/Shift-Tab traversal.
    tab_index: Option<isize>,
    /// Language for paint-only syntax colouring, in code mode.
    language: Option<Lang>,
    /// Paint code-editor chrome: GitHub foreground/caret/selection, active-line
    /// band, and cached indent guides.
    code_editor: bool,
    /// Cached byte offset where each logical line starts (always starts with 0).
    line_starts: Vec<usize>,
    /// Detected indentation width for spaces when `code_editor` is enabled.
    indent_step: u16,
    /// Whether indentation uses tabs rather than spaces.
    indent_uses_tabs: bool,
    /// Cached indent guide count per logical line.
    indent_guides: Vec<u16>,
    /// Cached token spans over `content`, as absolute byte ranges. Recomputed
    /// only when the content changes, so painting a large file is free.
    highlight: Vec<(Range<usize>, TokenClass)>,
    /// Find-in-file match ranges painted as washes under the text, sorted and
    /// non-overlapping. Owned by the find bar, which recomputes them whenever
    /// the content or the query changes; the field only paints them.
    search_matches: Vec<Range<usize>>,
    /// Index into `search_matches` of the match navigation is on, painted
    /// stronger than its siblings.
    active_search_match: Option<usize>,
    /// Atomic tokens — accepted completions — sorted and non-overlapping, as
    /// byte ranges into `content`. The caret steps over each as one
    /// character, deletion takes it whole, and an edit that cuts into one
    /// demotes it to plain text.
    atoms: Vec<PromptToken>,
    accepts_atoms: bool,
    content: SharedString,
    placeholder: SharedString,
    /// Post-turn ghost prediction painted as a single-line ellipsized overlay
    /// when `content` is empty, without entering the auto-sizing text layout.
    prediction: Option<SharedString>,
    /// Ghost usage text drawn after the content, such as a slash command's
    /// argument hint. Drawn only while `content` still equals the text it was
    /// computed for, so an edit the owner has not reconciled yet can never
    /// show a stale hint.
    trailing_hint: Option<TrailingHint>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    /// How far a single-line field's text is slid left of its
    /// clipped viewport, in pixels. Reconciled every prepaint to keep the
    /// caret in view; pinned to zero while the field is unfocused so the
    /// address bar's page echo shows the start of the URL.
    scroll_offset: Pixels,
    /// Vertical scroll state for an auto-height field, whose height is
    /// capped at `auto_height_max`.
    scroll_handle: ScrollHandle,
    scrollbar_state: Rc<ScrollbarState>,
    /// Horizontal inset an auto-height embedder moves inside the field, so
    /// the scroll viewport — and the overlay scrollbar pinned to its edge —
    /// runs to the card's edge while the text keeps the inset.
    padding_x: Pixels,
    /// The `(caret, content length, wrap width)` the capped viewport last
    /// followed. Prepaint scrolls the caret back into view only when this
    /// changes, so a manual wheel scroll away from the caret holds until the
    /// caret itself next moves.
    caret_reconciled: Option<(usize, usize, Pixels)>,
    last_layout: Option<TextLayout>,
    last_clip_bounds: Option<Bounds<Pixels>>,
    last_font_family: Option<SharedString>,
    /// Horizontal goal and soft-wrap affinity for consecutive Up/Down
    /// presses. A byte offset at a wrap boundary can mean either the end of
    /// one visual row or the start of the next, so the offset alone is not
    /// enough to reproduce native textarea movement or paint its caret.
    vertical_navigation: Option<VerticalNavigation>,
    is_selecting: bool,
    selection_granularity: SelectionGranularity,
    selected_word_range: Option<Range<usize>>,
    history: EditHistory,
    external_context_menu_focus_holds: usize,
    context_menu: ContextMenuHandle,
    /// The field's own right-click menu opened while the field held focus.
    /// The card takes real focus while open, so closing it without picking an
    /// item hands focus back here; otherwise the window's focus-lost fallback
    /// would send it elsewhere and the next Copy would miss this selection.
    context_menu_return_focus: bool,
    /// Owner-supplied entries appended to the right-click menu while text is
    /// selected, given that text.
    context_menu_extras: Option<ContextMenuExtras>,
    blink_cursor: Entity<BlinkCursor>,
    _blink_subscription: Subscription,
    window_subscriptions: Vec<Subscription>,
}

/// Builds the owner's extra right-click entries for the selected text.
pub type ContextMenuExtras = Rc<dyn Fn(String, &mut App) -> Vec<MenuItem>>;

#[derive(Clone, PartialEq)]
struct TrailingHint {
    for_content: SharedString,
    hint: SharedString,
}

#[derive(Clone, Copy)]
struct VerticalNavigation {
    /// Desired horizontal position within a visual row. This survives a
    /// shorter intermediate row so moving again can return to the old column.
    goal_x: Pixels,
    /// The visual row carrying the caret, including soft-wrapped rows.
    visual_row: usize,
    /// Actual caret x within `visual_row`, which can be less than `goal_x`
    /// when that row is shorter.
    cursor_x: Pixels,
    cursor_offset: usize,
    layout_width: Pixels,
}

impl TextInput {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut input = Self::new_detached(cx);
        input.attach_to_window(window, cx);
        input
    }

    /// A persistent field whose host window can be closed and reopened.
    pub fn new_detached(cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let blink_cursor = cx.new(|_| BlinkCursor::new());
        let blink_subscription = cx.observe(&blink_cursor, |_, _, cx| cx.notify());
        Self {
            focus_handle,
            mode: FieldMode::SingleLine,
            read_only: false,
            masked: false,
            submit_on_enter: false,
            auto_height: false,
            auto_height_min: AUTO_HEIGHT_MIN,
            auto_height_max: AUTO_HEIGHT_MAX,
            auto_height_text_size: None,
            accepts_media_paste: false,
            accepts_text_snippet_paste: false,
            accepts_session_link_paste: false,
            clear_on_escape: false,
            keep_focus_on_outside_click: false,
            select_all_on_focus_click: false,
            focus_click_select_all: false,
            tab_index: None,
            language: None,
            code_editor: false,
            line_starts: vec![0],
            indent_step: 4,
            indent_uses_tabs: false,
            indent_guides: vec![0],
            highlight: Vec::new(),
            search_matches: Vec::new(),
            active_search_match: None,
            atoms: Vec::new(),
            accepts_atoms: false,
            content: "".into(),
            placeholder: "".into(),
            prediction: None,
            trailing_hint: None,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            scroll_offset: px(0.),
            scroll_handle: ScrollHandle::new(),
            scrollbar_state: ScrollbarState::new(),
            padding_x: px(0.),
            caret_reconciled: None,
            last_layout: None,
            last_clip_bounds: None,
            last_font_family: None,
            vertical_navigation: None,
            is_selecting: false,
            selection_granularity: SelectionGranularity::Character,
            selected_word_range: None,
            history: EditHistory::default(),
            external_context_menu_focus_holds: 0,
            context_menu: Self::new_context_menu(cx),
            context_menu_return_focus: false,
            context_menu_extras: None,
            blink_cursor,
            _blink_subscription: blink_subscription,
            window_subscriptions: Vec::new(),
        }
    }

    fn new_context_menu(cx: &mut Context<Self>) -> ContextMenuHandle {
        // The menu takes real focus while open, so the composer holds
        // its caret visible for the duration — otherwise right-clicking
        // the input looks like it defocused.
        let composer = cx.entity().downgrade();
        ContextMenuHandle::new(cx).on_toggle(move |open, window, cx| {
            let _ = composer.update(cx, |composer: &mut Self, cx| {
                if open {
                    composer.context_menu_return_focus =
                        composer.preserve_visual_focus_for_context_menu(window, cx);
                } else {
                    composer.release_visual_focus_for_context_menu(window, cx);
                    // Runs before whatever closed the menu: a click on
                    // another focusable element still takes focus in its
                    // own bubble pass, and a picked item still acts after.
                    if std::mem::take(&mut composer.context_menu_return_focus) {
                        window.focus(&composer.focus_handle, cx);
                    }
                }
            });
        })
    }

    /// Focus and activation listeners belong to the window displaying the field.
    pub fn attach_to_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.window_subscriptions = vec![
            cx.observe_window_activation(window, |input, window, cx| {
                if window.is_window_active()
                    && (input.focus_handle.is_focused(window)
                        || input.context_menu_preserves_visual_focus())
                {
                    input.blink_cursor.update(cx, |cursor, cx| cursor.start(cx));
                } else if !window.is_window_active() {
                    input.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
                }
            }),
            cx.on_focus(&self.focus_handle, window, Self::on_focus),
            cx.on_blur(&self.focus_handle, window, Self::on_blur),
        ];
    }

    pub fn detach_from_window(&mut self, cx: &mut Context<Self>) {
        self.window_subscriptions.clear();
        if self.context_menu.is_open() {
            self.context_menu = Self::new_context_menu(cx);
        }
        // Drop any pending post-edit pause along with its timer. A quick
        // reopen must be able to start the new window's caret immediately.
        self.blink_cursor
            .update(cx, |cursor, _| *cursor = BlinkCursor::new());
        self.context_menu_return_focus = false;
        self.external_context_menu_focus_holds = 0;
        self.is_selecting = false;
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn is_visually_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window) || self.context_menu_preserves_visual_focus()
    }

    pub fn preserve_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.is_visually_focused(window) {
            return false;
        }
        self.external_context_menu_focus_holds += 1;
        cx.notify();
        true
    }

    pub fn release_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.external_context_menu_focus_holds =
            self.external_context_menu_focus_holds.saturating_sub(1);
        if !self.is_visually_focused(window) {
            self.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
        }
        cx.notify();
    }

    /// Whether this field's right-click menu is open. The browser surface
    /// treats that as an overlay above its native webview.
    pub fn context_menu_open(&self) -> bool {
        self.context_menu.is_open()
    }

    fn context_menu_preserves_visual_focus(&self) -> bool {
        self.external_context_menu_focus_holds > 0
    }

    /// Placeholder shown while the field is empty.
    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    /// Replace the placeholder after construction. Picker fields use this to
    /// name the workspace they are searching without recreating the focused
    /// input entity whenever the selected project changes.
    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let placeholder = placeholder.into();
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
            cx.notify();
        }
    }

    /// Show or clear an empty-composer ghost prediction without mutating the
    /// placeholder or resizing the composer.
    pub fn set_prediction(&mut self, prediction: Option<SharedString>, cx: &mut Context<Self>) {
        if self.prediction != prediction {
            self.prediction = prediction;
            cx.notify();
        }
    }

    /// Show `hint` in ghost text after the content while the content is
    /// exactly `for_content`; `None` clears it.
    pub fn set_trailing_hint(
        &mut self,
        hint: Option<(SharedString, SharedString)>,
        cx: &mut Context<Self>,
    ) {
        let hint = hint.map(|(for_content, hint)| TrailingHint { for_content, hint });
        if self.trailing_hint != hint {
            self.trailing_hint = hint;
            cx.notify();
        }
    }

    /// The hint set for the current content, if any.
    pub fn trailing_hint(&self) -> Option<&str> {
        self.trailing_hint
            .as_ref()
            .filter(|hint| hint.for_content == self.content)
            .map(|hint| hint.hint.as_ref())
    }

    /// Participate in keyboard Tab focus traversal at the given tab index.
    pub fn tab_index(mut self, index: isize) -> Self {
        self.focus_handle = self.focus_handle.tab_index(index).tab_stop(true);
        self.tab_index = Some(index);
        self
    }

    /// Let the text wrap onto multiple lines: Enter inserts a newline unless
    /// [`submit_on_enter`](Self::submit_on_enter) rebinds it, and pasted
    /// breaks survive. The field inherits the caller's text metrics, so a
    /// gutter beside an editor can rely on the same line height.
    pub fn multi_line(mut self) -> Self {
        self.mode = FieldMode::MultiLine;
        self
    }

    /// Paint-only syntax colouring for `language`, when recognised.
    pub fn syntax(mut self, language: Option<&str>) -> Self {
        self.language = language.and_then(highlight::lang_for_tag);
        self
    }

    /// Enable code-editor styling: GitHub colors, active-line wash, and cached
    /// indent guides.
    pub fn code_editor(mut self) -> Self {
        self.code_editor = true;
        self
    }

    /// Number of logical lines in the content (O(1) once cached).
    pub fn line_count(&self) -> usize {
        if self.code_editor {
            self.line_starts.len().max(1)
        } else {
            self.content.split('\n').count().max(1)
        }
    }

    /// Zero-based logical line index containing the caret.
    pub fn cursor_line(&self) -> usize {
        let offset = self.cursor_offset();
        self.line_starts
            .partition_point(|&start| start <= offset)
            .saturating_sub(1)
    }

    pub fn has_empty_selection(&self) -> bool {
        self.selected_range.is_empty()
    }

    /// Make Enter submit this multi-line field instead of inserting a
    /// newline; Shift+Enter still breaks the line.
    pub fn submit_on_enter(mut self) -> Self {
        self.submit_on_enter = true;
        self
    }

    /// Let the field own its height and text metrics: it grows with its
    /// content up to [`AUTO_HEIGHT_MAX`], then scrolls under an overlay
    /// scrollbar that follows the caret.
    pub fn auto_height(mut self) -> Self {
        self.auto_height = true;
        self
    }

    /// [`auto_height`](Self::auto_height) within `min..=max` instead of the
    /// composer's range: the field holds at least `min` even when empty, so
    /// the whole box takes focus clicks, and scrolls past `max`.
    pub fn auto_height_within(mut self, min: Pixels, max: Pixels) -> Self {
        self.auto_height = true;
        self.auto_height_min = min;
        self.auto_height_max = max.max(min);
        self
    }

    /// Keep the atomic tokens of prompt text pasted from another composer.
    pub fn prompt_tokens(mut self) -> Self {
        self.accepts_atoms = true;
        self
    }

    /// Surface image and file pastes as a [`MediaPaste`] event instead of
    /// swallowing them; text-first clipboards still paste as text.
    pub fn media_paste(mut self) -> Self {
        self.accepts_media_paste = true;
        self
    }

    /// Surface long text pastes as a [`TextSnippetPaste`] event instead of
    /// inserting them directly into the text field. Only an owner that can
    /// stage the payload — the main composer — may enable this; every other
    /// field keeps inserting long pastes as text.
    pub fn set_text_snippet_paste(&mut self, enabled: bool) {
        self.accepts_text_snippet_paste = enabled;
    }

    /// Make Escape clear the field first, the filter-field convention: only
    /// a second press on the emptied field reaches the surface's own escape
    /// (dismissing the popover or palette around it).
    pub fn clear_on_escape(mut self) -> Self {
        self.clear_on_escape = true;
        self
    }

    /// Keep focus when a press lands outside the field — for fields inside a
    /// popover or bar whose non-focusable controls act on the field's text.
    pub fn keep_focus_on_outside_click(mut self) -> Self {
        self.keep_focus_on_outside_click = true;
        self
    }

    /// Horizontal inset kept inside the field's scroll viewport rather than
    /// on the embedding card, so the overlay scrollbar sits at the card's
    /// edge instead of floating next to the text.
    pub fn set_padding_x(&mut self, padding: Pixels) {
        self.padding_x = padding;
    }

    /// Render an auto-height field's text at `size`, with an 8px leading
    /// over it, instead of the default 13.5px on 22px.
    pub fn set_auto_height_text_size(&mut self, size: Pixels, cx: &mut Context<Self>) {
        if self.auto_height_text_size == Some(size) {
            return;
        }
        self.auto_height_text_size = Some(size);
        cx.notify();
    }

    /// Make the focusing click select the whole content on release, the way a
    /// browser address bar arms its URL for retyping. A drag from unfocused
    /// still selects the dragged range, and the next click places the caret.
    pub fn select_all_on_focus_click(mut self) -> Self {
        self.select_all_on_focus_click = true;
        self
    }

    /// Reject edits while still allowing selection and copy.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Entries the owner appends to the right-click menu while text is
    /// selected, such as sending the selection to a chat.
    pub fn set_context_menu_extras(&mut self, extras: ContextMenuExtras) {
        self.context_menu_extras = Some(extras);
    }

    /// Flip read-only after construction. A file editor starts locked because
    /// its contents are still being read off the UI thread, and unlocks once
    /// the read lands and says the file is writable.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        if self.masked != masked {
            self.masked = masked;
            self.vertical_navigation = None;
            self.caret_reconciled = None;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn is_masked(&self) -> bool {
        self.masked
    }

    fn content_offset_to_display(&self, offset: usize) -> usize {
        let clamped = clamp_char_boundary(&self.content, offset);
        if !self.masked {
            return clamped;
        }
        self.content[..clamped]
            .chars()
            .map(|ch| if ch == '\n' { 1 } else { MASK_CHAR.len_utf8() })
            .sum()
    }

    fn display_offset_to_content(&self, display_offset: usize) -> usize {
        if !self.masked {
            return clamp_char_boundary(&self.content, display_offset);
        }
        let mut display = 0;
        for (byte_index, ch) in self.content.char_indices() {
            if display >= display_offset {
                return byte_index;
            }
            display += if ch == '\n' { 1 } else { MASK_CHAR.len_utf8() };
        }
        self.content.len()
    }

    fn content_range_to_display(&self, range: &Range<usize>) -> Range<usize> {
        self.content_offset_to_display(range.start)..self.content_offset_to_display(range.end)
    }

    fn display_len(&self) -> usize {
        self.content_offset_to_display(self.content.len())
    }

    fn refresh_code_metadata(&mut self) {
        self.line_starts.clear();
        self.line_starts.push(0);
        for (idx, byte) in self.content.bytes().enumerate() {
            if byte == b'\n' {
                self.line_starts.push(idx + 1);
            }
        }
        if self.code_editor {
            let (uses_tabs, step, guides) = compute_indent_guides(&self.content);
            self.indent_uses_tabs = uses_tabs;
            self.indent_step = step;
            self.indent_guides = guides;
        }
    }

    /// Re-tokenize after a content change. Cheap for a composer (no language),
    /// one linear pass for a code editor.
    fn refresh_highlight(&mut self) {
        self.refresh_code_metadata();
        let Some(language) = self.language else {
            return;
        };
        self.highlight.clear();
        let mut line_start = 0;
        for (line, tokens) in self
            .content
            .split('\n')
            .zip(highlight::tokenize(language, &self.content))
        {
            self.highlight.extend(tokens.into_iter().map(|token| {
                (
                    line_start + token.range.start..line_start + token.range.end,
                    token.class,
                )
            }));
            line_start += line.len() + 1;
        }
    }

    pub fn content(&self) -> &str {
        &self.content
    }

    /// The caret's byte offset into `content`.
    pub fn cursor(&self) -> usize {
        self.cursor_offset()
    }

    /// Window position of the row a caret at byte `offset` sits on, as
    /// `(top, bottom)`, from the last painted frame. A row scrolled out of
    /// view stands at the edge it left by. `None` before the first paint.
    pub fn row_extent(&self, offset: usize) -> Option<(Pixels, Pixels)> {
        let layout = self.last_layout.as_ref()?;
        // Text set since that paint can reach past it; its end is closest.
        let index = self.content_offset_to_display(offset).min(layout.len());
        let height = layout.line_height();
        let mut top = layout.position_for_index(index)?.y;
        if let Some(clip) = self.last_clip_bounds {
            top = top.min(clip.bottom() - height).max(clip.top());
        }
        Some((top, top + height))
    }

    /// Splice `text` over `range` and put the caret after it. This is the
    /// autocompletion insert: unlike [`EntityInputHandler::replace_text_in_range`]
    /// it takes byte offsets and no window, so an action handler can call it.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.splice_text(range, text, None, cx);
    }

    /// Splice `text` over `range` like [`replace_range`](Self::replace_range),
    /// making its first `token.end - token.start` bytes an atomic token, as
    /// an accepted completion does. `token` is relative to `range.start`.
    pub fn insert_atom(
        &mut self,
        range: Range<usize>,
        text: &str,
        token: PromptToken,
        cx: &mut Context<Self>,
    ) {
        self.accepts_atoms = true;
        self.splice_text(range, text, Some(token), cx);
    }

    /// The field's atomic tokens, sorted by position.
    pub fn atoms(&self) -> &[PromptToken] {
        &self.atoms
    }

    /// Replace the content as [`set_content`](Self::set_content) does and
    /// restore its atomic tokens — a draft or a recalled prompt coming back.
    /// Tokens that no longer fit the text are dropped.
    pub fn set_content_with_atoms(
        &mut self,
        content: impl Into<SharedString>,
        atoms: Vec<PromptToken>,
        cx: &mut Context<Self>,
    ) {
        let content = content.into();
        let emits_edit = self.content != content || !self.atoms.is_empty();
        self.set_content(content, cx);
        self.accepts_atoms = true;
        self.atoms = PromptToken::normalized(atoms, &self.content);
        if !emits_edit && !self.atoms.is_empty() {
            self.history = EditHistory::default();
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn splice_text(
        &mut self,
        range: Range<usize>,
        text: &str,
        atom: Option<PromptToken>,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let range = range.start.min(self.content.len())..range.end.min(self.content.len());
        if !self.content.is_char_boundary(range.start)
            || !self.content.is_char_boundary(range.end)
            || range.start > range.end
        {
            return;
        }
        // A discrete undo step: picking a completion or replacing a match
        // must not coalesce with the typing around it.
        self.history.seal();
        let unchanged_text = self.content.get(range.clone()) == Some(text);
        let atoms_before = unchanged_text.then(|| self.atoms.clone());
        self.record_edit_history(&range, text, false);
        self.content =
            (self.content[..range.start].to_owned() + text + &self.content[range.end..]).into();
        self.splice_atoms(&range, text.len());
        if let Some(atom) = atom.filter(|atom| atom.fits(text)) {
            let atom = PromptToken {
                start: range.start + atom.start,
                end: range.start + atom.end,
                ..atom
            };
            if atom.fits(&self.content) {
                let index = self
                    .atoms
                    .partition_point(|existing| existing.start < atom.start);
                self.atoms.insert(index, atom);
            }
        }
        if let Some(before) = atoms_before {
            if before != self.atoms {
                self.history.record_metadata(
                    range.start + text.len(),
                    self.selected_range.clone(),
                    self.selection_reversed,
                    before,
                    self.atoms.clone(),
                );
            }
        } else {
            self.sync_history_atoms();
        }
        let offset = range.start + text.len();
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        self.history.seal();
        self.refresh_highlight();
        self.pause_blink_cursor(cx);
        cx.emit(InputEvent::Edited);
        cx.notify();
    }

    /// Append a previously collapsed pasted text snippet to the end of the
    /// field, adding a leading newline when the field already has text that
    /// does not end with one. Expanding is an append, never a paste over the
    /// selection: the draft the user already has stays.
    pub fn insert_pasted_text_snippet(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = self.content.clone();
        let formatted_text = if !content.is_empty() && !content.ends_with('\n') {
            format!("\n{text}")
        } else {
            text.to_owned()
        };
        let text = pasted_text_for_mode(self.mode, &formatted_text);
        // An active composition has already spliced its marked text into the
        // content, so ending it here keeps that text and lets the append land
        // after it rather than inside the composition's replacement range.
        if self.marked_range.take().is_some() {
            self.history.finalize_composition();
        }
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.history.seal();
        self.replace_text_in_range(None, &text, window, cx);
        self.history.seal();
    }

    /// Replace the painted find-match washes. Ranges must be sorted and
    /// non-overlapping; `active` indexes into `matches`. Purely visual — the
    /// content is untouched, so no [`InputEvent::Edited`] is emitted.
    pub fn set_search_matches(
        &mut self,
        matches: Vec<Range<usize>>,
        active: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.search_matches == matches && self.active_search_match == active {
            return;
        }
        self.search_matches = matches;
        self.active_search_match = active;
        cx.notify();
    }

    pub fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    /// Move the selection to `range`, as find-next does when it lands on a
    /// match. Ignored unless the range sits on character boundaries, so a
    /// selection computed against stale content cannot split a code point.
    pub fn select_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        if range.start > range.end
            || range.end > self.content.len()
            || !self.content.is_char_boundary(range.start)
            || !self.content.is_char_boundary(range.end)
        {
            return;
        }
        self.selected_range = self.snap_selection(range);
        self.selection_reversed = false;
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Select the whole content, the way reopening a find bar re-arms its
    /// query for retyping. Unlike the `SelectAll` action this needs no window.
    pub fn select_all_text(&mut self, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Where `offset` sits in the window as of the last paint, with the line
    /// height, so a find bar can scroll a match into view. `None` until the
    /// field has painted once.
    pub fn position_for_offset(&self, offset: usize) -> Option<(Point<Pixels>, Pixels)> {
        let layout = self.last_layout.as_ref()?;
        let position = layout.position_for_index(self.content_offset_to_display(offset))?;
        Some((position, layout.line_height()))
    }

    /// Height of each logical line as laid out, so a gutter can put one number
    /// per line even when soft wrap gives a line several visual rows.
    ///
    /// Read from the previous frame's layout — a gutter is therefore one frame
    /// behind a reflow, which is invisible next to the reflow itself.
    pub fn wrapped_line_heights(&self) -> Vec<Pixels> {
        let Some(layout) = self.last_layout.as_ref() else {
            return Vec::new();
        };
        let line_height = layout.line_height();
        layout
            .line_layouts()
            .iter()
            .map(|line| line_height * (line.wrap_boundaries().len() + 1) as f32)
            .collect()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        let changed = !self.content.is_empty();
        self.content = "".into();
        self.atoms.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        self.line_starts.clear();
        self.line_starts.push(0);
        self.indent_step = 4;
        self.indent_uses_tabs = false;
        self.indent_guides.clear();
        self.indent_guides.push(0);
        self.highlight.clear();
        // A programmatic clear is a new baseline, not an edit to step back
        // over — a submitted prompt should not resurface via the undo shortcut.
        if changed {
            self.history = EditHistory::default();
        }
        self.pause_blink_cursor(cx);
        if changed {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    pub fn set_content(&mut self, content: impl Into<SharedString>, cx: &mut Context<Self>) {
        let content = content.into();
        let changed = self.content != content || !self.atoms.is_empty();
        self.content = content;
        self.atoms.clear();
        let offset = self.content.len();
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.marked_range = None;
        self.vertical_navigation = None;
        // A load or reload from disk is a new baseline: undoing into text
        // from before an external change would silently revert that change.
        // An unchanged reload keeps the history alive.
        if changed {
            self.history = EditHistory::default();
        }
        self.refresh_highlight();
        self.pause_blink_cursor(cx);
        if changed {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn on_focus(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // Regaining focus is a gesture boundary — Zed finalizes its last
        // transaction here too — so edits from separate visits never merge
        // into one undo step.
        self.history.seal();
        // Real focus supersedes any menu's visual-focus hold. A hold whose
        // release never arrived would otherwise keep the caret painted solid —
        // unblinking while focused, still drawn after blur. A menu that does
        // close later releases into the saturating floor harmlessly.
        self.external_context_menu_focus_holds = 0;
        self.blink_cursor.update(cx, |cursor, cx| cursor.start(cx));
        cx.emit(InputEvent::Focus);
    }

    fn on_blur(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // An armed focusing click dies with the focus it was tied to.
        self.focus_click_select_all = false;
        if self.context_menu_preserves_visual_focus() {
            cx.notify();
            return;
        }
        self.blink_cursor.update(cx, |cursor, cx| cursor.stop(cx));
    }

    fn pause_blink_cursor(&mut self, cx: &mut Context<Self>) {
        self.blink_cursor.update(cx, |cursor, cx| cursor.pause(cx));
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(false, false, cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(true, false, cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(false, true, cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(true, true, cx);
    }

    /// Move or extend by one rendered row, not merely one newline-delimited
    /// line. This is the textarea convention: soft wraps count, and the
    /// original x goal survives a shorter row between two longer ones.
    fn move_vertically(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) {
        if self.mode == FieldMode::SingleLine {
            self.vertical_navigation = None;
            if extend {
                // The field is one row, so there is no row to step to, but a
                // native one-line field still extends to its own end here.
                let edge = if down { self.content.len() } else { 0 };
                if self.cursor_offset() == edge {
                    cx.propagate();
                } else {
                    self.select_to(edge, cx);
                }
                return;
            }
            cx.propagate();
            return;
        }

        // Extending grows from the moving end of the selection; a plain move
        // collapses to the near edge of whatever is selected.
        let anchor = if extend {
            self.cursor_offset()
        } else if down {
            self.selected_range.end
        } else {
            self.selected_range.start
        };
        let Some(layout) = self
            .last_layout
            .as_ref()
            .filter(|layout| layout.len() == self.display_len())
            .cloned()
        else {
            // The field normally has a current layout whenever it can receive
            // a key. If an edit and this action race the next paint, let an
            // enclosing surface handle the arrow rather than navigating with
            // stale geometry.
            self.vertical_navigation = None;
            cx.propagate();
            return;
        };
        let row_count = visual_row_count(&layout);
        if row_count == 0 {
            cx.propagate();
            return;
        }

        let bounds = layout.bounds();
        let layout_width = bounds.size.width;
        let continuing = if extend || self.selected_range.is_empty() {
            self.vertical_navigation.filter(|navigation| {
                navigation.cursor_offset == anchor
                    && navigation.layout_width == layout_width
                    && navigation.visual_row < row_count
            })
        } else {
            None
        };
        let (current_row, goal_x) = if let Some(navigation) = continuing {
            (navigation.visual_row, navigation.goal_x)
        } else {
            let Some(position) = layout.position_for_index(self.content_offset_to_display(anchor))
            else {
                self.vertical_navigation = None;
                cx.propagate();
                return;
            };
            let row = ((position.y - bounds.top()) / layout.line_height()) as usize;
            (row.min(row_count - 1), position.x - bounds.left())
        };
        let target_row = if down {
            (current_row + 1).min(row_count - 1)
        } else {
            current_row.saturating_sub(1)
        };

        // Past the first or last row the caret has nowhere to step, but a
        // selection keeps going to the field's own edge, as native does.
        if extend && target_row == current_row {
            let edge = if down { self.content.len() } else { 0 };
            if self.cursor_offset() == edge {
                cx.propagate();
            } else {
                self.select_to(edge, cx);
            }
            return;
        }

        let Some((display_offset, cursor_x)) = visual_row_offset_for_x(&layout, target_row, goal_x)
        else {
            self.vertical_navigation = None;
            cx.propagate();
            return;
        };
        let offset = self.display_offset_to_content(display_offset);

        let previous_range = self.selected_range.clone();
        let previous_row = continuing.map(|navigation| navigation.visual_row);
        if extend {
            self.extend_selection_to(offset);
        } else {
            let offset = self.snap_caret(offset, self.cursor_offset());
            self.selected_range = offset..offset;
            self.selection_reversed = false;
        }
        // Snapping can move to another edge (or wrapped row) of a token.
        // Paint and subsequent vertical movement must use that actual caret.
        let (target_row, cursor_x) = if self.cursor_offset() != offset {
            layout
                .position_for_index(self.content_offset_to_display(self.cursor_offset()))
                .map(|position| {
                    (
                        ((position.y - bounds.top()) / layout.line_height()) as usize,
                        position.x - bounds.left(),
                    )
                })
                .unwrap_or((target_row, cursor_x))
        } else {
            (target_row, cursor_x)
        };
        self.vertical_navigation = Some(VerticalNavigation {
            goal_x,
            visual_row: target_row,
            cursor_x,
            cursor_offset: self.cursor_offset(),
            layout_width,
        });
        self.pause_blink_cursor(cx);
        cx.notify();

        // Match Zed/native controls at the boundary: if neither the text
        // selection nor its soft-wrap affinity moved, an enclosing surface
        // gets a chance to use the arrow.
        if previous_range == self.selected_range && previous_row == Some(target_row) {
            cx.propagate();
        }
    }

    fn line_start(&mut self, _: &LineStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to_row_edge(false, false, cx);
    }

    fn line_end(&mut self, _: &LineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to_row_edge(true, false, cx);
    }

    fn select_to_line_start(
        &mut self,
        _: &SelectToLineStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_row_edge(false, true, cx);
    }

    fn select_to_line_end(&mut self, _: &SelectToLineEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to_row_edge(true, true, cx);
    }

    /// Move or extend to the near end of the rendered row holding the caret,
    /// counting a soft wrap as a row the way the vertical motion above does.
    fn move_to_row_edge(&mut self, to_end: bool, extend: bool, cx: &mut Context<Self>) {
        let Some((offset, affinity)) = self.row_edge(to_end) else {
            // One row, or no layout to consult: fall back to the hard line
            // breaks, which need no geometry and are never wider than a row.
            let offset = if to_end {
                self.hard_line_end()
            } else {
                self.hard_line_start()
            };
            if extend {
                self.select_to(offset, cx);
            } else {
                self.move_to(offset, cx);
            }
            return;
        };
        if extend {
            self.select_to(offset, cx);
        } else {
            self.move_to(offset, cx);
        }
        // Both calls above drop the soft-wrap affinity, and a caret landing on
        // a wrap boundary belongs to the row it was sent to rather than the
        // one that boundary is shared with. Restore it for the paint.
        if self.cursor_offset() == offset {
            self.vertical_navigation = Some(affinity);
        }
    }

    /// Byte offset of one end of the caret's rendered row, with the affinity
    /// that pins it to that row. `None` when the row is the whole field.
    fn row_edge(&self, to_end: bool) -> Option<(usize, VerticalNavigation)> {
        if self.mode == FieldMode::SingleLine {
            return None;
        }
        let layout = self
            .last_layout
            .as_ref()
            .filter(|layout| layout.len() == self.display_len())?;
        let row_count = visual_row_count(layout);
        if row_count == 0 {
            return None;
        }
        let bounds = layout.bounds();
        let layout_width = bounds.size.width;
        let cursor = self.cursor_offset();
        // An earlier vertical motion already knows which row the caret is on,
        // which is the one answer a wrap boundary cannot be read back from.
        let row = self
            .vertical_navigation
            .filter(|navigation| {
                navigation.cursor_offset == cursor
                    && navigation.layout_width == layout_width
                    && navigation.visual_row < row_count
            })
            .map(|navigation| navigation.visual_row)
            .or_else(|| {
                let position = layout.position_for_index(self.content_offset_to_display(cursor))?;
                let row = ((position.y - bounds.top()) / layout.line_height()) as usize;
                Some(row.min(row_count - 1))
            })?;
        let goal_x = if to_end { layout_width } else { px(0.) };
        let (display_offset, cursor_x) = visual_row_offset_for_x(layout, row, goal_x)?;
        let offset = self.display_offset_to_content(display_offset);
        Some((
            offset,
            VerticalNavigation {
                goal_x: cursor_x,
                visual_row: row,
                cursor_x,
                cursor_offset: offset,
                layout_width,
            },
        ))
    }

    /// ctrl-a: AppKit's `moveToBeginningOfParagraph:`. It stops at the start
    /// of the caret's own paragraph and stays there on a repeat.
    fn paragraph_start(&mut self, _: &ParagraphStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.hard_line_start(), cx);
    }

    fn paragraph_end(&mut self, _: &ParagraphEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.hard_line_end(), cx);
    }

    fn select_to_paragraph_start(
        &mut self,
        _: &SelectToParagraphStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.hard_line_start(), cx);
    }

    fn select_to_paragraph_end(
        &mut self,
        _: &SelectToParagraphEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.hard_line_end(), cx);
    }

    /// alt-up: AppKit's `moveParagraphBackward:`, which steps to the previous
    /// paragraph when the caret already sits at a start.
    fn paragraph_backward(
        &mut self,
        _: &ParagraphBackward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to(self.paragraph_start_offset(), cx);
    }

    fn paragraph_forward(&mut self, _: &ParagraphForward, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.paragraph_end_offset(), cx);
    }

    fn select_paragraph_backward(
        &mut self,
        _: &SelectParagraphBackward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.paragraph_start_offset(), cx);
    }

    fn select_paragraph_forward(
        &mut self,
        _: &SelectParagraphForward,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(self.paragraph_end_offset(), cx);
    }

    /// Start of the newline-delimited paragraph holding the caret, or of the
    /// one before it when the caret already sits at a start — repeating the
    /// chord has to keep moving.
    fn paragraph_start_offset(&self) -> usize {
        let cursor = self.cursor_offset();
        let before = &self.content[..cursor];
        match before.rfind('\n') {
            Some(index) if index + 1 < cursor => index + 1,
            Some(index) => before[..index].rfind('\n').map_or(0, |index| index + 1),
            None => 0,
        }
    }

    /// Start of the newline-delimited line holding the caret, with no
    /// stepping to the previous one: the kill and fallback bound.
    fn hard_line_start(&self) -> usize {
        self.content[..self.cursor_offset()]
            .rfind('\n')
            .map_or(0, |index| index + 1)
    }

    /// End of the newline-delimited line holding the caret, the offset of its
    /// `\n` or the end of the field.
    fn hard_line_end(&self) -> usize {
        let cursor = self.cursor_offset();
        self.content[cursor..]
            .find('\n')
            .map_or(self.content.len(), |index| cursor + index)
    }

    /// End of the paragraph holding the caret, or of the next one when the
    /// caret already sits at an end.
    fn paragraph_end_offset(&self) -> usize {
        let cursor = self.cursor_offset();
        match self.content[cursor..].find('\n') {
            Some(0) => {
                let next = cursor + 1;
                self.content[next..]
                    .find('\n')
                    .map_or(self.content.len(), |index| next + index)
            }
            Some(index) => cursor + index,
            None => self.content.len(),
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx);
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn move_to_previous_word(
        &mut self,
        _: &MoveToPreviousWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let offset = if self.selected_range.is_empty() {
            previous_word_boundary(&self.content, self.cursor_offset())
        } else {
            self.selected_range.start
        };
        self.move_to(offset, cx);
    }

    fn move_to_next_word(&mut self, _: &MoveToNextWord, _: &mut Window, cx: &mut Context<Self>) {
        let offset = if self.selected_range.is_empty() {
            next_word_boundary(&self.content, self.cursor_offset())
        } else {
            self.selected_range.end
        };
        self.move_to(offset, cx);
    }

    fn select_to_start(&mut self, _: &SelectToStart, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_to_end(&mut self, _: &SelectToEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn select_to_previous_word(
        &mut self,
        _: &SelectToPreviousWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(
            previous_word_boundary(&self.content, self.cursor_offset()),
            cx,
        );
    }

    fn select_to_next_word(
        &mut self,
        _: &SelectToNextWord,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_to(next_word_boundary(&self.content, self.cursor_offset()), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.content.is_empty() {
            // Nothing to delete; owners with something staged behind the
            // field (the composer's attachments) listen for this instead.
            cx.emit(InputEvent::BackspaceOnEmpty);
            return;
        }
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_line_start(
        &mut self,
        _: &DeleteToLineStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            // Without a trustworthy layout the hard line break is the bound:
            // a stale row must never cost more than the line.
            let offset = self
                .row_edge(false)
                .map_or_else(|| self.hard_line_start(), |(offset, _)| offset);
            self.select_to(offset, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_line_end(
        &mut self,
        _: &DeleteToLineEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let offset = self
                .row_edge(true)
                .map_or_else(|| self.hard_line_end(), |(offset, _)| offset);
            self.select_to(self.kill_end_taking_the_break(offset), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// ctrl-u: kill to the start of the logical line, readline's
    /// `unix-line-discard`. At the line start there is nothing to take.
    fn delete_to_paragraph_start(
        &mut self,
        _: &DeleteToParagraphStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(self.hard_line_start(), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// ctrl-k: AppKit's `deleteToEndOfParagraph:`, which ignores soft wraps.
    fn delete_to_paragraph_end(
        &mut self,
        _: &DeleteToParagraphEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            let offset = self.kill_end_taking_the_break(self.hard_line_end());
            self.select_to(offset, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    /// Standing on the break itself, a forward kill takes it and joins the
    /// next line up, the way readline and NSTextView do.
    fn kill_end_taking_the_break(&self, offset: usize) -> usize {
        let cursor = self.cursor_offset();
        if offset == cursor && self.content[cursor..].starts_with('\n') {
            cursor + 1
        } else {
            offset
        }
    }

    fn delete_to_previous_word(
        &mut self,
        _: &DeleteToPreviousWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(
                previous_word_boundary(&self.content, self.cursor_offset()),
                cx,
            );
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete_to_next_word(
        &mut self,
        _: &DeleteToNextWord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_range.is_empty() {
            self.select_to(next_word_boundary(&self.content, self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn enter(&mut self, _: &Enter, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == FieldMode::MultiLine && !self.submit_on_enter {
            self.replace_text_in_range(None, "\n", window, cx);
            return;
        }
        // The content survives its own submission — a find bar's Enter means
        // "find next", not "send" — and goes out untrimmed because leading or
        // trailing spaces are part of what is searched for. An owner that
        // consumes what it submits (the composer wrapper) trims and clears.
        cx.emit(InputEvent::Submit(self.content.to_string()));
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == FieldMode::SingleLine {
            // Find bars and picker fields assign Shift+Enter their own meaning.
            cx.propagate();
            return;
        }
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn clear_field(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        if !self.clear_on_escape || self.content.is_empty() {
            cx.propagate();
            return;
        }
        self.clear(cx);
    }

    fn submit_steer(&mut self, _: &SubmitSteer, _: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            // For a one-line field the forceful chord is just Enter.
            FieldMode::SingleLine => {
                cx.emit(InputEvent::Submit(self.content.to_string()));
            }
            // Steering is prompt vocabulary. The field only propagates the
            // action; the composer wrapper claims it from an outer handler.
            FieldMode::MultiLine => cx.propagate(),
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };
        if self.accepts_media_paste
            && let Some(entries) = media_paste_entries(&clipboard)
        {
            cx.emit(MediaPaste(entries));
            return;
        }
        let Some(text) = clipboard.text() else {
            return;
        };
        if self.accepts_session_link_paste
            && let Some(session_id) = raku_client::session_link::session_id(&text)
        {
            cx.emit(SessionLinkPaste(session_id));
            return;
        }
        if self.accepts_text_snippet_paste && is_pasted_text_snippet(&text) {
            cx.emit(TextSnippetPaste(text));
            return;
        }
        let pasted_atoms = if self.accepts_atoms {
            clipboard
                .metadata()
                .and_then(|metadata| serde_json::from_str::<AtomClipboard>(metadata).ok())
                .map(|metadata| PromptToken::normalized(metadata.raku_prompt_tokens, &text))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let text = pasted_text_for_mode(self.mode, &text);
        let unchanged_text = self.content.get(self.selected_range.clone()) == Some(text.as_str());
        let atoms_before = unchanged_text.then(|| self.atoms.clone());
        let selection_before = self.selected_range.clone();
        let reversed_before = self.selection_reversed;
        // A paste is its own undo step, never part of the typing around it —
        // the native NSTextView boundary, stricter than Zed's time grouping.
        self.history.seal();
        self.replace_text_in_range(None, &text, window, cx);
        if !pasted_atoms.is_empty() {
            let start = self.cursor_offset() - text.len();
            let end = start + text.len();
            self.atoms
                .retain(|atom| atom.end <= start || atom.start >= end);
            self.atoms.extend(PromptToken::rebased(
                &pasted_atoms,
                &self.content,
                start as isize,
            ));
            self.atoms = PromptToken::normalized(std::mem::take(&mut self.atoms), &self.content);
            if !unchanged_text {
                self.sync_history_atoms();
            }
        }
        if let Some(before) = atoms_before
            && before != self.atoms
        {
            self.history.record_metadata(
                self.cursor_offset(),
                selection_before,
                reversed_before,
                before,
                self.atoms.clone(),
            );
            cx.emit(InputEvent::Edited);
            cx.notify();
        }
        self.history.seal();
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }
        if self.selected_range.is_empty() {
            // Nothing here to copy. The composer holds focus almost all the
            // time, so propagating lets an outer handler — the transcript's
            // text selection — answer the keystroke instead of swallowing it.
            cx.propagate();
            return;
        }
        cx.write_to_clipboard(self.selected_clipboard());
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.masked {
            return;
        }
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(self.selected_clipboard());
            // Like paste, a cut never coalesces with surrounding deletions.
            self.history.seal();
            self.replace_text_in_range(None, "", window, cx);
            self.history.seal();
        }
    }

    fn selected_clipboard(&self) -> ClipboardItem {
        let text = self.content[self.selected_range.clone()].to_owned();
        let tokens =
            PromptToken::rebased(&self.atoms, &text, -(self.selected_range.start as isize));
        if tokens.is_empty() {
            ClipboardItem::new_string(text)
        } else {
            ClipboardItem::new_string_with_json_metadata(
                text,
                AtomClipboard {
                    raku_prompt_tokens: tokens,
                },
            )
        }
    }

    /// Route a splice into the history before it is applied: composition
    /// splices amend the open composition step, everything else records —
    /// and possibly coalesces — normally.
    fn record_edit_history(&mut self, range: &Range<usize>, new_text: &str, composing: bool) {
        if composing {
            self.history.record_composition(
                &self.content,
                range,
                new_text,
                self.selected_range.clone(),
                self.selection_reversed,
                &self.atoms,
                Instant::now(),
            );
        } else {
            self.history.record(
                &self.content,
                range,
                new_text,
                self.selected_range.clone(),
                self.selection_reversed,
                &self.atoms,
                Instant::now(),
            );
        }
    }

    fn undo(&mut self, _: &Undo, _: &mut Window, cx: &mut Context<Self>) {
        // While text is marked the IME owns the field; undoing under an
        // active composition would desync it.
        if self.read_only || self.marked_range.is_some() {
            return;
        }
        let Some(step) = self.history.undo(&self.content) else {
            return;
        };
        self.apply_history_step(step, cx);
    }

    fn redo(&mut self, _: &Redo, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only || self.marked_range.is_some() {
            return;
        }
        let Some(step) = self.history.redo(&self.content) else {
            return;
        };
        self.apply_history_step(step, cx);
    }

    fn apply_history_step(&mut self, step: HistoryStep, cx: &mut Context<Self>) {
        let (content, selection, selection_reversed, atoms) = step;
        self.content = content.into();
        self.atoms = atoms;
        self.atoms.retain(|atom| atom.fits(&self.content));
        self.selected_range = selection;
        self.selection_reversed = selection_reversed;
        self.marked_range = None;
        self.vertical_navigation = None;
        self.refresh_highlight();
        self.pause_blink_cursor(cx);
        cx.emit(InputEvent::Edited);
        cx.notify();
    }

    /// A press outside an editable field ends the edit. This runs in the
    /// capture pass, so whatever the press lands on can still take focus in
    /// its own bubble pass; a press on nothing focusable leaves the window's
    /// focus-lost fallback to pick the next home.
    fn on_mouse_down_out(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        if self.focus_handle.is_focused(window) {
            window.blur();
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vertical_navigation = None;
        self.is_selecting = true;
        self.selected_word_range = None;
        self.selection_granularity = SelectionGranularity::Character;
        // A plain click that is also the focusing click arms select-all for
        // its release. This handler runs before gpui's focus-on-mouse-down
        // transfer (user listeners dispatch first in the bubble phase), so
        // the pre-click focus is still observable here.
        self.focus_click_select_all = self.select_all_on_focus_click
            && event.click_count == 1
            && !event.modifiers.shift
            && !self.is_visually_focused(window);

        if event.click_count >= 3 {
            let offset = self.caret_index_for_mouse_position(event.position);
            let range = if self.mode == FieldMode::MultiLine {
                self.snap_selection(logical_line_range(&self.content, offset))
            } else {
                0..self.content.len()
            };
            self.selected_range = range.clone();
            self.selection_reversed = false;
            self.selection_granularity = SelectionGranularity::Line;
            self.selected_word_range = Some(range);
            self.pause_blink_cursor(cx);
            cx.notify();
            return;
        }

        if event.click_count == 2 {
            let offset = self.index_for_mouse_position(event.position);
            let range = self.snap_selection(word_range_at(&self.content, offset));
            self.selected_range = range.clone();
            self.selection_reversed = false;
            self.selection_granularity = SelectionGranularity::Word;
            self.selected_word_range = (!range.is_empty()).then_some(range);
            self.pause_blink_cursor(cx);
            cx.notify();
            return;
        }

        let offset = self.caret_index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, cx);
        } else {
            let offset = self.snap_caret(offset, offset);
            self.move_to(offset, cx);
        }
    }

    fn on_context_mouse_down(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = false;
        self.selected_word_range = None;
        self.selection_granularity = SelectionGranularity::Character;
        if self.focus_click_select_all {
            self.focus_click_select_all = false;
            self.select_all_text(cx);
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.caret_index_for_mouse_position(event.position), cx);
            // Growing a real drag-selection turns the focusing click into a
            // range selection; releasing must keep it.
            if !self.selected_range.is_empty() {
                self.focus_click_select_all = false;
            }
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.snap_caret(offset, self.cursor_offset());
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(layout) = self.last_layout.as_ref() else {
            return 0;
        };
        let display_index = layout
            .index_for_position(position)
            .unwrap_or_else(|index| index);
        self.display_offset_to_content(display_index)
    }

    fn exact_display_index_for_position(&self, position: Point<Pixels>) -> Option<usize> {
        let layout = self.last_layout.as_ref()?;
        let lines = layout.line_layouts();
        if lines.is_empty() {
            return None;
        }
        let bounds = layout.bounds();
        if !bounds.contains(&position) {
            return None;
        }
        let line_height = layout.line_height();
        let mut line_origin = bounds.origin;
        let mut line_start_ix = 0;
        for (line_ix, line) in lines.iter().enumerate() {
            let line_height_total = line.size(line_height).height;
            let line_bottom = line_origin.y + line_height_total;
            let is_last = line_ix + 1 == lines.len();
            if position.y < line_bottom || (is_last && position.y <= bounds.bottom()) {
                let local_y = (position.y - line_origin.y)
                    .clamp(px(0.0), (line_height_total - px(0.001)).max(px(0.0)));
                let local_pos = point(position.x - line_origin.x, local_y);
                return line
                    .index_for_position(local_pos, line_height)
                    .ok()
                    .map(|idx| line_start_ix + idx);
            }
            line_origin.y = line_bottom;
            line_start_ix += line.len() + 1;
        }
        None
    }

    fn caret_index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let Some(layout) = self.last_layout.as_ref() else {
            return 0;
        };
        let lines = layout.line_layouts();
        if lines.is_empty() {
            return 0;
        }
        let bounds = layout.bounds();
        if position.y < bounds.top() {
            return 0;
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        let line_height = layout.line_height();
        let mut line_origin = bounds.origin;
        let mut line_start_ix = 0;
        for (line_ix, line) in lines.iter().enumerate() {
            let line_height_total = line.size(line_height).height;
            let line_bottom = line_origin.y + line_height_total;
            let is_last = line_ix + 1 == lines.len();
            if position.y < line_bottom || (is_last && position.y <= bounds.bottom()) {
                let local_y = (position.y - line_origin.y)
                    .clamp(px(0.0), (line_height_total - px(0.001)).max(px(0.0)));
                let local_pos = point(position.x - line_origin.x, local_y);
                let display_ix = line_start_ix
                    + line
                        .closest_index_for_position(local_pos, line_height)
                        .unwrap_or_else(|index| index);
                return self.display_offset_to_content(display_ix);
            }
            line_origin.y = line_bottom;
            line_start_ix += line.len() + 1;
        }
        self.content.len()
    }

    fn visible_text_bounds(&self) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        if layout.line_layouts().is_empty() {
            return None;
        }
        let bounds = layout.bounds();
        let visible = match self.last_clip_bounds {
            Some(clip) => bounds.intersect(&clip),
            None => bounds,
        };
        (visible.size.width > px(0.0) && visible.size.height > px(0.0)).then_some(visible)
    }

    fn look_up_range(&self, raw_range: Range<usize>) -> Option<(LookUpRequest, String)> {
        const MAX_SLICE_BYTES: usize = 512;
        if self.masked || self.content.is_empty() {
            return None;
        }
        let layout = self.last_layout.as_ref()?.clone();
        if layout.line_layouts().is_empty() {
            return None;
        }
        let start = clamp_char_boundary(&self.content, raw_range.start);
        let mut end = clamp_char_boundary(&self.content, raw_range.end);
        if start >= end || self.content[start..end].trim().is_empty() {
            return None;
        }
        if end - start > MAX_SLICE_BYTES {
            end = clamp_char_boundary(&self.content, start + MAX_SLICE_BYTES);
            if start >= end {
                return None;
            }
        }
        let preview = self.content[start..end].to_owned();
        let line = logical_line_range(&self.content, start);
        let (slice_start, slice_end) = if end <= line.end {
            let s = clamp_char_boundary(
                &self.content,
                start.saturating_sub(MAX_SLICE_BYTES / 2).max(line.start),
            );
            let mut e = end.saturating_add(MAX_SLICE_BYTES / 2).min(line.end);
            while e < line.end && !self.content.is_char_boundary(e) {
                e += 1;
            }
            (s.min(start), e.max(end))
        } else {
            (start, end)
        };
        let slice_text = self.content[slice_start..slice_end].to_owned();
        let target_start = utf8_offset_to_utf16(&slice_text, start - slice_start);
        let target_end = utf8_offset_to_utf16(&slice_text, end - slice_start);
        let display_start = self.content_offset_to_display(start);
        let font_size = baseline_origin_for_display_index(&layout, display_start)
            .map_or(13.5, |(_, size)| size);
        let slice_clone = slice_text.clone();
        let content_clone = self.content.clone();
        let atoms_clone = self.atoms.clone();
        let baseline_origin = Rc::new(move |adjusted_utf16: Range<usize>| {
            let local_byte = utf16_offset_to_utf8(&slice_clone, adjusted_utf16.start);
            let content_byte =
                snap_atom_offset(&atoms_clone, (slice_start + local_byte).min(slice_end));
            let display_byte = clamp_char_boundary(&content_clone, content_byte);
            baseline_origin_for_display_index(&layout, display_byte)
                .map_or_else(|| layout.bounds().origin, |(pt, _)| pt)
        });
        Some((
            LookUpRequest {
                text: slice_text,
                target_utf16: target_start..target_end,
                font_size,
                font_family: self.last_font_family.as_deref().map(str::to_owned),
                baseline_origin,
            },
            preview,
        ))
    }

    /// Resolve a macOS Look Up request under `position` (in window coordinates).
    pub fn look_up_request_at(&self, position: Point<Pixels>) -> Option<(LookUpRequest, String)> {
        const CONTEXT_RADIUS_BYTES: usize = 256;
        if self.masked || self.content.is_empty() {
            return None;
        }
        let visible = self.visible_text_bounds()?;
        if !visible.contains(&position) {
            return None;
        }
        let display_index = self.exact_display_index_for_position(position)?;
        let offset = self.display_offset_to_content(display_index);
        if !self.selected_range.is_empty()
            && self.selected_range.start <= offset
            && offset < self.selected_range.end
        {
            return self.look_up_range(self.selected_range.clone());
        }
        let word = self.snap_selection(word_range_at(&self.content, offset));
        if word.is_empty() || self.content[word.clone()].trim().is_empty() {
            return None;
        }
        let layout = self.last_layout.as_ref()?.clone();
        let line = logical_line_range(&self.content, offset);
        let slice_start = clamp_char_boundary(
            &self.content,
            offset.saturating_sub(CONTEXT_RADIUS_BYTES).max(line.start),
        )
        .min(word.start);
        let mut slice_end = offset
            .saturating_add(CONTEXT_RADIUS_BYTES)
            .min(line.end)
            .max(word.end);
        while slice_end < line.end && !self.content.is_char_boundary(slice_end) {
            slice_end += 1;
        }
        let slice_text = self.content[slice_start..slice_end].to_owned();
        let utf16_pos = utf8_offset_to_utf16(&slice_text, offset - slice_start);
        let display_offset = self.content_offset_to_display(offset);
        let font_size = baseline_origin_for_display_index(&layout, display_offset)
            .map_or(13.5, |(_, size)| size);
        let slice_clone = slice_text.clone();
        let content_clone = self.content.clone();
        let atoms_clone = self.atoms.clone();
        let baseline_origin = Rc::new(move |adjusted_utf16: Range<usize>| {
            let local_byte = utf16_offset_to_utf8(&slice_clone, adjusted_utf16.start);
            let content_byte =
                snap_atom_offset(&atoms_clone, (slice_start + local_byte).min(slice_end));
            let display_byte = clamp_char_boundary(&content_clone, content_byte);
            baseline_origin_for_display_index(&layout, display_byte)
                .map_or_else(|| layout.bounds().origin, |(pt, _)| pt)
        });
        Some((
            LookUpRequest {
                text: slice_text,
                target_utf16: utf16_pos..utf16_pos,
                font_size,
                font_family: self.last_font_family.as_deref().map(str::to_owned),
                baseline_origin,
            },
            self.content[word].to_owned(),
        ))
    }

    /// Resolve a macOS Look Up request for the active selection or word at caret.
    pub fn look_up_request_at_selection(&self) -> Option<(LookUpRequest, String)> {
        if self.masked || self.content.is_empty() {
            return None;
        }
        if !self.selected_range.is_empty() {
            return self.look_up_range(self.selected_range.clone());
        }
        let cursor = self.cursor_offset();
        let word = self.snap_selection(md_word_range(&self.content, cursor));
        self.look_up_range(word)
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.vertical_navigation = None;
        self.extend_selection_to(offset);
        self.pause_blink_cursor(cx);
        cx.notify();
    }

    /// Move the selection's live end to `offset`, keeping the soft-wrap
    /// affinity for callers that track a row themselves.
    fn extend_selection_to(&mut self, offset: usize) {
        let offset = self.snap_caret(offset, self.cursor_offset());
        match self.selection_granularity {
            SelectionGranularity::Character => {
                if self.selection_reversed {
                    self.selected_range.start = offset;
                } else {
                    self.selected_range.end = offset;
                }
                if self.selected_range.end < self.selected_range.start {
                    self.selection_reversed = !self.selection_reversed;
                    self.selected_range = self.selected_range.end..self.selected_range.start;
                }
                if let Some(word_range) = self.selected_word_range.as_ref() {
                    self.selected_range.start = self.selected_range.start.min(word_range.start);
                    self.selected_range.end = self.selected_range.end.max(word_range.end);
                }
            }
            SelectionGranularity::Word => {
                let anchor = self.selected_word_range.clone().unwrap_or(offset..offset);
                let head = self.snap_selection(word_range_at(&self.content, offset));
                let head_start = if head.is_empty() { offset } else { head.start };
                let head_end = if head.is_empty() { offset } else { head.end };
                if offset < anchor.start {
                    self.selected_range = head_start.min(anchor.start)..anchor.end;
                    self.selection_reversed = true;
                } else if offset >= anchor.end {
                    self.selected_range = anchor.start..head_end.max(anchor.end);
                    self.selection_reversed = false;
                } else {
                    self.selected_range = anchor;
                    self.selection_reversed = false;
                }
            }
            SelectionGranularity::Line => {
                if self.mode == FieldMode::SingleLine {
                    self.selected_range = 0..self.content.len();
                    self.selection_reversed = false;
                } else {
                    let anchor = self.selected_word_range.clone().unwrap_or(offset..offset);
                    let head = self.snap_selection(logical_line_range(&self.content, offset));
                    if offset < anchor.start {
                        self.selected_range = head.start..anchor.end;
                        self.selection_reversed = true;
                    } else if offset > anchor.end {
                        self.selected_range = anchor.start..head.end;
                        self.selection_reversed = false;
                    } else {
                        self.selected_range = anchor;
                        self.selection_reversed = false;
                    }
                }
            }
        }
        self.selected_range = self.snap_selection(self.selected_range.clone());
    }

    /// Shift atoms after a splice of `inserted` bytes over `range`. An atom
    /// the splice cuts into, or covers, stops being one; an insertion at
    /// either edge leaves it whole.
    fn splice_atoms(&mut self, range: &Range<usize>, inserted: usize) {
        if self.atoms.is_empty() {
            return;
        }
        self.atoms.retain_mut(|atom| {
            if atom.end <= range.start {
                return true;
            }
            if atom.start >= range.end {
                atom.start = atom.start - range.len() + inserted;
                atom.end = atom.end - range.len() + inserted;
                return true;
            }
            false
        });
    }

    /// Record the atoms an edit left as its undo step's "after" state. The
    /// newest step is always the one that edit recorded or extended.
    fn sync_history_atoms(&mut self) {
        if let Some(last) = self.history.undo.last_mut() {
            last.atoms_after.clone_from(&self.atoms);
        }
    }

    fn atom_containing(&self, offset: usize) -> Option<&PromptToken> {
        self.atoms
            .iter()
            .find(|atom| atom.start < offset && offset < atom.end)
    }

    /// Keep a caret off an atom's interior: past it in the direction of
    /// travel from `from`, or to the nearer edge without one.
    fn snap_caret(&self, offset: usize, from: usize) -> usize {
        let Some(atom) = self.atom_containing(offset) else {
            return offset;
        };
        if offset < from {
            atom.start
        } else if offset > from || atom.end - offset < offset - atom.start {
            atom.end
        } else {
            atom.start
        }
    }

    /// Grow a selection so it takes any atom it touches whole.
    fn snap_selection(&self, range: Range<usize>) -> Range<usize> {
        if range.is_empty() {
            let caret = self.snap_caret(range.start, range.start);
            return caret..caret;
        }
        let start = self
            .atom_containing(range.start)
            .map_or(range.start, |atom| atom.start);
        let end = self
            .atom_containing(range.end)
            .map_or(range.end, |atom| atom.end);
        start..end.max(start)
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for character in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += character.len_utf16();
            utf8_offset += character.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for character in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += character.len_utf8();
            utf16_offset += character.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range.start);
        let end = self.offset_from_utf16(range.end);
        start.min(end)..start.max(end)
    }

    /// Resolves a range whose endpoints count UTF-16 units from `base`, the
    /// form macOS uses for everything relative to the marked text. The offsets
    /// have to be added in UTF-16 before the conversion; converting first and
    /// adding to `base` overshoots once anything multi-byte precedes it.
    fn range_from_relative_utf16(&self, base: usize, range: &Range<usize>) -> Range<usize> {
        let base_utf16 = self.offset_to_utf16(base);
        self.range_from_utf16(
            &(base_utf16.saturating_add(range.start)..base_utf16.saturating_add(range.end)),
        )
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        if let Some(atom) = self
            .atoms
            .iter()
            .find(|atom| atom.start < offset && offset <= atom.end)
        {
            return atom.start;
        }
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(index, _)| (index < offset).then_some(index))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        if let Some(atom) = self
            .atoms
            .iter()
            .find(|atom| atom.start <= offset && offset < atom.end)
        {
            return atom.end;
        }
        self.content
            .grapheme_indices(true)
            .find_map(|(index, _)| (index > offset).then_some(index))
            .unwrap_or(self.content.len())
    }
}

const MASK_CHAR: char = '•';

fn clamp_char_boundary(text: &str, offset: usize) -> usize {
    let mut boundary = offset.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    boundary
}

fn masked_display_text(content: &str) -> String {
    let mut masked = String::with_capacity(content.len() * MASK_CHAR.len_utf8());
    for ch in content.chars() {
        masked.push(if ch == '\n' { '\n' } else { MASK_CHAR });
    }
    masked
}

/// Atoms that fit `content`, sorted, with any overlap dropped.
#[derive(serde::Serialize, serde::Deserialize)]
struct AtomClipboard {
    raku_prompt_tokens: Vec<PromptToken>,
}

fn previous_word_boundary(content: &str, offset: usize) -> usize {
    content[..offset]
        .split_word_bound_indices()
        .rev()
        .find(|(_, segment)| !segment.chars().all(char::is_whitespace))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

fn next_word_boundary(content: &str, offset: usize) -> usize {
    content[offset..]
        .split_word_bound_indices()
        .find(|(_, segment)| !segment.chars().all(char::is_whitespace))
        .map(|(index, segment)| offset + index + segment.len())
        .unwrap_or(content.len())
}

fn logical_line_range(content: &str, offset: usize) -> Range<usize> {
    let offset = clamp_char_boundary(content, offset);
    let start = content[..offset].rfind('\n').map_or(0, |index| index + 1);
    let end = content[offset..]
        .find('\n')
        .map_or(content.len(), |index| offset + index);
    start..end
}

fn snap_atom_offset(atoms: &[PromptToken], offset: usize) -> usize {
    atoms
        .iter()
        .find(|atom| atom.start < offset && offset < atom.end)
        .map_or(offset, |atom| atom.start)
}

fn baseline_origin_for_display_index(
    layout: &TextLayout,
    display_index: usize,
) -> Option<(Point<Pixels>, f32)> {
    let lines = layout.line_layouts();
    if lines.is_empty() {
        return None;
    }
    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let index = display_index.min(layout.len());
    let mut row_top = bounds.top();
    let mut line_start = 0;

    for (line_ix, line) in lines.iter().enumerate() {
        let line_end = line_start + line.len();
        let unwrapped = &line.unwrapped_layout;
        let wrap_boundaries = line.wrap_boundaries();
        let row_count = wrap_boundaries.len() + 1;
        let mut row_start = line_start;
        let mut row_start_x = Pixels::ZERO;

        if index <= line_end || line_ix + 1 == lines.len() {
            for row_ix in 0..row_count {
                let (row_end, row_end_x) = if let Some(boundary) = wrap_boundaries.get(row_ix) {
                    let glyph = &unwrapped.runs[boundary.run_ix].glyphs[boundary.glyph_ix];
                    (line_start + glyph.index, glyph.position.x)
                } else {
                    (line_end, unwrapped.width)
                };
                let is_last_row_of_line = row_ix + 1 == row_count;
                if index < row_end || is_last_row_of_line {
                    let clamped = index.clamp(row_start, row_end);
                    let x =
                        bounds.left() + unwrapped.x_for_index(clamped - line_start) - row_start_x;
                    let padding_top = (line_height - unwrapped.ascent - unwrapped.descent) / 2.0;
                    let baseline_y = row_top + padding_top + unwrapped.ascent;
                    return Some((point(x, baseline_y), f32::from(unwrapped.font_size)));
                }
                row_start = row_end;
                row_start_x = row_end_x;
                row_top += line_height;
            }
        } else {
            row_top += line_height * row_count as f32;
        }
        line_start = line_end + 1;
    }
    None
}

fn word_range_at(content: &str, offset: usize) -> Range<usize> {
    content
        .split_word_bound_indices()
        .find_map(|(index, segment)| {
            let range = index..index + segment.len();
            range.contains(&offset).then_some(range)
        })
        .unwrap_or(offset..offset)
}

impl EventEmitter<InputEvent> for TextInput {}
impl EventEmitter<MediaPaste> for TextInput {}
impl EventEmitter<TextSnippetPaste> for TextInput {}
impl EventEmitter<SessionLinkPaste> for TextInput {}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
        self.history.finalize_composition();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        // While text is marked, macOS reports replacement ranges relative to
        // the marked text, so the marked span itself is the commit target —
        // Zed's reading of the protocol. Absolute ranges only arrive outside
        // composition (e.g. the Accessibility Keyboard's completions).
        let composing = self.marked_range.is_some();
        let range = self.marked_range.clone().unwrap_or_else(|| {
            self.snap_selection({
                range_utf16
                    .as_ref()
                    .map(|range| self.range_from_utf16(range))
                    .unwrap_or(self.selected_range.clone())
            })
        });
        if !composing && self.content.get(range.clone()) == Some(new_text) {
            let offset = range.start + new_text.len();
            self.selected_range = offset..offset;
            self.selection_reversed = false;
            self.vertical_navigation = None;
            self.pause_blink_cursor(cx);
            cx.notify();
            return;
        }
        self.record_edit_history(&range, new_text, composing);
        let previous = self.content.clone();
        self.content =
            (self.content[..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        self.splice_atoms(&range, new_text.len());
        self.sync_history_atoms();
        let offset = range.start + new_text.len();
        self.selected_range = offset..offset;
        self.marked_range = None;
        self.vertical_navigation = None;
        if composing {
            self.history.finalize_composition();
        }
        self.refresh_highlight();
        self.pause_blink_cursor(cx);
        if previous != self.content {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        // A range arriving while text is marked is relative to the marked
        // text, and clipped to it the way Zed clips; only without marked
        // text is it absolute.
        let range = match (range_utf16.as_ref(), self.marked_range.as_ref()) {
            (Some(range_utf16), Some(marked)) => {
                let absolute = self.range_from_relative_utf16(marked.start, range_utf16);
                let start = absolute.start.clamp(marked.start, marked.end);
                let end = absolute.end.clamp(marked.start, marked.end);
                start.min(end)..start.max(end)
            }
            (Some(range_utf16), None) => self.range_from_utf16(range_utf16),
            (None, Some(marked)) => marked.start.min(marked.end)..marked.start.max(marked.end),
            (None, None) => self.selected_range.clone(),
        };
        let range = if self.marked_range.is_none() {
            self.snap_selection(range)
        } else {
            range
        };
        self.record_edit_history(&range, new_text, true);
        let previous = self.content.clone();
        self.content =
            (self.content[..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        self.splice_atoms(&range, new_text.len());
        self.sync_history_atoms();
        self.marked_range =
            (!new_text.is_empty()).then_some(range.start..range.start + new_text.len());
        // Empty composition text is a cancel; close its undo step so a
        // netted-out composition leaves no trace.
        if self.marked_range.is_none() {
            self.history.finalize_composition();
        }
        // The composition's selection is also relative to the marked text,
        // which now starts at `range.start`.
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|new_range| self.range_from_relative_utf16(range.start, new_range))
            .unwrap_or_else(|| {
                let offset = range.start + new_text.len();
                offset..offset
            });
        self.vertical_navigation = None;
        self.pause_blink_cursor(cx);
        if previous != self.content {
            cx.emit(InputEvent::Edited);
        }
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let start = layout.position_for_index(self.content_offset_to_display(range.start))?;
        let end = layout.position_for_index(self.content_offset_to_display(range.end))?;
        let line_height = layout.line_height();
        if start.y == end.y {
            Some(Bounds::from_corners(
                start,
                point(end.x, end.y + line_height),
            ))
        } else {
            Some(Bounds::from_corners(
                point(bounds.left(), start.y),
                point(bounds.right(), end.y + line_height),
            ))
        }
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.last_layout.as_ref()?;
        if layout.line_layouts().is_empty() || !layout.bounds().contains(&point) {
            return None;
        }
        let display_index = layout
            .index_for_position(point)
            .unwrap_or_else(|index| index);
        let utf8_index = self.display_offset_to_content(display_index);
        Some(self.offset_to_utf16(utf8_index))
    }
}

fn visual_row_count(layout: &TextLayout) -> usize {
    layout
        .line_layouts()
        .iter()
        .map(|line| line.wrap_boundaries().len() + 1)
        .sum()
}

/// Resolve the closest caret offset on one rendered row for a desired x.
/// GPUI's whole-text `position_for_index` intentionally gives a soft-wrap
/// boundary to the preceding row, so this works against the concrete wrapped
/// row and returns its unambiguous caret x as well as the byte offset.
fn visual_row_offset_for_x(
    layout: &TextLayout,
    visual_row: usize,
    goal_x: Pixels,
) -> Option<(usize, Pixels)> {
    let line_height = layout.line_height();
    let mut first_visual_row = 0;
    let mut first_byte = 0;

    for line in layout.line_layouts() {
        let line_row_count = line.wrap_boundaries().len() + 1;
        if visual_row < first_visual_row + line_row_count {
            let row_in_line = visual_row - first_visual_row;
            let local_offset = line
                .closest_index_for_position(
                    point(goal_x, line_height * (row_in_line as f32 + 0.5)),
                    line_height,
                )
                .unwrap_or_else(|offset| offset);
            let row_start = row_in_line
                .checked_sub(1)
                .and_then(|boundary_index| line.wrap_boundaries().get(boundary_index))
                .map(|boundary| {
                    line.unwrapped_layout.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index
                })
                .unwrap_or(0);
            let cursor_x = line.unwrapped_layout.x_for_index(local_offset)
                - line.unwrapped_layout.x_for_index(row_start);
            return Some((first_byte + local_offset, cursor_x));
        }
        first_visual_row += line_row_count;
        // TextLayout separates its newline-delimited shaped lines by the one
        // source byte occupied by `\n`.
        first_byte += line.len() + 1;
    }
    None
}

fn cursor_should_be_visible(
    window_active: bool,
    input_focused: bool,
    context_menu_preserves_focus: bool,
    blink_visible: bool,
) -> bool {
    window_active && (context_menu_preserves_focus || (input_focused && blink_visible))
}

/// Horizontal scroll for a focused single-line field, reconciled every frame
/// against the selection the way Zed's `autoscroll_horizontally` resolves an
/// autoscroll request. `start_x`/`head_x`/`end_x` are text-relative pixel
/// positions of the selection edges (all equal for a caret), `em` is one
/// character advance of lookahead kept past the caret, and `previous` is last
/// frame's scroll, moved as little as possible:
/// - a caret, or a selection that fits, is revealed whole plus the lookahead;
/// - a partial selection too wide to fit follows its head, the way a native
///   field tracks shift+End;
/// - a whole-content selection holds still — native `selectAll` never moves
///   the view, which keeps the focus shortcut on the address bar showing the host.
fn single_line_scroll(
    previous: Pixels,
    viewport: Pixels,
    em: Pixels,
    text_width: Pixels,
    (start_x, head_x, end_x): (Pixels, Pixels, Pixels),
    whole_content_selected: bool,
) -> Pixels {
    let max_scroll = (text_width + em - viewport).max(px(0.));
    let scroll = previous.min(max_scroll).max(px(0.));
    let (target_left, target_right) = if end_x - start_x + em <= viewport {
        (start_x, end_x + em)
    } else if whole_content_selected {
        return scroll;
    } else {
        (head_x, head_x + em)
    };
    if target_left < scroll {
        target_left
    } else if target_right > scroll + viewport {
        target_right - viewport
    } else {
        scroll
    }
}

/// Vertical analogue of [`single_line_scroll`] for a composer-mode field
/// capped at [`AUTO_HEIGHT_MAX`]: scroll the viewport the minimum needed
/// to keep the caret inside it. `caret_top` is the caret's window position in
/// this frame's already-scrolled layout, and the container consumed this
/// frame's offset before prepainting children, so a correction lands on the
/// next frame — which this requests.
fn follow_caret(
    caret_top: Point<Pixels>,
    line_height: Pixels,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
) {
    let viewport = scroll_handle.bounds();
    if viewport.size.height <= px(0.) {
        return;
    }
    let offset = scroll_handle.offset();
    let mut y = offset.y;
    let caret_bottom = caret_top.y + line_height;
    if caret_bottom > viewport.bottom() {
        y -= caret_bottom - viewport.bottom();
    } else if caret_top.y < viewport.top() {
        y += viewport.top() - caret_top.y;
    }
    let y = y.clamp(-scroll_handle.max_offset().y, px(0.));
    if (y - offset.y).abs() > px(0.5) {
        scroll_handle.set_offset(point(offset.x, y));
        window.request_animation_frame();
    }
}

/// Center the painted caret over the line's shaped glyph box (`ascent +
/// descent`) instead of stretching it across the full row leading, matching
/// GPUI's `paint_line` vertical centering. Clamps to `line_height` when a
/// fallback font exceeds it or no line metrics are available.
fn caret_vertical_bounds(
    row_origin: Point<Pixels>,
    line_height: Pixels,
    text_height: Option<Pixels>,
) -> (Point<Pixels>, Pixels) {
    let Some(text_height) = text_height else {
        return (row_origin, line_height);
    };
    if text_height <= Pixels::ZERO || text_height >= line_height {
        return (row_origin, line_height);
    }
    let padding_top = (line_height - text_height) / 2.0;
    (point(row_origin.x, row_origin.y + padding_top), text_height)
}

struct InputElement {
    input: Entity<TextInput>,
}

impl InputElement {
    /// For a single-line field, the bounds the text is actually laid out
    /// at: the unwrapped line anchored `scroll_offset` left of the
    /// clipped viewport so the caret stays in view. `None` for wrapping
    /// fields, which lay out at their element bounds. Also reconciles the
    /// scroll for this frame, so the caller must prepaint at the returned
    /// bounds for index↔position math to agree with what is painted.
    fn single_line_text_bounds(
        &self,
        bounds: Bounds<Pixels>,
        layout_state: &mut InputLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let (focused, selection, whole_content_selected, previous_scroll) = {
            let input = self.input.read(cx);
            if input.mode != FieldMode::SingleLine {
                return None;
            }
            (
                input.is_visually_focused(window),
                (
                    input.content_offset_to_display(input.selected_range.start),
                    input.content_offset_to_display(input.cursor_offset()),
                    input.content_offset_to_display(input.selected_range.end),
                ),
                !input.content.is_empty() && input.selected_range == (0..input.content.len()),
                input.scroll_offset,
            )
        };
        // Anchor the line at the natural origin first so index → position
        // can measure it; the definitive prepaint happens at the scrolled
        // origin returned from here.
        layout_state.text.prepaint(
            None,
            None,
            bounds,
            &mut layout_state.text_layout_state,
            window,
            cx,
        );
        let layout = layout_state.text.layout().clone();
        let x_for_index = |index: usize| {
            layout
                .position_for_index(index)
                .map_or(px(0.), |position| position.x - bounds.origin.x)
        };
        let text_width = x_for_index(layout.len());
        let scroll = if focused {
            let style = window.text_style();
            let font_id = window.text_system().resolve_font(&style.font());
            let font_size = style.font_size.to_pixels(window.rem_size());
            let em = window
                .text_system()
                .em_advance(font_id, font_size)
                .unwrap_or(px(8.));
            single_line_scroll(
                previous_scroll,
                bounds.size.width,
                em,
                text_width,
                (
                    x_for_index(selection.0),
                    x_for_index(selection.1),
                    x_for_index(selection.2),
                ),
                whole_content_selected,
            )
        } else {
            px(0.)
        };
        self.input
            .update(cx, |input, _| input.scroll_offset = scroll);
        Some(Bounds::new(
            point(bounds.origin.x - scroll, bounds.origin.y),
            size(bounds.size.width.max(text_width), bounds.size.height),
        ))
    }
}

/// Color for placeholder and trailing-hint text.
///
/// gpui dilates glyphs whose color is light (luminance ≥ 0.6), which catches
/// the light theme's ghost grey and draws it heavier than typed text.
/// Translucent black composites to the same grey on the white composer
/// without tripping that.
fn ghost_text_color(theme: &Theme) -> Hsla {
    if theme.is_dark {
        theme.text_ghost
    } else {
        gpui::hsla(0.0, 0.0, 0.0, 1.0 - theme.text_ghost.l)
    }
}

/// Paint a single-line ellipsized post-turn prediction inside an empty
/// composer without affecting its text layout height. Reserves trailing room
/// for the `Tab` badge.
fn paint_prediction(
    prediction: SharedString,
    layout: &TextLayout,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    const TAB_BADGE_RESERVED_PX: f32 = 48.0;
    let style = window.text_style();
    let font = style.font();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let available = bounds.size.width - px(TAB_BADGE_RESERVED_PX);
    if available < font_size * 2.0 {
        return;
    }
    let run = TextRun {
        len: prediction.len(),
        font: font.clone(),
        color: ghost_text_color(&Theme::current(cx)),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs = [run];
    let (text, runs) = window
        .text_system()
        .line_wrapper(font, font_size)
        .truncate_line(prediction, available, "…", &runs, gpui::TruncateFrom::End);
    let line = window
        .text_system()
        .shape_line(text, font_size, &runs, None);
    let line_height = layout.line_height().max(window.line_height());
    let _ = line.paint(
        bounds.origin,
        line_height,
        gpui::TextAlign::Left,
        None,
        window,
        cx,
    );
}

/// Paint `hint` as ghost text where the content ends, truncated with an
/// ellipsis to the room left on that row. Shaping goes through the window's
/// line cache, so a steady hint costs no reshaping frame to frame.
fn paint_trailing_hint(
    hint: SharedString,
    content_len: usize,
    layout: &TextLayout,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(origin) = layout.position_for_index(content_len) else {
        return;
    };
    let style = window.text_style();
    let font = style.font();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let available = bounds.right() - origin.x;
    // Under a couple of glyphs of room an ellipsis alone says nothing.
    if available < font_size * 2.0 {
        return;
    }
    let run = TextRun {
        len: hint.len(),
        font: font.clone(),
        color: ghost_text_color(&Theme::current(cx)),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let runs = [run];
    let (text, runs) = window
        .text_system()
        .line_wrapper(font, font_size)
        .truncate_line(hint, available, "…", &runs, gpui::TruncateFrom::End);
    let line = window
        .text_system()
        .shape_line(text, font_size, &runs, None);
    let _ = line.paint(
        origin,
        layout.line_height(),
        gpui::TextAlign::Left,
        None,
        window,
        cx,
    );
}

struct InputLayoutState {
    text: StyledText,
    text_layout_state: (),
}

struct PrepaintState {
    cursor: Option<PaintQuad>,
}

/// Find-match washes layered into [`input_text_runs`]: every match gets
/// `match_color`, and the one navigation is on gets `active_color`, which also
/// wins over the selection wash so the current match keeps its identity while
/// selected — the way a find widget conventionally paints it.
struct SearchPaint<'a> {
    /// Atomic tokens (mentions), drawn in `atom_color`.
    atoms: &'a [PromptToken],
    atom_color: Hsla,
    matches: &'a [Range<usize>],
    active: Option<&'a Range<usize>>,
    match_color: Hsla,
    active_color: Hsla,
}

impl SearchPaint<'static> {
    fn none() -> Self {
        Self {
            atoms: &[],
            atom_color: gpui::transparent_black(),
            matches: &[],
            active: None,
            match_color: gpui::transparent_black(),
            active_color: gpui::transparent_black(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn input_text_runs(
    display_len: usize,
    base_run: TextRun,
    selected_range: Option<&Range<usize>>,
    marked_range: Option<&Range<usize>>,
    selection_color: Hsla,
    highlight: &[(Range<usize>, TokenClass)],
    token_color: impl Fn(TokenClass) -> Hsla,
    search: SearchPaint,
) -> Vec<TextRun> {
    let mut boundaries = vec![0, display_len];
    for range in [selected_range, marked_range].into_iter().flatten() {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    for (range, _) in highlight {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    for range in search.matches {
        boundaries.push(range.start.min(display_len));
        boundaries.push(range.end.min(display_len));
    }
    for atom in search.atoms {
        boundaries.push(atom.start.min(display_len));
        boundaries.push(atom.end.min(display_len));
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    // Token and match lists are sorted and non-overlapping, and every one of
    // their edges is a boundary, so each window has exactly one candidate —
    // found by binary search, keeping this linear-ish in the token count
    // rather than quadratic.
    let covering_match = |start: usize, end: usize| -> bool {
        let index = search.matches.partition_point(|range| range.end <= start);
        search
            .matches
            .get(index)
            .is_some_and(|range| range.start <= start && range.end >= end)
    };

    boundaries
        .windows(2)
        .filter_map(|boundary| {
            let start = boundary[0];
            let end = boundary[1];
            let token_index = highlight.partition_point(|(range, _)| range.end <= start);
            let atom_index = search.atoms.partition_point(|atom| atom.end <= start);
            let in_atom = search
                .atoms
                .get(atom_index)
                .is_some_and(|atom| atom.start <= start && atom.end >= end);
            let color = if in_atom {
                search.atom_color
            } else {
                highlight
                    .get(token_index)
                    .filter(|(range, _)| range.start <= start && range.end >= end)
                    .map_or(base_run.color, |(_, class)| token_color(*class))
            };
            let background_color = if search
                .active
                .is_some_and(|range| range.start <= start && range.end >= end)
            {
                Some(search.active_color)
            } else if selected_range.is_some_and(|range| range.start < end && range.end > start) {
                Some(selection_color)
            } else if covering_match(start, end) {
                Some(search.match_color)
            } else {
                None
            };
            (start < end).then(|| TextRun {
                len: end - start,
                color,
                background_color,
                underline: marked_range
                    .filter(|range| range.start < end && range.end > start)
                    .map(|_| UnderlineStyle {
                        color: Some(base_run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                ..base_run.clone()
            })
        })
        .collect()
}

impl IntoElement for InputElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for InputElement {
    type RequestLayoutState = InputLayoutState;
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let input = self.input.read(cx);
        let content = input.content.clone();
        let style = window.text_style();
        let theme = Theme::current(cx);
        let content_is_empty = content.is_empty();
        let masked = input.masked;
        let display_selected =
            (!content_is_empty).then(|| input.content_range_to_display(&input.selected_range));
        let display_marked = (!content_is_empty)
            .then(|| {
                input
                    .marked_range
                    .as_ref()
                    .map(|range| input.content_range_to_display(range))
            })
            .flatten();
        let code_editor = input.code_editor;
        let code_theme = raku_md::code_theme::CodeTheme::from_theme(&theme);
        let (display_text, text_color, selected_range, marked_range) = if content_is_empty {
            if input.prediction.is_some() {
                // Keep one transparent space in layout so caret index 0 and
                // line height remain valid without resizing for long predictions.
                (
                    SharedString::from(" "),
                    gpui::transparent_black(),
                    None,
                    None,
                )
            } else {
                (
                    input.placeholder.clone(),
                    ghost_text_color(&theme),
                    None,
                    None,
                )
            }
        } else if masked {
            (
                SharedString::from(masked_display_text(&content)),
                if code_editor {
                    code_theme.foreground()
                } else {
                    style.color
                },
                display_selected.as_ref(),
                display_marked.as_ref(),
            )
        } else {
            (
                content,
                if code_editor {
                    code_theme.foreground()
                } else {
                    style.color
                },
                display_selected.as_ref(),
                display_marked.as_ref(),
            )
        };
        let base_run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let palette = raku_md::render::Palette::from_theme(&theme);
        let search = if content_is_empty || masked {
            SearchPaint::none()
        } else {
            SearchPaint {
                atoms: &input.atoms,
                atom_color: theme.accent,
                matches: &input.search_matches,
                active: input
                    .active_search_match
                    .and_then(|index| input.search_matches.get(index)),
                match_color: theme.warning.opacity(0.22),
                active_color: theme.warning.opacity(0.5),
            }
        };
        let runs = input_text_runs(
            display_text.len(),
            base_run,
            selected_range,
            marked_range,
            if code_editor {
                code_theme.selection()
            } else {
                theme.inverse.opacity(0.18)
            },
            if content_is_empty || masked {
                &[]
            } else {
                &input.highlight
            },
            |class| palette.token(class),
            search,
        );
        let mut text = StyledText::new(display_text).with_runs(runs);
        let (layout_id, text_layout_state) = text.request_layout(id, inspector_id, window, cx);
        (
            layout_id,
            InputLayoutState {
                text,
                text_layout_state,
            },
        )
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let text_bounds = self
            .single_line_text_bounds(bounds, layout_state, window, cx)
            .unwrap_or(bounds);
        layout_state.text.prepaint(
            None,
            None,
            text_bounds,
            &mut layout_state.text_layout_state,
            window,
            cx,
        );
        let theme = Theme::current(cx);
        let layout = layout_state.text.layout().clone();
        let (cursor_position, cursor, follow) = {
            let input = self.input.read(cx);
            let cursor = input.cursor_offset();
            let cursor_visible = cursor_should_be_visible(
                window.is_window_active(),
                input.focus_handle.is_focused(window),
                input.context_menu_preserves_visual_focus(),
                input.blink_cursor.read(cx).visible(),
            );
            // The caret's position feeds both its painted quad and the capped
            // viewport's follow below, so resolve it regardless of blink
            // phase or selection.
            let display_cursor = input.content_offset_to_display(cursor);
            let cursor_position = input
                .vertical_navigation
                .filter(|navigation| {
                    navigation.cursor_offset == cursor
                        && navigation.layout_width == layout.bounds().size.width
                })
                .map(|navigation| {
                    point(
                        layout.bounds().left() + navigation.cursor_x,
                        layout.bounds().top() + layout.line_height() * navigation.visual_row as f32,
                    )
                })
                .or_else(|| layout.position_for_index(display_cursor));
            let caret_color = if input.code_editor {
                raku_md::code_theme::CodeTheme::from_theme(&theme).caret()
            } else {
                theme.accent
            };
            let quad = (input.selected_range.is_empty() && cursor_visible)
                .then_some(cursor_position)
                .flatten()
                .map(|cursor_position| {
                    let (caret_origin, caret_height) = if input.code_editor {
                        (cursor_position, layout.line_height())
                    } else {
                        let text_height = layout
                            .line_layout_for_index(display_cursor)
                            .map(|line| line.ascent() + line.descent());
                        caret_vertical_bounds(cursor_position, layout.line_height(), text_height)
                    };
                    fill(
                        Bounds::new(caret_origin, size(px(1.5), caret_height)),
                        caret_color,
                    )
                });
            let follow = input.auto_height.then(|| {
                (
                    (cursor, input.display_len(), layout.bounds().size.width),
                    input.caret_reconciled,
                    input.scroll_handle.clone(),
                )
            });
            (cursor_position, quad, follow)
        };
        if let Some((follow_state, reconciled, scroll_handle)) = follow
            && reconciled != Some(follow_state)
        {
            if let Some(position) = cursor_position {
                follow_caret(position, layout.line_height(), &scroll_handle, window);
            }
            self.input
                .update(cx, |input, _| input.caret_reconciled = Some(follow_state));
        }
        PrepaintState { cursor }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let input = self.input.read(cx);
        let focus_handle = input.focus_handle.clone();
        let visually_focused = input.is_visually_focused(window);
        let content_len = input.display_len();
        let prediction = (input.content.is_empty() && !input.masked)
            .then(|| input.prediction.clone())
            .flatten();
        let trailing_hint = (!input.masked)
            .then(|| {
                input
                    .trailing_hint
                    .as_ref()
                    .filter(|hint| !input.content.is_empty() && hint.for_content == input.content)
                    .map(|hint| hint.hint.clone())
            })
            .flatten();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        // Element-level mouse listeners are hitbox-gated, so a drag that
        // leaves the field would freeze the selection at the border. Track
        // the drag window-level instead — like a native text view, the
        // selection keeps extending outside the bounds because
        // index_for_mouse_position clamps an outside point to the nearest
        // line edge (above maps to the start, below to the end).
        window.on_mouse_event({
            let input = self.input.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && input.read(cx).is_selecting {
                    input.update(cx, |input, cx| input.on_mouse_move(event, window, cx));
                }
            }
        });
        let text_layout = layout_state.text.layout().clone();
        let clip_bounds = window.content_mask().bounds;
        let text_style = window.text_style();
        let font_family = text_style.font_family.clone();
        if input.code_editor {
            let theme = Theme::current(cx);
            let code = raku_md::code_theme::CodeTheme::from_theme(&theme);
            let line_height = text_layout.line_height();
            let active_line = input.cursor_line();
            let paint_active = input.selected_range.is_empty();
            let has_content = !input.content.is_empty();
            let indent_unit_px = if has_content {
                let sample: SharedString = if input.indent_uses_tabs {
                    "\t".into()
                } else {
                    " ".repeat(input.indent_step as usize).into()
                };
                let font_size = text_style.font_size.to_pixels(window.rem_size());
                let run = TextRun {
                    len: sample.len(),
                    font: text_style.font(),
                    color: code.guide(),
                    ..Default::default()
                };
                window
                    .text_system()
                    .shape_line(sample, font_size, &[run], None)
                    .width()
            } else {
                Pixels::ZERO
            };
            let active_left = bounds.left() - px(6.0);
            let active_width =
                (clip_bounds.right().max(bounds.right()) - active_left).max(Pixels::ZERO);
            let mut y = bounds.origin.y;
            for (line_ix, line) in text_layout.line_layouts().iter().enumerate() {
                let row_count = line.wrap_boundaries().len() + 1;
                let line_h = line_height * row_count as f32;
                if y > clip_bounds.bottom() {
                    break;
                }
                if y + line_h >= clip_bounds.top() {
                    if paint_active && line_ix == active_line {
                        window.paint_quad(fill(
                            Bounds::new(point(active_left, y), size(active_width, line_h)),
                            code.active_line(),
                        ));
                    }
                    if has_content
                        && indent_unit_px > Pixels::ZERO
                        && let Some(&guides) = input.indent_guides.get(line_ix)
                    {
                        for level in 0..guides {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(bounds.left() + indent_unit_px * level as f32, y),
                                    size(px(1.0), line_height),
                                ),
                                code.guide(),
                            ));
                        }
                    }
                }
                y += line_h;
            }
        }
        layout_state.text.paint(
            None,
            None,
            bounds,
            &mut layout_state.text_layout_state,
            &mut (),
            window,
            cx,
        );
        if let Some(prediction) = prediction {
            paint_prediction(prediction, &text_layout, bounds, window, cx);
        }
        if let Some(hint) = trailing_hint {
            paint_trailing_hint(hint, content_len, &text_layout, bounds, window, cx);
        }
        if visually_focused && let Some(cursor) = prepaint.cursor.take() {
            window.paint_quad(cursor);
        }
        self.input.update(cx, |input, _| {
            input.last_layout = Some(text_layout);
            input.last_clip_bounds = Some(clip_bounds);
            if input.last_font_family.as_ref() != Some(&font_family) {
                input.last_font_family = Some(font_family);
            }
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        let input = cx.entity();
        let context_menu_input = input.clone();
        let scroll_handle = self.scroll_handle.clone();
        let padding_x = self.padding_x;
        let scrollbar = self
            .auto_height
            .then(|| scrollbar::vertical(&self.scroll_handle, &self.scrollbar_state));
        let field = div()
            .key_context("TextInput")
            .id("composer-field")
            .track_focus(&self.focus_handle(cx))
            .when_some(self.tab_index, |field, index| {
                field.tab_index(index).tab_stop(true)
            })
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::line_start))
            .on_action(cx.listener(Self::line_end))
            .on_action(cx.listener(Self::paragraph_start))
            .on_action(cx.listener(Self::paragraph_end))
            .on_action(cx.listener(Self::paragraph_backward))
            .on_action(cx.listener(Self::paragraph_forward))
            .on_action(cx.listener(Self::move_to_previous_word))
            .on_action(cx.listener(Self::move_to_next_word))
            .on_action(cx.listener(Self::select_to_start))
            .on_action(cx.listener(Self::select_to_end))
            .on_action(cx.listener(Self::select_to_line_start))
            .on_action(cx.listener(Self::select_to_line_end))
            .on_action(cx.listener(Self::select_to_paragraph_start))
            .on_action(cx.listener(Self::select_to_paragraph_end))
            .on_action(cx.listener(Self::select_paragraph_backward))
            .on_action(cx.listener(Self::select_paragraph_forward))
            .on_action(cx.listener(Self::select_to_previous_word))
            .on_action(cx.listener(Self::select_to_next_word))
            .on_action(cx.listener(Self::delete_to_line_start))
            .on_action(cx.listener(Self::delete_to_line_end))
            .on_action(cx.listener(Self::delete_to_paragraph_start))
            .on_action(cx.listener(Self::delete_to_paragraph_end))
            .on_action(cx.listener(Self::delete_to_previous_word))
            .on_action(cx.listener(Self::delete_to_next_word))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::enter))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::submit_steer))
            .on_action(cx.listener(Self::clear_field))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_context_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .when(
                !self.keep_focus_on_outside_click && !self.read_only,
                |field| field.on_mouse_down_out(cx.listener(Self::on_mouse_down_out)),
            )
            .w_full()
            .text_color(theme.text)
            // An auto-height field owns its metrics; any other multi-line
            // field inherits the caller's, so a gutter beside an editor can
            // rely on the same line height.
            .when(self.auto_height, |field| {
                field
                    .min_h(self.auto_height_min)
                    .max_h(self.auto_height_max)
                    .overflow_y_scroll()
                    .track_scroll(&scroll_handle)
                    .px(padding_x)
                    .map(|field| match self.auto_height_text_size {
                        Some(size) => field.line_height(size + px(8.0)).text_size(size),
                        None => field.line_height(sp(22.0)).text_size(sp(13.5)),
                    })
            })
            // A single-line field never wraps: the overlong remainder slides
            // horizontally under this clipped viewport to follow the caret —
            // no scrollbar.
            .when(self.mode == FieldMode::SingleLine, |field| {
                field.whitespace_nowrap().overflow_hidden()
            })
            .child(InputElement { input });

        context_menu(
            div().w_full().child(field).children(scrollbar),
            "composer-context-menu",
            &self.context_menu,
            move |cx| {
                let (has_selection, has_content, all_selected, read_only, masked, extras) = {
                    let input = context_menu_input.read(cx);
                    let has_selection = !input.selected_range.is_empty();
                    let has_content = !input.content.is_empty();
                    let all_selected = has_content
                        && input.selected_range.start == 0
                        && input.selected_range.end == input.content.len();
                    let extras = input
                        .context_menu_extras
                        .clone()
                        .filter(|_| has_selection && !input.masked)
                        .map(|extras| {
                            (
                                extras,
                                input.content[input.selected_range.clone()].to_owned(),
                            )
                        });
                    (
                        has_selection,
                        has_content,
                        all_selected,
                        input.read_only,
                        input.masked,
                        extras,
                    )
                };
                let can_paste = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .is_some();

                // Call the editing methods directly rather than dispatching the
                // actions: by the time an item runs, focus is still unwinding
                // from the menu card, so a dispatch would have nowhere to land.
                let run = |input: &Entity<TextInput>,
                           action: fn(
                    &mut TextInput,
                    &mut Window,
                    &mut Context<TextInput>,
                )| {
                    let input = input.clone();
                    move |window: &mut Window, cx: &mut App| {
                        let focus = input.read(cx).focus_handle.clone();
                        window.focus(&focus, cx);
                        input.update(cx, |input, cx| action(input, window, cx));
                    }
                };

                let mut items = Vec::new();
                // A read-only field cannot cut or paste; offering the entries
                // disabled would only advertise edits it never takes.
                // A masked secret field never leaks characters through cut or copy.
                if !read_only && !masked {
                    items.push(
                        MenuItem::new(
                            tr!("menu.cut"),
                            run(&context_menu_input, |input, window, cx| {
                                input.cut(&Cut, window, cx)
                            }),
                        )
                        .icon("icons/ant/scissors.svg")
                        .disabled(!has_selection),
                    );
                }
                if !masked {
                    items.push(
                        MenuItem::new(
                            tr!("menu.copy"),
                            run(&context_menu_input, |input, window, cx| {
                                input.copy(&Copy, window, cx)
                            }),
                        )
                        .icon("icons/copy.svg")
                        .disabled(!has_selection),
                    );
                }
                if !read_only {
                    items.push(
                        MenuItem::new(
                            tr!("menu.paste"),
                            run(&context_menu_input, |input, window, cx| {
                                input.paste(&Paste, window, cx)
                            }),
                        )
                        .icon("icons/ant/clipboard.svg")
                        .disabled(!can_paste),
                    );
                }
                items.push(MenuItem::Separator);
                items.push(
                    MenuItem::new(
                        tr!("menu.select_all"),
                        run(&context_menu_input, |input, window, cx| {
                            input.select_all(&SelectAll, window, cx)
                        }),
                    )
                    .icon("icons/ant/text-select.svg")
                    .disabled(!has_content || all_selected),
                );
                if let Some((extras, selected)) = extras {
                    let extra_items = extras(selected, cx);
                    if !extra_items.is_empty() {
                        items.push(MenuItem::Separator);
                        items.extend(extra_items);
                    }
                }
                items
            },
        )
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// What the composer tells its owner. `Submit` and `SubmitSteer` carry the
/// trimmed prompt; the remaining events report composer-level interactions
/// or mirror [`InputEvent`] from the embedded field.
#[derive(Clone)]
pub enum ComposerEvent {
    /// Enter: send the prompt, or queue it behind the running turn.
    Submit(String, Vec<PromptToken>),
    /// Primary modifier + Enter: deliver the prompt into the running turn
    /// instead of queueing it behind the turn.
    SubmitSteer(String, Vec<PromptToken>),
    /// Primary modifier + Enter in an empty composer: activate the oldest
    /// queued follow-up's Steer control.
    SteerQueued,
    Focus,
    Edited,
    /// Backspace in an already-empty composer — the chat idiom for "remove
    /// the last staged attachment".
    BackspaceOnEmpty,
}

/// An image or file paste, re-emitted from the embedded field's
/// [`MediaPaste`]. The owning view persists the entries and presents them as
/// attachment chips.
#[derive(Clone)]
pub struct ComposerAttachmentPaste(pub Vec<ClipboardEntry>);

/// A long text paste, re-emitted from the embedded field's
/// [`TextSnippetPaste`]. The owning view stages it as a snippet attachment.
#[derive(Clone, Debug)]
pub struct ComposerTextSnippetPaste(pub String);

#[derive(Clone, Debug)]
pub struct ComposerSessionLinkPaste(pub uuid::Uuid);

/// The prompt composer, built on [`TextInput`]: a self-sizing multi-line
/// field where Enter submits the trimmed prompt and clears, the primary
/// modifier + Enter steers it into the running turn instead, and image or
/// file pastes surface as attachments rather than text. Everything textual —
/// editing, IME, undo, selection — is the embedded field's; this component
/// owns only the prompt policy on top.
pub struct ComposerInput {
    input: Entity<TextInput>,
    /// Clone of the embedded field's handle, so `focus()` needs no `cx`.
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ComposerInput {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .multi_line()
                .submit_on_enter()
                .auto_height()
                .media_paste()
                .placeholder(tr!("input.do_anything"))
        });
        input.update(cx, |input, _| input.accepts_atoms = true);
        let focus_handle = input.read(cx).focus();
        let _subscriptions = vec![
            cx.subscribe(&input, |composer, _, event: &InputEvent, cx| match event {
                InputEvent::Submit(raw) => {
                    // The prompt is consumed by sending it, and whitespace
                    // alone is nothing to send.
                    let value = raw.trim().to_owned();
                    if !value.is_empty() {
                        let leading = raw.len() - raw.trim_start().len();
                        let tokens =
                            PromptToken::rebased(composer.atoms(cx), &value, -(leading as isize));
                        composer.input.update(cx, |input, cx| input.clear(cx));
                        cx.emit(ComposerEvent::Submit(value, tokens));
                    }
                }
                InputEvent::Focus => cx.emit(ComposerEvent::Focus),
                InputEvent::Edited => cx.emit(ComposerEvent::Edited),
                InputEvent::BackspaceOnEmpty => cx.emit(ComposerEvent::BackspaceOnEmpty),
            }),
            cx.subscribe(&input, |_, _, event: &MediaPaste, cx| {
                cx.emit(ComposerAttachmentPaste(event.0.clone()));
            }),
            cx.subscribe(&input, |_, _, event: &TextSnippetPaste, cx| {
                cx.emit(ComposerTextSnippetPaste(event.0.clone()));
            }),
            cx.subscribe(&input, |_, _, event: &SessionLinkPaste, cx| {
                cx.emit(ComposerSessionLinkPaste(event.0));
            }),
        ];
        Self {
            input,
            focus_handle,
            _subscriptions,
        }
    }

    /// Opt the embedded field into snippet paste: a long text paste surfaces
    /// as [`ComposerTextSnippetPaste`] for the owner to stage, instead of
    /// landing in the field. Only the main composer enables it, because it is
    /// the only owner with a snippet staging area; the transient field that
    /// edits a historical message keeps a plain text paste.
    pub fn text_snippet_paste(self, cx: &mut Context<Self>) -> Self {
        self.input
            .update(cx, |input, _| input.set_text_snippet_paste(true));
        self
    }

    /// Keep session links as attachments in the main composer. Historical
    /// message editors and other text fields retain ordinary paste behavior.
    pub fn session_link_paste(self, cx: &mut Context<Self>) -> Self {
        self.input
            .update(cx, |input, _| input.accepts_session_link_paste = true);
        self
    }

    /// Forwarded [`TextInput::set_padding_x`], for the embedded field the
    /// constructor already created.
    pub fn padding_x(self, padding: Pixels, cx: &mut Context<Self>) -> Self {
        self.input
            .update(cx, |input, _| input.set_padding_x(padding));
        self
    }

    /// Forwarded [`TextInput::set_auto_height_text_size`].
    pub fn set_text_size(&self, size: Pixels, cx: &mut App) {
        self.input
            .update(cx, |input, cx| input.set_auto_height_text_size(size, cx));
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn content<'a>(&self, cx: &'a App) -> &'a str {
        self.input.read(cx).content()
    }

    /// Caret byte offset, for the autocomplete's trigger detection.
    pub fn cursor(&self, cx: &App) -> usize {
        self.input.read(cx).cursor()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.clear(cx));
    }

    pub fn set_content(&mut self, content: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_content(content, cx));
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    /// Forwarded [`TextInput::set_prediction`].
    pub fn set_prediction(&mut self, prediction: Option<SharedString>, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_prediction(prediction, cx));
    }

    /// Whether an IME composition marked range is currently active.
    pub fn has_marked_text(&self, cx: &App) -> bool {
        self.input.read(cx).marked_range.is_some()
    }

    /// Forwarded [`TextInput::set_trailing_hint`].
    pub fn set_trailing_hint(
        &mut self,
        hint: Option<(SharedString, SharedString)>,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.set_trailing_hint(hint, cx));
    }

    /// Splice `text` over `range`, as the `@`/`/` autocomplete accepts a row.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.replace_range(range, text, cx));
    }

    /// Splice `text` over `range` with an atomic token at its start, as the
    /// autocomplete accepts a row. `token` is relative to `range.start`.
    pub fn insert_atom(
        &mut self,
        range: Range<usize>,
        text: &str,
        token: PromptToken,
        cx: &mut Context<Self>,
    ) {
        self.input
            .update(cx, |input, cx| input.insert_atom(range, text, token, cx));
    }

    pub fn atoms<'a>(&self, cx: &'a App) -> &'a [PromptToken] {
        self.input.read(cx).atoms()
    }

    pub fn set_content_with_atoms(
        &mut self,
        content: impl Into<SharedString>,
        atoms: Vec<PromptToken>,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.set_content_with_atoms(content, atoms, cx)
        });
    }

    pub fn preserve_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.input.update(cx, |input, cx| {
            input.preserve_visual_focus_for_context_menu(window, cx)
        })
    }

    pub fn release_visual_focus_for_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.release_visual_focus_for_context_menu(window, cx)
        });
    }

    /// Whether the embedded field's right-click menu is open.
    pub fn context_menu_open(&self, cx: &App) -> bool {
        self.input.read(cx).context_menu_open()
    }

    /// Insert a previously collapsed pasted text snippet into the composer.
    pub fn insert_pasted_text_snippet(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.input.update(cx, |input, cx| {
            input.insert_pasted_text_snippet(text, window, cx);
        });
    }

    /// Whether the embedded field currently has a non-empty selection.
    pub fn has_selection(&self, cx: &App) -> bool {
        !self.input.read(cx).selected_range().is_empty()
    }

    /// Resolve a macOS Look Up request under `position` (in window coordinates).
    pub fn look_up_request_at(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<(LookUpRequest, String)> {
        self.input.read(cx).look_up_request_at(position)
    }

    /// Resolve a macOS Look Up request for the active selection or word at caret.
    pub fn look_up_request_at_selection(&self, cx: &App) -> Option<(LookUpRequest, String)> {
        self.input.read(cx).look_up_request_at_selection()
    }
}

impl Render for ComposerInput {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w_full()
            .font_family(raku_ui::theme::Fonts::current(cx).transcript)
            // The embedded field propagates SubmitSteer; this ancestor
            // handler is where steering becomes a composer event.
            .on_action(cx.listener(|composer, _: &SubmitSteer, _, cx| {
                let value = composer.content(cx).trim().to_owned();
                if value.is_empty() {
                    cx.emit(ComposerEvent::SteerQueued);
                    return;
                }
                let leading = composer.content(cx).len() - composer.content(cx).trim_start().len();
                let tokens = PromptToken::rebased(composer.atoms(cx), &value, -(leading as isize));
                composer.input.update(cx, |input, cx| input.clear(cx));
                cx.emit(ComposerEvent::SubmitSteer(value, tokens));
            }))
            .child(self.input.clone())
    }
}

impl Focusable for ComposerInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ComposerEvent> for ComposerInput {}
impl EventEmitter<ComposerAttachmentPaste> for ComposerInput {}
impl EventEmitter<ComposerTextSnippetPaste> for ComposerInput {}
impl EventEmitter<ComposerSessionLinkPaste> for ComposerInput {}

/// Compute indentation unit and per-line indent guide levels for a code buffer.
/// Blank lines bridge the shallower of their surrounding non-blank lines.
fn compute_indent_guides(content: &str) -> (bool, u16, Vec<u16>) {
    let mut tab_lines = 0usize;
    let mut space_lines = 0usize;
    let mut step_2 = 0usize;
    let mut step_4 = 0usize;
    let mut sampled = 0usize;

    for line in content.split('\n') {
        if sampled >= 256 {
            break;
        }
        let bytes = line.as_bytes();
        let mut spaces = 0usize;
        let mut tabs = 0usize;
        for &b in bytes {
            match b {
                b' ' => spaces += 1,
                b'\t' => tabs += 1,
                _ => break,
            }
        }
        let idx = spaces + tabs;
        if idx == bytes.len() || idx == 0 {
            continue;
        }
        sampled += 1;
        if tabs > 0 && spaces == 0 {
            tab_lines += 1;
        } else if spaces > 0 && tabs == 0 {
            space_lines += 1;
            if spaces % 4 == 2 {
                step_2 += 1;
            } else if spaces % 4 == 0 {
                step_4 += 1;
            }
        }
    }

    let uses_tabs = tab_lines > space_lines;
    let indent_step: u16 = if !uses_tabs && step_2 > 0 && step_2 * 3 >= step_4 {
        2
    } else {
        4
    };

    let mut raw: Vec<Option<u16>> = Vec::new();
    for line in content.split('\n') {
        let bytes = line.as_bytes();
        let mut spaces = 0usize;
        let mut tabs = 0usize;
        for &b in bytes {
            match b {
                b' ' => spaces += 1,
                b'\t' => tabs += 1,
                _ => break,
            }
        }
        let idx = spaces + tabs;
        if idx == bytes.len() {
            raw.push(None);
        } else if uses_tabs {
            raw.push(Some(tabs.min(u16::MAX as usize) as u16));
        } else {
            raw.push(Some(
                (spaces / indent_step as usize).min(u16::MAX as usize) as u16
            ));
        }
    }

    let len = raw.len();
    let mut prev_level = vec![0u16; len];
    let mut last = 0u16;
    for (i, &level) in raw.iter().enumerate() {
        if let Some(level) = level {
            last = level;
        }
        prev_level[i] = last;
    }

    let mut guides = vec![0u16; len];
    let mut next = 0u16;
    for i in (0..len).rev() {
        match raw[i] {
            Some(level) => {
                next = level;
                guides[i] = level;
            }
            None => {
                guides[i] = prev_level[i].min(next);
            }
        }
    }

    (uses_tabs, indent_step, guides)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use gpui::{
        ClipboardEntry, ClipboardItem, Context, Entity, EntityInputHandler, ExternalPaths, Image,
        ImageFormat, Pixels, Render, TestAppContext, TextRun, Window, div, font, hsla, prelude::*,
        px,
    };

    use super::TokenClass;
    use super::{
        ComposerEvent, ComposerInput, ComposerSessionLinkPaste, ComposerTextSnippetPaste,
        DeleteToLineEnd, DeleteToLineStart, DeleteToParagraphEnd, EditHistory, FieldMode,
        SearchPaint, TextInput, UNDO_GROUP_INTERVAL, UNDO_HISTORY_CAP, caret_vertical_bounds,
        cursor_should_be_visible, input_text_runs, is_pasted_text_snippet, media_paste_entries,
        next_word_boundary, pasted_text_for_mode, pasted_text_title, previous_word_boundary,
        single_line_scroll, trimmed_splice, visual_row_count, word_range_at,
    };

    struct InputHarness {
        input: Entity<TextInput>,
        width: Pixels,
    }

    impl Render for InputHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(self.width).child(self.input.clone())
        }
    }

    struct ComposerHarness {
        composer: Entity<ComposerInput>,
    }

    impl Render for ComposerHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(300.)).child(self.composer.clone())
        }
    }

    fn setup_input<'a>(
        cx: &'a mut TestAppContext,
        content: &str,
        width: Pixels,
    ) -> (Entity<TextInput>, &'a mut gpui::VisualTestContext) {
        cx.update(super::init);
        let content = content.to_owned();
        let (harness, cx) = cx.add_window_view(move |window, cx| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new(window, cx).multi_line().auto_height();
                input.set_content(content, cx);
                input
            });
            InputHarness { input, width }
        });
        let input = cx.read_entity(&harness, |harness, _| harness.input.clone());
        cx.update(|window, cx| window.focus(&input.read(cx).focus(), cx));
        cx.run_until_parked();
        (input, cx)
    }

    fn setup_composer(
        cx: &mut TestAppContext,
    ) -> (Entity<ComposerInput>, &mut gpui::VisualTestContext) {
        cx.update(super::init);
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let composer = cx.new(|cx| ComposerInput::new(window, cx));
            ComposerHarness { composer }
        });
        let composer = cx.read_entity(&harness, |harness, _| harness.composer.clone());
        cx.update(|window, cx| window.focus(&composer.read(cx).focus(), cx));
        cx.run_until_parked();
        (composer, cx)
    }

    /// The main composer, the only owner that stages snippet pastes.
    fn setup_snippet_composer(
        cx: &mut TestAppContext,
    ) -> (Entity<ComposerInput>, &mut gpui::VisualTestContext) {
        cx.update(super::init);
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let composer = cx.new(|cx| {
                ComposerInput::new(window, cx)
                    .text_snippet_paste(cx)
                    .session_link_paste(cx)
            });
            ComposerHarness { composer }
        });
        let composer = cx.read_entity(&harness, |harness, _| harness.composer.clone());
        cx.update(|window, cx| window.focus(&composer.read(cx).focus(), cx));
        cx.run_until_parked();
        (composer, cx)
    }

    #[gpui::test]
    fn dismissing_the_context_menu_returns_focus_so_copy_still_works(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "copy me please", px(300.));
        cx.update(|_, cx| raku_ui::ui::menu::init(cx));
        input.update(cx, |input, cx| input.select_range(0..7, cx));
        let center = cx.read_entity(&input, |input, _| {
            input.last_layout.as_ref().unwrap().bounds().center()
        });
        cx.simulate_mouse_down(center, gpui::MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(
            cx.read_entity(&input, |input, _| input.context_menu_open()),
            "right-click opens the field's menu"
        );
        // The card claims focus a couple of frames after opening; take it
        // now, as a real window would have by the time a key arrives.
        cx.update(|window, cx| {
            let card = input.read(cx).context_menu.focus_handle().clone();
            window.focus(&card, cx);
        });

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(cx.read_entity(&input, |input, _| !input.context_menu_open()));
        assert!(
            cx.update(|window, cx| input.read(cx).focus().is_focused(window)),
            "closing the menu hands focus back to the field"
        );
        cx.simulate_keystrokes("secondary-c");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("copy me".to_owned())
        );
    }

    #[gpui::test]
    fn secondary_enter_steers_text_or_activates_the_queue(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let events: Rc<RefCell<Vec<ComposerEvent>>> = Rc::default();
        let sink = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event: &ComposerEvent, _| {
                sink.borrow_mut().push(event.clone());
            })
            .detach();
        });

        cx.simulate_keystrokes("secondary-enter");
        assert!(matches!(
            events.borrow().last(),
            Some(ComposerEvent::SteerQueued)
        ));

        composer.update(cx, |composer, cx| composer.set_content("hold on", cx));
        events.borrow_mut().clear();
        cx.simulate_keystrokes("secondary-enter");
        assert!(events.borrow().iter().any(
            |event| matches!(event, ComposerEvent::SubmitSteer(text, _) if text == "hold on")
        ));
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "")
        });
    }

    fn skill_atom(start: usize) -> super::PromptToken {
        super::PromptToken {
            start,
            end: start + "@deploy".len(),
            kind: raku_client::composer_complete::PromptTokenKind::Skill,
            name: "deploy".into(),
        }
    }

    #[gpui::test]
    fn atomic_tokens_move_select_delete_and_undo_as_one(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "看 @deploy now", px(300.));
        input.update(cx, |input, cx| {
            input.set_content_with_atoms("看 @deploy now", vec![skill_atom(4)], cx);
            input.select_range(11..11, cx);
        });
        cx.simulate_keystrokes("left");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 4));
        cx.simulate_keystrokes("right");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 11));
        input.update(cx, |input, cx| input.select_range(6..7, cx));
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range(), 4..11));
        cx.simulate_keystrokes("backspace");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "看  now");
            assert!(input.atoms().is_empty());
        });
        cx.simulate_keystrokes("secondary-z");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "看 @deploy now");
            assert_eq!(input.atoms(), [skill_atom(4)]);
        });
        input.update(cx, |input, cx| input.replace_range(0..0, "🙂 ", cx));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.atoms(), [skill_atom(9)])
        });
    }

    #[gpui::test]
    fn vertical_navigation_paints_at_the_snapped_token_edge(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "MMMM\n@deploy rest", px(300.));
        input.update(cx, |input, cx| {
            input.set_content_with_atoms("MMMM\n@deploy rest", vec![skill_atom(5)], cx);
            input.select_range(3..3, cx);
        });
        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.cursor(), 12);
            let layout = input.last_layout.as_ref().unwrap();
            let navigation = input.vertical_navigation.unwrap();
            let expected =
                layout.position_for_index(input.cursor()).unwrap().x - layout.bounds().left();
            assert!((navigation.cursor_x - expected).abs() < px(0.1));
        });
    }

    #[gpui::test]
    fn copying_pasting_cutting_and_redo_keep_token_identity(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        composer.update(cx, |composer, cx| {
            composer.set_content_with_atoms("@deploy", vec![skill_atom(0)], cx)
        });
        cx.simulate_keystrokes("secondary-a secondary-c");
        composer.update(cx, |composer, cx| composer.set_content("go ", cx));
        cx.simulate_keystrokes("secondary-v");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "go @deploy");
            assert_eq!(composer.atoms(cx), [skill_atom(3)]);
        });
        cx.simulate_keystrokes("secondary-z");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "go ");
            assert!(composer.atoms(cx).is_empty());
        });
        cx.simulate_keystrokes("secondary-shift-z secondary-a secondary-x");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "")
        });
        cx.simulate_keystrokes("secondary-z");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.atoms(cx), [skill_atom(3)])
        });
    }

    #[gpui::test]
    fn replacing_identical_text_can_change_only_its_token_identity(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        composer.update(cx, |composer, cx| {
            composer.set_content_with_atoms("@deploy", vec![skill_atom(0)], cx)
        });
        cx.simulate_keystrokes("secondary-a secondary-c");
        let mut file = skill_atom(0);
        file.kind = raku_client::composer_complete::PromptTokenKind::File;
        composer.update(cx, |composer, cx| {
            composer.set_content_with_atoms("@deploy", vec![file.clone()], cx)
        });
        cx.simulate_keystrokes("secondary-a secondary-v");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.atoms(cx), [skill_atom(0)])
        });
        cx.simulate_keystrokes("secondary-z");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.atoms(cx), [file.clone()])
        });
        cx.simulate_keystrokes("secondary-shift-z");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.atoms(cx), [skill_atom(0)])
        });
    }

    #[gpui::test]
    fn accepting_an_exact_completion_is_still_an_undoable_token_edit(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "@deploy", px(300.));
        input.update(cx, |input, cx| {
            input.insert_atom(0..7, "@deploy", skill_atom(0), cx)
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.atoms(), [skill_atom(0)])
        });
        cx.simulate_keystrokes("secondary-z");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "@deploy");
            assert!(input.atoms().is_empty());
        });
        cx.simulate_keystrokes("secondary-shift-z");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.atoms(), [skill_atom(0)])
        });
    }

    #[gpui::test]
    fn composer_send_captures_rebased_tokens_before_clearing(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let events: Rc<RefCell<Vec<ComposerEvent>>> = Rc::default();
        let sink = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event: &ComposerEvent, _| {
                sink.borrow_mut().push(event.clone())
            })
            .detach();
            composer.update(cx, |composer, cx| {
                composer.set_content_with_atoms(" \n@deploy  ", vec![skill_atom(2)], cx)
            });
        });
        cx.simulate_keystrokes("enter");
        assert!(events.borrow().iter().any(|event| matches!(event, ComposerEvent::Submit(text, tokens) if text == "@deploy" && *tokens == [skill_atom(0)])));
        cx.read_entity(&composer, |composer, cx| {
            assert!(composer.content(cx).is_empty());
            assert!(composer.atoms(cx).is_empty());
        });
    }

    #[gpui::test]
    fn ime_replacement_never_leaves_half_a_token(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "@deploy tail", px(300.));
        input.update(cx, |input, cx| {
            input.set_content_with_atoms("@deploy tail", vec![skill_atom(0)], cx)
        });
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(Some(2..3), "漢", Some(1..1), window, cx);
                input.replace_text_in_range(None, "漢字", window, cx);
            })
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "漢字 tail");
            assert!(input.atoms().is_empty());
        });
        cx.simulate_keystrokes("secondary-z");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "@deploy tail");
            assert_eq!(input.atoms(), [skill_atom(0)]);
        });
    }

    #[gpui::test]
    fn shift_enter_inserts_a_newline_at_the_caret(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hello world", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));

        cx.simulate_keystrokes("shift-enter");

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "hello\n world");
            assert_eq!(input.cursor(), 6);
        });
    }

    #[gpui::test]
    fn vertical_arrows_keep_the_original_column_across_short_lines(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));

        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 8));

        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 14));

        cx.simulate_keystrokes("up");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 8));
    }

    #[gpui::test]
    fn vertical_arrows_advance_across_soft_wrap_boundaries(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let (input, cx) = setup_input(cx, text, px(90.));
        cx.read_entity(&input, |input, _| {
            assert!(
                visual_row_count(input.last_layout.as_ref().unwrap()) >= 3,
                "fixture must wrap across at least three visual rows"
            );
        });
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(0..0, cx)));

        cx.simulate_keystrokes("down");
        let first_boundary = cx.read_entity(&input, |input, _| input.cursor());
        assert!(first_boundary > 0);

        cx.simulate_keystrokes("down");
        cx.read_entity(&input, |input, _| {
            assert!(
                input.cursor() > first_boundary,
                "the wrap-boundary affinity must not leave the caret stuck"
            );
        });
    }

    #[gpui::test]
    fn shift_arrows_extend_by_one_rendered_row(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));

        // The short middle row clamps the column, and the goal survives it.
        cx.simulate_keystrokes("shift-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 5..8));

        cx.simulate_keystrokes("shift-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 5..14));
    }

    #[gpui::test]
    fn shift_arrows_past_the_end_row_take_the_rest_of_the_field(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(5..5, cx)));
        cx.simulate_keystrokes("shift-up");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 0..5));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(14..14, cx)));
        cx.simulate_keystrokes("shift-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.selected_range, 14..15));
    }

    #[gpui::test]
    fn the_line_ends_are_the_row_ends_not_the_field_ends(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abcdef\nx\nabcdef", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(12..12, cx)));

        cx.update(|_, cx| input.update(cx, |input, cx| input.move_to_row_edge(false, false, cx)));
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 9));

        cx.update(|_, cx| input.update(cx, |input, cx| input.move_to_row_edge(true, false, cx)));
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 15));
    }

    #[gpui::test]
    fn a_soft_wrapped_row_has_its_own_ends(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten eleven twelve";
        let (input, cx) = setup_input(cx, text, px(90.));
        cx.read_entity(&input, |input, _| {
            assert!(
                visual_row_count(input.last_layout.as_ref().unwrap()) >= 3,
                "fixture must wrap across at least three visual rows"
            );
        });
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(0..0, cx)));

        cx.update(|_, cx| input.update(cx, |input, cx| input.move_to_row_edge(true, false, cx)));
        cx.read_entity(&input, |input, _| {
            let cursor = input.cursor();
            assert!(
                cursor > 0 && cursor < text.len(),
                "the end of a wrapped row is not the end of the field, got {cursor}"
            );
        });
    }

    #[gpui::test]
    fn paragraph_motion_steps_between_the_line_breaks(cx: &mut TestAppContext) {
        // "first" 0..5, break at 5, "second" 6..12, break at 12, "third" 13..18.
        let (input, cx) = setup_input(cx, "first\nsecond\nthird", px(300.));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(9..9, cx)));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.paragraph_start_offset(), 6);
            assert_eq!(input.paragraph_end_offset(), 12);
        });

        // Already parked on an end, the chord has to keep going.
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(6..6, cx)));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.paragraph_start_offset(), 0)
        });

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(12..12, cx)));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.paragraph_end_offset(), 18)
        });
    }

    #[gpui::test]
    fn killing_to_the_line_end_stops_there_and_then_takes_the_break(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "first\nsecond", px(300.));

        // Both the row kill (cmd-delete) and the paragraph kill (ctrl-k)
        // behave the same on an unwrapped line.
        for paragraph_kill in [false, true] {
            let kill = |input: &mut TextInput, window: &mut Window, cx: &mut Context<TextInput>| {
                if paragraph_kill {
                    input.delete_to_paragraph_end(&DeleteToParagraphEnd, window, cx);
                } else {
                    input.delete_to_line_end(&DeleteToLineEnd, window, cx);
                }
            };
            cx.update(|_, cx| input.update(cx, |input, cx| input.set_content("first\nsecond", cx)));
            cx.run_until_parked();
            cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(2..2, cx)));
            cx.update(|window, cx| input.update(cx, |input, cx| kill(input, window, cx)));
            cx.read_entity(&input, |input, _| assert_eq!(input.content(), "fi\nsecond"));

            // Standing on the break itself, the kill joins the next line up.
            cx.update(|window, cx| input.update(cx, |input, cx| kill(input, window, cx)));
            cx.read_entity(&input, |input, _| assert_eq!(input.content(), "fisecond"));
        }
    }

    #[gpui::test]
    fn the_paragraph_kill_ignores_a_soft_wrap(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten\nlast";
        let (input, cx) = setup_input(cx, text, px(90.));
        cx.read_entity(&input, |input, _| {
            assert!(
                visual_row_count(input.last_layout.as_ref().unwrap()) >= 4,
                "fixture must soft-wrap the first paragraph"
            );
        });
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));

        // cmd-delete is row-scoped and stops at the wrap.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.delete_to_line_end(&DeleteToLineEnd, window, cx);
            })
        });
        cx.read_entity(&input, |input, _| {
            assert!(input.content().starts_with("one "));
            assert!(
                input.content().len() > "one \nlast".len(),
                "the row kill must leave the rest of the paragraph: {:?}",
                input.content()
            );
        });

        // ctrl-k is paragraph-scoped and runs to the hard break.
        cx.update(|_, cx| input.update(cx, |input, cx| input.set_content(text, cx)));
        cx.run_until_parked();
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.delete_to_paragraph_end(&DeleteToParagraphEnd, window, cx);
            })
        });
        cx.read_entity(&input, |input, _| assert_eq!(input.content(), "one \nlast"));
    }

    #[gpui::test]
    fn a_row_kill_without_a_current_layout_stops_at_the_hard_break(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "first\nsecond", px(300.));

        // Replace the content and kill before the next paint: the stale layout
        // must not send the kill to the start of the field.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.set_content("first\nsecond\nthird", cx);
                input.select_range(9..9, cx);
                assert_ne!(
                    input.last_layout.as_ref().unwrap().len(),
                    input.content.len()
                );
                input.delete_to_line_start(&DeleteToLineStart, window, cx);
            })
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "first\nond\nthird")
        });
    }

    #[gpui::test]
    fn ctrl_a_stops_at_the_paragraph_start_while_alt_up_keeps_stepping(cx: &mut TestAppContext) {
        // "first" 0..5, break at 5, "second" 6..12.
        let (input, cx) = setup_input(cx, "first\nsecond\nthird", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(9..9, cx)));

        cx.simulate_keystrokes("ctrl-a");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 6));
        cx.simulate_keystrokes("ctrl-a");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 6));

        cx.simulate_keystrokes("alt-up");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 0));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(9..9, cx)));
        cx.simulate_keystrokes("ctrl-e");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 12));
        cx.simulate_keystrokes("ctrl-e");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 12));
        cx.simulate_keystrokes("alt-down");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 18));
    }

    #[gpui::test]
    fn the_emacs_line_chords_reach_the_paragraph_ends_across_a_soft_wrap(cx: &mut TestAppContext) {
        let text = "one two three four five six seven eight nine ten\nlast";
        let (input, cx) = setup_input(cx, text, px(90.));
        let break_at = text.find('\n').unwrap();
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));

        cx.simulate_keystrokes("ctrl-e");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), break_at));

        cx.simulate_keystrokes("ctrl-a");
        cx.read_entity(&input, |input, _| assert_eq!(input.cursor(), 0));

        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(4..4, cx)));
        cx.simulate_keystrokes("ctrl-shift-e");
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.selected_range, 4..break_at)
        });

        // cmd-right stays on the rendered row.
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(0..0, cx)));
        cx.simulate_keystrokes("cmd-right");
        cx.read_entity(&input, |input, _| {
            assert!(input.cursor() > 0 && input.cursor() < break_at);
        });
    }

    #[test]
    fn image_and_file_first_clipboards_become_attachments() {
        let image = Image {
            format: ImageFormat::Png,
            bytes: vec![1, 2, 3],
            id: 7,
        };
        let image_clipboard = ClipboardItem::new_image(&image);
        assert!(matches!(
            media_paste_entries(&image_clipboard).as_deref(),
            Some([ClipboardEntry::Image(found)]) if found == &image
        ));

        let paths = ExternalPaths(vec![PathBuf::from("/tmp/reference.png")].into());
        let file_clipboard = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(paths.clone()),
                ClipboardEntry::from("/tmp/reference.png".to_owned()),
            ],
        };
        assert!(matches!(
            media_paste_entries(&file_clipboard).as_deref(),
            Some([ClipboardEntry::ExternalPaths(found)]) if found == &paths
        ));
    }

    #[test]
    fn text_first_clipboard_keeps_text_paste_priority() {
        let clipboard = ClipboardItem {
            entries: vec![
                ClipboardEntry::from("keep this text".to_owned()),
                ClipboardEntry::Image(Image {
                    format: ImageFormat::Png,
                    bytes: vec![1, 2, 3],
                    id: 8,
                }),
            ],
        };
        assert!(media_paste_entries(&clipboard).is_none());
    }

    #[test]
    fn multi_line_paste_keeps_line_breaks() {
        assert_eq!(
            pasted_text_for_mode(FieldMode::MultiLine, "first\r\nsecond\rthird\nfourth"),
            "first\nsecond\nthird\nfourth"
        );
        // A one-line field is still one line.
        assert_eq!(
            pasted_text_for_mode(FieldMode::SingleLine, "first\r\nsecond"),
            "first  second"
        );
    }

    #[gpui::test]
    fn persistent_field_follows_its_reopened_window(cx: &mut TestAppContext) {
        cx.update(super::init);
        let input = cx.new(TextInput::new_detached);
        for expected in ["a", "aa"] {
            let (_, host) = cx.add_window_view(|window, cx| {
                input.update(cx, |input, cx| input.attach_to_window(window, cx));
                InputHarness {
                    input: input.clone(),
                    width: px(300.),
                }
            });
            host.update(|window, _| window.activate_window());
            host.run_until_parked();
            host.update(|window, cx| window.focus(&input.read(cx).focus(), cx));
            host.run_until_parked();
            host.read_entity(&input, |input, cx| {
                assert!(input.blink_cursor.read(cx).epoch > 0);
            });
            host.simulate_input("a");
            host.update(|window, cx| {
                assert_eq!(input.read(cx).content(), expected);
                input.update(cx, TextInput::detach_from_window);
                assert_eq!(input.read(cx).blink_cursor.read(cx).epoch, 0);
                window.remove_window();
            });
        }
    }

    #[gpui::test]
    fn escape_clears_an_opted_in_field_first(cx: &mut TestAppContext) {
        cx.update(super::init);
        let (harness, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(|cx| {
                let mut input = TextInput::new(window, cx).clear_on_escape();
                input.set_content("abc", cx);
                input
            });
            InputHarness {
                input,
                width: px(300.),
            }
        });
        let input = cx.read_entity(&harness, |harness, _| harness.input.clone());
        cx.update(|window, cx| window.focus(&input.read(cx).focus(), cx));
        cx.run_until_parked();

        cx.simulate_keystrokes("escape");

        cx.read_entity(&input, |input, _| assert_eq!(input.content(), ""));
    }

    #[gpui::test]
    fn escape_leaves_a_field_that_did_not_opt_in(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abc", px(300.));

        cx.simulate_keystrokes("escape");

        cx.read_entity(&input, |input, _| assert_eq!(input.content(), "abc"));
    }

    /// Type each string in sequence at `at`, advancing the caret, the way
    /// keystrokes arrive: record first, then apply the splice.
    fn type_at(
        history: &mut EditHistory,
        content: &mut String,
        mut at: usize,
        keys: &[&str],
        start: Instant,
        gap: Duration,
    ) -> usize {
        for (index, key) in keys.iter().enumerate() {
            history.record(
                content,
                &(at..at),
                key,
                at..at,
                false,
                &[],
                start + gap * index as u32,
            );
            content.insert_str(at, key);
            at += key.len();
        }
        at
    }

    #[test]
    fn a_typing_run_coalesces_into_one_undo_step() {
        let mut history = EditHistory::default();
        let mut content = String::from("fn main() {}");
        let start = Instant::now();
        type_at(
            &mut history,
            &mut content,
            3,
            &["a", "b", "c"],
            start,
            Duration::from_millis(50),
        );
        assert_eq!(content, "fn abcmain() {}");

        let (restored, selection, _, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "fn main() {}");
        assert_eq!(selection, 3..3, "caret returns to where typing began");
        assert!(
            history.undo(&restored).is_none(),
            "the whole run is one step"
        );

        let (redone, selection, _, _) = history.redo(&restored).unwrap();
        assert_eq!(redone, "fn abcmain() {}");
        assert_eq!(selection, 6..6, "caret lands after the reapplied text");
    }

    #[test]
    fn a_pause_starts_a_new_undo_step() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        type_at(&mut history, &mut content, 0, &["a"], start, Duration::ZERO);
        type_at(
            &mut history,
            &mut content,
            1,
            &["b"],
            start + UNDO_GROUP_INTERVAL,
            Duration::ZERO,
        );
        assert_eq!(history.undo.len(), 2, "the group interval is exclusive");
    }

    #[test]
    fn a_backspace_run_undoes_as_one_step() {
        let mut history = EditHistory::default();
        let mut content = String::from("hello");
        let start = Instant::now();
        // Backspace twice: each records the extended selection it deletes.
        history.record(&content, &(4..5), "", 4..5, false, &[], start);
        content.replace_range(4..5, "");
        history.record(
            &content,
            &(3..4),
            "",
            3..4,
            false,
            &[],
            start + Duration::from_millis(50),
        );
        content.replace_range(3..4, "");
        assert_eq!(content, "hel");

        let (restored, selection, _, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "hello");
        assert_eq!(selection, 4..5, "the first deletion's selection returns");
        assert!(history.undo(&restored).is_none());
    }

    #[test]
    fn typing_extends_a_replaced_selection_into_one_step() {
        let mut history = EditHistory::default();
        let mut content = String::from("abcdef");
        let start = Instant::now();
        // Type "x" over the selected "cde", then keep typing.
        history.record(&content, &(2..5), "x", 2..5, false, &[], start);
        content.replace_range(2..5, "x");
        type_at(
            &mut history,
            &mut content,
            3,
            &["y"],
            start + Duration::from_millis(50),
            Duration::ZERO,
        );
        assert_eq!(content, "abxyf");

        let (restored, selection, _, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "abcdef");
        assert_eq!(selection, 2..5, "the replaced selection comes back");
        assert!(history.undo(&restored).is_none());
    }

    #[test]
    fn sealed_steps_do_not_coalesce() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        type_at(&mut history, &mut content, 0, &["a"], start, Duration::ZERO);
        history.seal();
        type_at(
            &mut history,
            &mut content,
            1,
            &["b"],
            start + Duration::from_millis(10),
            Duration::ZERO,
        );
        assert_eq!(history.undo.len(), 2);
    }

    #[test]
    fn an_edit_after_undo_drops_the_redo_branch() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        type_at(&mut history, &mut content, 0, &["a"], start, Duration::ZERO);
        let (restored, ..) = history.undo(&content).unwrap();
        let mut content = restored;
        assert_eq!(history.redo.len(), 1);
        type_at(
            &mut history,
            &mut content,
            0,
            &["b"],
            start + UNDO_GROUP_INTERVAL * 2,
            Duration::ZERO,
        );
        assert!(history.redo.is_empty());
        assert!(history.redo(&content).is_none());
    }

    /// Replace All arrives as one whole-content splice; the record must keep
    /// only the span that changed, not two copies of the file.
    #[test]
    fn a_whole_content_replace_records_only_the_changed_span() {
        let mut history = EditHistory::default();
        let content = "xx aaa yy";
        let replaced = "xx bbb yy";
        history.record(
            content,
            &(0..content.len()),
            replaced,
            0..content.len(),
            false,
            &[],
            Instant::now(),
        );
        let record = history.undo.last().unwrap();
        assert_eq!((record.start, record.old.as_str()), (3, "aaa"));
        assert_eq!(record.new, "bbb");

        let (restored, ..) = history.undo(replaced).unwrap();
        assert_eq!(restored, content);
    }

    #[test]
    fn trimmed_splices_respect_character_boundaries() {
        // "é" and "è" share their first UTF-8 byte; the shared byte must not
        // be trimmed off mid-character.
        assert_eq!(
            trimmed_splice("é", &(0..2), "è"),
            (0, "é".to_owned(), "è".to_owned())
        );
        assert_eq!(
            trimmed_splice("aé", &(0..3), "bé"),
            (0, "a".to_owned(), "b".to_owned())
        );
        assert_eq!(
            trimmed_splice("abc", &(0..3), "abcd"),
            (3, String::new(), "d".to_owned())
        );
    }

    /// Every marked-text revision and the final commit collapse into a
    /// single undo step, the way Zed groups everything since the first IME
    /// edit into one transaction.
    #[test]
    fn a_composition_undoes_as_one_step() {
        let mut history = EditHistory::default();
        let start = Instant::now();
        let mut content = String::from("ab");
        history.record_composition(&content, &(1..1), "k", 1..1, false, &[], start);
        content.replace_range(1..1, "k");
        history.record_composition(&content, &(1..2), "か", 1..2, false, &[], start);
        content.replace_range(1..2, "か");
        history.record_composition(&content, &(1..4), "漢字", 1..4, false, &[], start);
        content.replace_range(1..4, "漢字");
        history.finalize_composition();
        assert_eq!(content, "a漢字b");
        assert_eq!(history.undo.len(), 1);

        let (restored, selection, _, _) = history.undo(&content).unwrap();
        assert_eq!(restored, "ab");
        assert_eq!(selection, 1..1);

        let (redone, ..) = history.redo(&restored).unwrap();
        assert_eq!(redone, "a漢字b");
    }

    #[test]
    fn a_canceled_composition_records_nothing() {
        let mut history = EditHistory::default();
        let start = Instant::now();
        let mut content = String::from("ab");
        history.record_composition(&content, &(1..1), "k", 1..1, false, &[], start);
        content.replace_range(1..1, "k");
        history.record_composition(&content, &(1..2), "", 1..2, false, &[], start);
        content.replace_range(1..2, "");
        history.finalize_composition();
        assert_eq!(content, "ab");
        assert!(history.undo.is_empty());
    }

    /// A step that no longer describes the content — the invariant only a
    /// bug could break — must drop the history rather than corrupt the text.
    #[test]
    fn a_stale_step_is_dropped_rather_than_applied() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        type_at(
            &mut history,
            &mut content,
            0,
            &["abc"],
            Instant::now(),
            Duration::ZERO,
        );
        assert!(history.undo("unrelated content").is_none());
        assert!(history.undo.is_empty() && history.redo.is_empty());
    }

    #[test]
    fn history_is_capped() {
        let mut history = EditHistory::default();
        let mut content = String::new();
        let start = Instant::now();
        for step in 0..UNDO_HISTORY_CAP + 5 {
            let end = content.len();
            let at = type_at(
                &mut history,
                &mut content,
                end,
                &["x"],
                start + UNDO_GROUP_INTERVAL * step as u32,
                Duration::ZERO,
            );
            assert_eq!(at, content.len());
        }
        assert_eq!(history.undo.len(), UNDO_HISTORY_CAP);
    }

    #[test]
    fn word_navigation_matches_native_text_inputs() {
        let text = "hello, world  👋";

        assert_eq!(next_word_boundary(text, 0), 5);
        assert_eq!(next_word_boundary(text, 5), 6);
        assert_eq!(next_word_boundary(text, 6), 12);
        assert_eq!(next_word_boundary(text, 12), text.len());

        assert_eq!(previous_word_boundary(text, text.len()), 14);
        assert_eq!(previous_word_boundary(text, 14), 7);
        assert_eq!(previous_word_boundary(text, 7), 5);
        assert_eq!(previous_word_boundary(text, 5), 0);
    }

    #[test]
    fn double_click_ranges_follow_unicode_word_boundaries() {
        let text = "hello,  world 👋";

        assert_eq!(word_range_at(text, 1), 0..5);
        assert_eq!(word_range_at(text, 5), 5..6);
        assert_eq!(word_range_at(text, 6), 6..8);
        assert_eq!(word_range_at(text, 9), 8..13);
        assert_eq!(word_range_at(text, 14), 14..text.len());
        assert_eq!(word_range_at(text, text.len()), text.len()..text.len());
    }

    /// ASCII keeps UTF-16 and UTF-8 offsets in step, so composing after it has
    /// to land exactly where it always did.
    #[gpui::test]
    fn ime_composition_after_ascii_keeps_its_caret(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hi", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(2..2, cx)));

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "k", Some(1..1), window, cx);
            })
        });

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "hik");
            assert_eq!(input.marked_range, Some(2..3));
            assert_eq!(input.selected_range, 3..3);
        });
    }

    /// Multi-byte content ahead of the composition makes UTF-16 and UTF-8
    /// offsets diverge, which used to place the caret past the end of the
    /// content and abort the next slice.
    #[gpui::test]
    fn ime_selection_stays_inside_content_after_multibyte_text(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "あ", px(300.));
        cx.update(|_, cx| input.update(cx, |input, cx| input.select_range(3..3, cx)));

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.replace_and_mark_text_in_range(None, "k", Some(1..1), window, cx);
            })
        });

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "あk");
            assert_eq!(input.marked_range, Some(3..4));
            assert_eq!(input.selected_range, 4..4);
        });
    }

    #[test]
    fn context_menu_keeps_cursor_visible_while_it_owns_focus() {
        assert!(cursor_should_be_visible(true, false, true, false));
        assert!(!cursor_should_be_visible(true, false, false, true));
        assert!(!cursor_should_be_visible(false, false, true, true));
    }

    /// Syntax colours and the selection wash are independent layers over the
    /// same text, so their boundaries have to interleave without either losing
    /// coverage — the runs must still tile the content exactly.
    #[test]
    fn syntax_colours_and_selection_split_into_tiling_runs() {
        let selection = 4..12;
        let keyword = hsla(0.8, 0.5, 0.6, 1.0);
        let plain = hsla(0.0, 0.0, 1.0, 1.0);
        // "let" at 0..3 and "true" at 8..12, with a selection cutting across.
        let highlight = vec![(0..3, TokenClass::Keyword), (8..12, TokenClass::Literal)];
        let runs = input_text_runs(
            12,
            TextRun {
                len: 12,
                font: font(".SystemUIFont"),
                color: plain,
                background_color: None,
                underline: None,
                strikethrough: None,
            },
            Some(&selection),
            None,
            hsla(0.0, 0.0, 1.0, 0.18),
            &highlight,
            |class| match class {
                TokenClass::Keyword => keyword,
                _ => plain,
            },
            SearchPaint::none(),
        );

        assert_eq!(
            runs.iter().map(|run| run.len).sum::<usize>(),
            12,
            "runs must tile the content: {runs:?}"
        );
        // The keyword keeps its colour and stays outside the selection.
        assert_eq!(runs[0].len, 3);
        assert_eq!(runs[0].color, keyword);
        assert!(runs[0].background_color.is_none());
        // Everything inside the selection carries the wash.
        let selected_len: usize = runs
            .iter()
            .filter(|run| run.background_color.is_some())
            .map(|run| run.len)
            .sum();
        assert_eq!(selected_len, selection.len());
    }

    #[test]
    fn selection_and_ime_styles_survive_wrapped_text_run_splitting() {
        let selection = 2..8;
        let marked = 4..6;
        let runs = input_text_runs(
            10,
            TextRun {
                len: 10,
                font: font(".SystemUIFont"),
                color: hsla(0.0, 0.0, 1.0, 1.0),
                background_color: None,
                underline: None,
                strikethrough: None,
            },
            Some(&selection),
            Some(&marked),
            hsla(0.0, 0.0, 1.0, 0.18),
            &[],
            |_| hsla(0.0, 0.0, 1.0, 1.0),
            SearchPaint::none(),
        );

        assert_eq!(
            runs.iter().map(|run| run.len).collect::<Vec<_>>(),
            [2, 2, 2, 2, 2]
        );
        assert_eq!(
            runs.iter()
                .map(|run| run.background_color.is_some())
                .collect::<Vec<_>>(),
            [false, true, true, true, false]
        );
        assert_eq!(
            runs.iter()
                .map(|run| run.underline.is_some())
                .collect::<Vec<_>>(),
            [false, false, true, false, false]
        );
    }

    /// Find washes tile with everything else, and the active match keeps its
    /// own colour even while it is also the selection — otherwise navigating
    /// (which selects the match) would make the current match look like any
    /// drag-selection.
    #[test]
    fn search_match_washes_layer_under_selection_except_the_active_one() {
        let plain = hsla(0.0, 0.0, 1.0, 1.0);
        let selection_color = hsla(0.6, 1.0, 0.5, 0.4);
        let match_color = hsla(0.1, 1.0, 0.5, 0.2);
        let active_color = hsla(0.1, 1.0, 0.5, 0.5);
        let matches = vec![2..4, 8..10, 14..16];
        let active = 8..10;
        // Selection covers the active match exactly, as after find-next.
        let selection = 8..10;
        let runs = input_text_runs(
            20,
            TextRun {
                len: 20,
                font: font(".SystemUIFont"),
                color: plain,
                background_color: None,
                underline: None,
                strikethrough: None,
            },
            Some(&selection),
            None,
            selection_color,
            &[],
            |_| plain,
            SearchPaint {
                atoms: &[],
                atom_color: plain,
                matches: &matches,
                active: Some(&active),
                match_color,
                active_color,
            },
        );

        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), 20);
        let background_at = |offset: usize| {
            let mut cursor = 0;
            runs.iter()
                .find_map(|run| {
                    let range = cursor..cursor + run.len;
                    cursor += run.len;
                    range.contains(&offset).then_some(run.background_color)
                })
                .unwrap()
        };
        assert_eq!(background_at(2), Some(match_color));
        assert_eq!(background_at(8), Some(active_color));
        assert_eq!(background_at(14), Some(match_color));
        assert_eq!(background_at(6), None);
    }

    /// The single-line scroll follows the caret with an em of lookahead and
    /// otherwise moves as little as possible.
    #[test]
    fn single_line_scroll_follows_the_caret() {
        use gpui::px;
        let caret = |x: f32| (px(x), px(x), px(x));

        // Text narrower than the viewport never scrolls, whatever is stale.
        assert_eq!(
            single_line_scroll(px(40.), px(200.), px(8.), px(100.), caret(100.), false),
            px(0.)
        );
        // Caret at the end of long text: the end comes into view with the
        // lookahead, which is exactly the maximum scroll.
        assert_eq!(
            single_line_scroll(px(0.), px(200.), px(8.), px(1000.), caret(1000.), false),
            px(808.)
        );
        // Caret already visible: the view holds still.
        assert_eq!(
            single_line_scroll(px(300.), px(200.), px(8.), px(1000.), caret(400.), false),
            px(300.)
        );
        // Caret left of the view: align it at the left edge.
        assert_eq!(
            single_line_scroll(px(300.), px(200.), px(8.), px(1000.), caret(250.), false),
            px(250.)
        );
        // Stale scroll past the end of shrunk text clamps back into range.
        assert_eq!(
            single_line_scroll(px(900.), px(200.), px(8.), px(400.), caret(0.), false),
            px(0.)
        );
    }

    #[test]
    fn caret_vertical_bounds_matches_line_metrics() {
        use gpui::{point, px};
        let row_origin = point(px(12.0), px(20.0));

        // Generous line leading: center the caret on ascent + descent.
        assert_eq!(
            caret_vertical_bounds(row_origin, px(24.0), Some(px(18.0))),
            (point(px(12.0), px(23.0)), px(18.0))
        );
        // Taller fallback metrics clamp to the row height.
        assert_eq!(
            caret_vertical_bounds(row_origin, px(20.0), Some(px(22.4))),
            (row_origin, px(20.0))
        );
        // Missing or zero metrics fall back to the row height.
        assert_eq!(
            caret_vertical_bounds(row_origin, px(24.0), None),
            (row_origin, px(24.0))
        );
        assert_eq!(
            caret_vertical_bounds(row_origin, px(24.0), Some(px(0.0))),
            (row_origin, px(24.0))
        );
    }

    /// Selections reveal their whole span when it fits; a wider partial
    /// selection follows its head, and select-all holds the view still.
    #[test]
    fn single_line_scroll_reveals_selections_by_zed_rules() {
        use gpui::px;

        // A selection that fits scrolls just enough to show all of it.
        assert_eq!(
            single_line_scroll(
                px(0.),
                px(200.),
                px(8.),
                px(1000.),
                (px(300.), px(400.), px(400.)),
                false
            ),
            px(208.)
        );
        // A partial selection wider than the viewport tracks its head.
        assert_eq!(
            single_line_scroll(
                px(0.),
                px(200.),
                px(8.),
                px(1000.),
                (px(100.), px(600.), px(600.)),
                false
            ),
            px(408.)
        );
        // …including a reversed head extending left.
        assert_eq!(
            single_line_scroll(
                px(400.),
                px(200.),
                px(8.),
                px(1000.),
                (px(100.), px(100.), px(600.)),
                false
            ),
            px(100.)
        );
        // Select-all keeps whatever was shown, only clamped into range.
        assert_eq!(
            single_line_scroll(
                px(300.),
                px(200.),
                px(8.),
                px(1000.),
                (px(0.), px(1000.), px(1000.)),
                true
            ),
            px(300.)
        );
    }

    #[test]
    fn pasted_text_snippet_detection() {
        assert!(!is_pasted_text_snippet("hello world"));
        assert!(!is_pasted_text_snippet(
            "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9"
        ));
        assert!(is_pasted_text_snippet(
            "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10"
        ));
        let long_line = "a".repeat(1000);
        assert!(is_pasted_text_snippet(&long_line));
        let short_line = "a".repeat(999);
        assert!(!is_pasted_text_snippet(&short_line));
    }

    #[test]
    fn pasted_text_snippet_title_formatting() {
        assert_eq!(
            pasted_text_title("Ran search for components across the codebase"),
            "Ran search for components ac..."
        );
        assert_eq!(pasted_text_title("Short line"), "Short line");
        assert_eq!(
            pasted_text_title("\n\n  Indented first line  \nsecond line"),
            "Indented first line"
        );
        assert_eq!(pasted_text_title("   \n\t\n  "), "Pasted text");
    }

    fn long_paste() -> String {
        (1..=12)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The field that edits a historical message builds a plain composer and
    /// has nowhere to stage a snippet, so its long paste must stay text.
    #[gpui::test]
    fn a_composer_without_snippet_staging_pastes_long_text(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let text = long_paste();
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(text.clone())));
        cx.simulate_keystrokes("secondary-v");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), text)
        });
    }

    #[gpui::test]
    fn session_links_are_attachments_only_in_the_main_composer(cx: &mut TestAppContext) {
        let id = uuid::Uuid::new_v4();
        let link = raku_client::session_link::url(id);
        let (composer, cx) = setup_snippet_composer(cx);
        let links: Rc<RefCell<Vec<uuid::Uuid>>> = Rc::default();
        let sink = links.clone();
        cx.update(|_, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_content("keep this draft", cx)
            });
            cx.subscribe(&composer, move |_, event: &ComposerSessionLinkPaste, _| {
                sink.borrow_mut().push(event.0);
            })
            .detach();
            cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
        });
        cx.simulate_keystrokes("secondary-a secondary-v");
        assert_eq!(links.borrow().as_slice(), &[id]);
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "keep this draft");
        });

        // A prose paste stays in the field and does not turn a referenced URL
        // into an attachment behind the user's back.
        let prose = format!("See {link}");
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(prose.clone())));
        cx.simulate_keystrokes("secondary-v");
        assert_eq!(links.borrow().as_slice(), &[id]);
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), prose)
        });
    }

    #[gpui::test]
    fn a_historical_message_editor_pastes_session_links_as_text(cx: &mut TestAppContext) {
        let (composer, cx) = setup_composer(cx);
        let link = raku_client::session_link::url(uuid::Uuid::new_v4());
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(link.clone())));
        cx.simulate_keystrokes("secondary-v");
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), link)
        });
    }

    #[gpui::test]
    fn an_opted_in_composer_stages_a_long_paste_and_appends_it_back(cx: &mut TestAppContext) {
        let text = long_paste();
        let (composer, cx) = setup_snippet_composer(cx);
        let snippets: Rc<RefCell<Vec<String>>> = Rc::default();
        let sink = snippets.clone();
        cx.update(|_, cx| {
            cx.subscribe(&composer, move |_, event: &ComposerTextSnippetPaste, _| {
                sink.borrow_mut().push(event.0.clone());
            })
            .detach();
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        });
        cx.simulate_keystrokes("secondary-v");
        assert_eq!(snippets.borrow().as_slice(), std::slice::from_ref(&text));
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "", "the paste is staged, not typed")
        });

        // Expanding appends after the draft. A selection — here everything —
        // is not a replacement target, and the old trailing-newline probe
        // cannot strand the snippet at the caret.
        cx.update(|_, cx| {
            composer.update(cx, |composer, cx| {
                composer.set_content("keep this draft", cx)
            });
        });
        cx.simulate_keystrokes("secondary-a");
        cx.update(|window, cx| {
            composer.update(cx, |composer, cx| {
                composer.insert_pasted_text_snippet(&text, window, cx);
            });
        });
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), format!("keep this draft\n{text}"));
        });
    }

    #[gpui::test]
    fn masked_input_translates_offsets_and_blocks_copy_and_cut(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "abc\n🔑中", px(300.));
        input.update(cx, |input, cx| {
            input.set_masked(true, cx);
        });
        cx.run_until_parked();

        assert_eq!(super::masked_display_text("abc\ndef"), "•••\n•••");

        input.read_with(cx, |input, _| {
            assert!(input.is_masked());
            // "abc\n🔑中" has byte boundaries 0, 1, 2, 3, 4, 8, 11.
            // Masked display "•••\n••" has boundaries 0, 3, 6, 9, 10, 13, 16.
            assert_eq!(input.display_len(), 16);
            for offset in [0, 1, 2, 3, 4, 8, 11] {
                let display = input.content_offset_to_display(offset);
                assert_eq!(input.display_offset_to_content(display), offset);
            }
            assert_eq!(input.content_offset_to_display(4), 10);
            assert_eq!(input.content_offset_to_display(8), 13);
        });

        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("sentinel".into())));
        cx.simulate_keystrokes("secondary-a secondary-c secondary-x");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("sentinel".to_owned())
        );
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "abc\n🔑中");
        });
    }

    #[gpui::test]
    fn ime_inverted_and_overflowing_utf16_ranges_do_not_panic(cx: &mut TestAppContext) {
        let (input, cx) = setup_input(cx, "hello👋", px(300.));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.range_from_utf16(&(5..2)), 2..5);
            assert_eq!(
                input.range_from_relative_utf16(2, &(usize::MAX..1)),
                3..input.content().len()
            );
        });

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.select_range(1..1, cx);
                input.replace_and_mark_text_in_range(None, "abc", Some(2..2), window, cx);
                input.replace_and_mark_text_in_range(Some(3..1), "Z", Some(1..1), window, cx);
            });
        });

        cx.read_entity(&input, |input, _| {
            assert_eq!(input.content(), "haZello👋");
        });
    }

    #[gpui::test]
    fn character_index_and_look_up_respect_bounds_clip_mask_and_masking(cx: &mut TestAppContext) {
        use gpui::{Bounds, EntityInputHandler, point, size};

        let (input, cx) = setup_input(cx, "hello 世界\nclipped line", px(200.));
        let (bounds, char_pos) = cx.read_entity(&input, |input, _| {
            let layout = input.last_layout.as_ref().unwrap();
            let rect_x = layout.bounds().left() + px(8.0);
            let rect_y = layout.bounds().top() + px(8.0);
            (layout.bounds(), point(rect_x, rect_y))
        });

        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                assert!(
                    EntityInputHandler::character_index_for_point(
                        input,
                        point(bounds.right() + px(40.0), bounds.center().y),
                        window,
                        cx,
                    )
                    .is_none(),
                    "points outside input bounds must return None"
                );
            });
        });

        cx.read_entity(&input, |input, _| {
            let (req, preview) = input
                .look_up_request_at(char_pos)
                .expect("point inside visible input text resolves word");
            assert_eq!(preview, "hello");
            assert!(req.font_family.is_some());
            let origin = (req.baseline_origin)(req.target_utf16);
            assert!(bounds.contains(&origin));
        });

        // When pointer sits inside an active selection, look_up_request_at returns the whole selection.
        input.update(cx, |input, cx| input.select_range(0..12, cx));
        cx.read_entity(&input, |input, _| {
            let (_, preview) = input
                .look_up_request_at(char_pos)
                .expect("selection lookup");
            assert_eq!(preview, "hello 世界");
        });

        // Points clipped beyond `last_clip_bounds` return None even if inside layout bounds.
        input.update(cx, |input, _| {
            input.last_clip_bounds = Some(Bounds::new(bounds.origin, size(px(4.0), px(4.0))));
        });
        cx.read_entity(&input, |input, _| {
            assert!(input.look_up_request_at(char_pos).is_none());
        });

        // Masked fields never expose characters to Look Up.
        input.update(cx, |input, cx| {
            input.last_clip_bounds = Some(bounds);
            input.set_masked(true, cx);
        });
        cx.run_until_parked();
        cx.read_entity(&input, |input, _| {
            assert!(input.look_up_request_at(char_pos).is_none());
            assert!(input.look_up_request_at_selection().is_none());
        });
    }

    #[gpui::test]
    fn row_extent_stays_inside_the_visible_part_of_the_field(cx: &mut TestAppContext) {
        use gpui::{Bounds, point, size};

        let (input, cx) = setup_input(cx, "one\ntwo\nthree\nfour", px(300.));
        input.update(cx, |input, _| {
            let bounds = input.last_layout.as_ref().unwrap().bounds();
            let (first_top, first_bottom) = input.row_extent(0).unwrap();
            let height = first_bottom - first_top;
            let end = input.content.len();
            assert_eq!(input.row_extent(end).unwrap().0, first_top + height * 3.0);

            // Scrolled to the top: the last row waits at the bottom edge.
            input.last_clip_bounds = Some(Bounds::new(
                bounds.origin,
                size(bounds.size.width, height * 2.0),
            ));
            assert_eq!(input.row_extent(end).unwrap().0, first_top + height);
            // Scrolled to the bottom: the first waits at the top edge.
            input.last_clip_bounds = Some(Bounds::new(
                point(bounds.left(), first_top + height * 2.0),
                size(bounds.size.width, height * 2.0),
            ));
            assert_eq!(input.row_extent(0).unwrap().0, first_top + height * 2.0);
        });
    }

    #[gpui::test]
    fn multiline_triple_click_selects_logical_line_and_double_click_drag_snaps_words(
        cx: &mut TestAppContext,
    ) {
        use gpui::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, point};

        let content = "alpha beta\ngamma delta\nepsilon";
        let (input, cx) = setup_input(cx, content, px(300.));
        let (beta_pt, delta_pt, alpha_pt, gamma_pt) = cx.read_entity(&input, |input, _| {
            let layout = input.last_layout.as_ref().unwrap();
            let pos = |byte_offset: usize| {
                let pt = layout.position_for_index(byte_offset).unwrap();
                point(pt.x + px(4.0), pt.y + px(8.0))
            };
            (pos(7), pos(18), pos(1), pos(12))
        });

        // Triple-click on line 2 selects only "gamma delta" (logical line, not whole content).
        cx.simulate_event(MouseDownEvent {
            position: delta_pt,
            modifiers: Modifiers::none(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: delta_pt,
            modifiers: Modifiers::none(),
            button: MouseButton::Left,
            click_count: 3,
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(&input.content()[input.selected_range()], "gamma delta");
        });

        // Double-click "beta" then drag forward to "gamma" and backward to "alpha": word boundaries snap cleanly.
        cx.simulate_event(MouseDownEvent {
            position: beta_pt,
            modifiers: Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(&input.content()[input.selected_range()], "beta");
        });

        cx.simulate_mouse_move(gamma_pt, MouseButton::Left, Modifiers::none());
        cx.read_entity(&input, |input, _| {
            assert_eq!(&input.content()[input.selected_range()], "beta\ngamma");
        });

        cx.simulate_mouse_move(alpha_pt, MouseButton::Left, Modifiers::none());
        cx.simulate_event(MouseUpEvent {
            position: alpha_pt,
            modifiers: Modifiers::none(),
            button: MouseButton::Left,
            click_count: 2,
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(&input.content()[input.selected_range()], "alpha beta");
        });
    }

    #[test]
    fn indent_guides_detect_step_and_bridge_blank_lines() {
        let rust = "\nfn main() {\n    let x = 1;\n\n    if true {\n        work();\n    }\n}\n";
        let (tabs, step, guides) = super::compute_indent_guides(rust);
        assert!(!tabs);
        assert_eq!(step, 4);
        assert_eq!(guides, vec![0, 0, 1, 1, 1, 2, 1, 0, 0]);

        let ts = "function f() {\n  if (a) {\n\n    return 1;\n  }\n}";
        let (tabs, step, guides) = super::compute_indent_guides(ts);
        assert!(!tabs);
        assert_eq!(step, 2);
        assert_eq!(guides, vec![0, 1, 1, 2, 1, 0]);

        let tabbed = "all:\n\techo hi\n\n\techo bye";
        let (tabs, _step, guides) = super::compute_indent_guides(tabbed);
        assert!(tabs);
        assert_eq!(guides, vec![0, 1, 1, 1]);

        let edge_blanks = "\n\n    indented\n\n";
        let (_tabs, _step, guides) = super::compute_indent_guides(edge_blanks);
        assert_eq!(guides, vec![0, 0, 1, 0, 0]);
    }

    #[gpui::test]
    fn code_editor_line_count_and_cursor_line_track_edits(cx: &mut TestAppContext) {
        let (input, cx) = cx.add_window_view(|window, cx| {
            let mut field = TextInput::new(window, cx).multi_line().code_editor();
            field.set_content("one\ntwo\nthree", cx);
            field
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.line_count(), 3);
            assert_eq!(input.cursor_line(), 2);
            assert!(input.has_empty_selection());
        });
        input.update(cx, |input, cx| {
            input.selected_range = 4..4;
            cx.notify();
        });
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.cursor_line(), 1);
        });
        input.update(cx, |input, cx| input.clear(cx));
        cx.read_entity(&input, |input, _| {
            assert_eq!(input.line_count(), 1);
            assert_eq!(input.cursor_line(), 0);
        });
    }

    #[gpui::test]
    fn composer_prediction_avoids_reflow_and_accepts_with_undo(cx: &mut TestAppContext) {
        cx.update(super::init);
        let (composer, cx) = cx.add_window_view(|window, cx| {
            let mut composer = ComposerInput::new(window, cx);
            composer.set_placeholder("Do anything...", cx);
            composer
        });
        let focus = cx.read_entity(&composer, |composer, _| composer.focus());
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.run_until_parked();

        let inner = cx.read_entity(&composer, |composer, _| composer.input.clone());
        let baseline_lines = cx.read_entity(&inner, |input, _| input.line_count());
        assert_eq!(baseline_lines, 1);

        // Long prediction must not overwrite placeholder or grow layout line count.
        let long_prediction = "word ".repeat(30);
        composer.update(cx, |composer, cx| {
            composer.set_prediction(Some(long_prediction.into()), cx);
        });
        cx.run_until_parked();
        cx.read_entity(&composer, |composer, cx| {
            assert!(composer.content(cx).is_empty());
            assert!(!composer.has_marked_text(cx));
        });
        cx.read_entity(&inner, |input, _| {
            assert_eq!(input.placeholder.as_ref(), "Do anything...");
            assert_eq!(input.line_count(), baseline_lines);
        });

        // IME marked range is surfaced accurately to the eligibility guard.
        inner.update(cx, |input, cx| {
            input.marked_range = Some(0..0);
            cx.notify();
        });
        cx.read_entity(&composer, |composer, cx| {
            assert!(composer.has_marked_text(cx));
        });
        inner.update(cx, |input, cx| {
            input.marked_range = None;
            cx.notify();
        });

        // Accepting via replace_range creates a discrete undo step and moves caret to end.
        composer.update(cx, |composer, cx| {
            composer.set_prediction(None, cx);
            composer.replace_range(0..0, "run the unit tests", cx);
        });
        cx.run_until_parked();
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "run the unit tests");
            assert_eq!(composer.cursor(cx), "run the unit tests".len());
        });

        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        cx.read_entity(&composer, |composer, cx| {
            assert_eq!(composer.content(cx), "");
        });
    }
}
