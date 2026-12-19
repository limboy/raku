//! Text selection spanning many painted text elements.
//!
//! GPUI has no built-in selection for text. Zed's markdown selects
//! continuously because its whole document is one element over one text model;
//! the transcript instead renders a *tree* of text elements inside a
//! virtualized list, so this module rebuilds that continuity.
//!
//! Every frame the renderer registers each painted text element in paint order
//! — which is document order — into a [`SelectionRegistry`]. A drag anchored in
//! one element resolves against that registry into per-element [`Span`]s:
//! partial in the anchor and head elements, whole for everything between. The
//! wash paints per element from its span, and copy joins the spans in order.
//!
//! This half is pure and gpui-free so it can be unit-tested; the geometry and
//! mouse listeners live in [`super::render`].

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;
use unicode_segmentation::UnicodeSegmentation;

/// Stable identity for one painted text element. `row` scopes it to a
/// transcript row so ids survive virtualized remounts; `index` orders elements
/// within that row.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TextKey {
    pub row: Rc<str>,
    pub index: usize,
}

impl TextKey {
    pub fn new(row: impl Into<Rc<str>>, index: usize) -> Self {
        Self {
            row: row.into(),
            index,
        }
    }
}

/// Separator inserted before a span when joining copied text across elements.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SpanBreak {
    #[default]
    Line,
    Paragraph,
    Tab,
}

impl SpanBreak {
    pub fn from_block_break(block_break: bool) -> Self {
        if block_break {
            Self::Paragraph
        } else {
            Self::Line
        }
    }
}

/// How an active selection snaps when dragged.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SelectionGranularity {
    #[default]
    Character,
    Word,
    Line,
}

/// One element's slice of the selection, in document order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Span<T = Rc<str>> {
    pub key: TextKey,
    /// Selected byte range of the element's flat text.
    pub range: Range<usize>,
    /// The element's full flat text. Snapshotted when the drag resolves, so
    /// copy still works after the element scrolls out of the registry.
    pub text: T,
    /// Separator inserted before this span when copying multiple elements.
    pub separator: SpanBreak,
}

/// The selection state for one transcript.
#[derive(Debug)]
pub struct Selection<T = Rc<str>> {
    /// Element that owns the drag: where the mouse went down.
    anchor: Option<TextKey>,
    /// Anchor byte range within `anchor` (zero-width for character drag,
    /// initial word/line for double/triple-click drag).
    anchor_range: Range<usize>,
    granularity: SelectionGranularity,
    dragging: bool,
    /// Resolved spans in document order. Empty until a drag moves.
    spans: Vec<Span<T>>,
    /// Spans belonging to an active drag whose anchor or earlier rows scrolled
    /// out of a virtualized registry above the viewport.
    offscreen_before: Vec<Span<T>>,
    /// Spans belonging to an active drag whose anchor or later rows scrolled
    /// out of a virtualized registry below the viewport.
    offscreen_after: Vec<Span<T>>,
}

impl<T> Default for Selection<T> {
    fn default() -> Self {
        Self {
            anchor: None,
            anchor_range: 0..0,
            granularity: SelectionGranularity::Character,
            dragging: false,
            spans: Vec::new(),
            offscreen_before: Vec::new(),
            offscreen_after: Vec::new(),
        }
    }
}

impl<T> Selection<T> {
    pub fn is_empty(&self) -> bool {
        self.spans.iter().all(|span| span.range.is_empty())
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Begin a drag anchored at `offset` in `key`.
    pub fn begin(&mut self, key: TextKey, offset: usize) {
        self.anchor = Some(key);
        self.anchor_range = offset..offset;
        self.granularity = SelectionGranularity::Character;
        self.dragging = true;
        self.spans.clear();
        self.offscreen_before.clear();
        self.offscreen_after.clear();
    }

    /// Begin with an immediate span: double- or triple-click in one element.
    pub fn begin_with_span(&mut self, key: TextKey, text: T, range: Range<usize>) {
        self.begin_with_granularity(key, text, range, SelectionGranularity::Character);
    }

    /// Begin with an immediate span and anchor granularity for follow-up dragging.
    pub fn begin_with_granularity(
        &mut self,
        key: TextKey,
        text: T,
        range: Range<usize>,
        granularity: SelectionGranularity,
    ) {
        self.anchor = Some(key.clone());
        self.anchor_range = range.clone();
        self.granularity = granularity;
        self.dragging = true;
        self.offscreen_before.clear();
        self.offscreen_after.clear();
        self.spans = vec![Span {
            key,
            range,
            text,
            separator: SpanBreak::Line,
        }];
    }

    /// The live drag's anchor offset, if `key` owns the drag.
    pub fn drag_anchor(&self, key: &TextKey) -> Option<usize> {
        (self.dragging && self.anchor.as_ref() == Some(key)).then_some(self.anchor_range.start)
    }

    pub fn anchor(&self) -> Option<&TextKey> {
        self.anchor.as_ref()
    }
}

impl<T: PartialEq> Selection<T> {
    /// Replace the resolved spans. True when they changed and a repaint is due.
    pub fn set_spans(&mut self, spans: Vec<Span<T>>) -> bool {
        if self.spans == spans {
            return false;
        }
        self.spans = spans;
        true
    }
}

impl<T: Clone + AsRef<str> + PartialEq> Selection<T> {
    /// Extend an active drag to `head` `(element index, byte offset)`, honoring
    /// the drag's granularity and preserving scrolled-off spans when the anchor
    /// unmounts from a virtualized list. Returns true when spans changed.
    pub fn extend_to<G>(
        &mut self,
        registry: &SelectionRegistry<G, T>,
        head: (usize, usize),
    ) -> bool {
        if !self.dragging || registry.entries().is_empty() {
            return false;
        }
        let Some(anchor_key) = self.anchor.as_ref() else {
            return false;
        };
        let head_index = head.0.min(registry.entries().len() - 1);
        let head_text = registry.entries()[head_index].text.as_ref();
        let (head_start, head_end) = match self.granularity {
            SelectionGranularity::Character => (head.1, head.1),
            SelectionGranularity::Word => {
                let word = word_range(head_text, head.1);
                (word.start, word.end)
            }
            SelectionGranularity::Line => {
                let line = line_range(head_text, head.1);
                (line.start, line.end)
            }
        };

        if let Some(anchor_index) = registry.position(anchor_key) {
            self.offscreen_before.clear();
            self.offscreen_after.clear();
            let anchor_start = (anchor_index, self.anchor_range.start);
            let anchor_end = (anchor_index, self.anchor_range.end);
            let start = anchor_start.min((head_index, head_start));
            let end = anchor_end.max((head_index, head_end));
            return self.set_spans(registry.resolve(start, end));
        }

        let anchor_is_before = !self.offscreen_before.is_empty()
            || self
                .spans
                .first()
                .is_some_and(|span| span.key == *anchor_key);
        if anchor_is_before {
            let prefix_end = self
                .spans
                .iter()
                .position(|span| registry.position(&span.key).is_some())
                .unwrap_or(self.spans.len());
            let mut prefix = self.spans[..prefix_end].to_vec();
            for span in &mut prefix {
                let len = span.text.as_ref().len();
                let start = if span.key == *anchor_key {
                    clamp_boundary(span.text.as_ref(), self.anchor_range.start)
                } else {
                    0
                };
                span.range = start..len;
            }
            let visible = registry.resolve((0, 0), (head_index, head_end));
            let mut combined = prefix.clone();
            combined.extend(visible);
            self.offscreen_before = prefix;
            self.offscreen_after.clear();
            return self.set_spans(combined);
        }

        let anchor_is_after = !self.offscreen_after.is_empty()
            || self
                .spans
                .last()
                .is_some_and(|span| span.key == *anchor_key);
        if anchor_is_after {
            let suffix_start = self
                .spans
                .iter()
                .rposition(|span| registry.position(&span.key).is_some())
                .map_or(0, |index| index + 1);
            let mut suffix = self.spans[suffix_start..].to_vec();
            for span in &mut suffix {
                let end = if span.key == *anchor_key {
                    clamp_boundary(span.text.as_ref(), self.anchor_range.end)
                } else {
                    span.text.as_ref().len()
                };
                span.range = 0..end;
            }
            let last_ix = registry.entries().len() - 1;
            let last_len = registry.entries()[last_ix].text.as_ref().len();
            let mut combined = registry.resolve((head_index, head_start), (last_ix, last_len));
            combined.extend(suffix.clone());
            self.offscreen_after = suffix;
            self.offscreen_before.clear();
            return self.set_spans(combined);
        }

        false
    }

    /// Shift+Click from a settled non-empty selection: re-arms drag from the
    /// existing anchor and extends to `head`.
    pub fn start_shift_extend<G>(
        &mut self,
        registry: &SelectionRegistry<G, T>,
        head: (usize, usize),
    ) -> bool {
        if self.is_empty() {
            return false;
        }
        let Some(anchor_key) = self.anchor.as_ref() else {
            return false;
        };
        let anchor_reachable = registry.position(anchor_key).is_some()
            || !self.offscreen_before.is_empty()
            || !self.offscreen_after.is_empty();
        if !anchor_reachable {
            return false;
        }
        self.dragging = true;
        self.granularity = SelectionGranularity::Character;
        self.extend_to(registry, head);
        true
    }
}

impl<T> Selection<T> {
    pub fn clear(&mut self) {
        self.anchor = None;
        self.anchor_range = 0..0;
        self.granularity = SelectionGranularity::Character;
        self.dragging = false;
        self.spans.clear();
        self.offscreen_before.clear();
        self.offscreen_after.clear();
    }

    /// The wash range for `key` this frame. `None` means nothing to paint.
    pub fn wash_range(&self, key: &TextKey) -> Option<Range<usize>> {
        self.spans
            .iter()
            .find(|span| span.key == *key && !span.range.is_empty())
            .map(|span| span.range.clone())
    }

    /// Resolved spans in document order.
    pub fn spans(&self) -> &[Span<T>] {
        &self.spans
    }
}

impl<T: AsRef<str>> Selection<T> {
    /// Finish `key`'s drag. Returns the selected text when non-empty.
    pub fn end_drag(&mut self, key: &TextKey) -> Option<String> {
        if self.anchor.as_ref() != Some(key) || !self.dragging {
            return None;
        }
        self.dragging = false;
        if self.is_empty() {
            self.clear();
            return None;
        }
        Some(self.text())
    }

    /// The full selected text, or `None` when nothing is selected.
    pub fn selected_text(&self) -> Option<String> {
        (!self.is_empty()).then(|| self.text())
    }

    /// The full selected text, spans joined in document order.
    pub fn text(&self) -> String {
        let mut out = String::new();
        let mut has_span = false;
        for span in &self.spans {
            if has_span {
                match span.separator {
                    SpanBreak::Line => out.push('\n'),
                    SpanBreak::Paragraph => out.push_str("\n\n"),
                    SpanBreak::Tab => out.push('\t'),
                }
            }
            out.push_str(&span.text.as_ref()[span.range.clone()]);
            has_span = true;
        }
        out
    }
}

/// One painted text element as seen by the current frame. `G` carries whatever
/// geometry the renderer needs to hit-test it — a `TextLayout` in practice, and
/// `()` in tests, which keeps this module free of any UI dependency.
#[derive(Clone, Debug)]
pub struct RegisteredText<G = (), T = Rc<str>> {
    pub key: TextKey,
    pub text: T,
    /// Separator inserted before this element when copying across elements.
    pub separator: SpanBreak,
    pub geometry: G,
}

/// The frame's document-ordered text elements. Paint order is document order,
/// so the renderer simply pushes as it paints and clears at the frame's start.
///
/// Holding the geometry here — rather than in each element's own closures — is
/// what lets the transcript install exactly one set of mouse listeners per
/// frame instead of three per painted text element.
#[derive(Debug)]
pub struct SelectionRegistry<G = (), T = Rc<str>> {
    entries: Vec<RegisteredText<G, T>>,
}

impl<G, T> Default for SelectionRegistry<G, T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<G, T> SelectionRegistry<G, T> {
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn push(&mut self, entry: RegisteredText<G, T>) {
        self.entries.push(entry);
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[RegisteredText<G, T>] {
        &self.entries
    }

    pub fn position(&self, key: &TextKey) -> Option<usize> {
        self.entries.iter().position(|entry| entry.key == *key)
    }
}

impl<G, T: Clone + AsRef<str>> SelectionRegistry<G, T> {
    /// Resolve a selection between two `(element index, byte offset)` points
    /// into per-element spans. Either direction works; empty slices are
    /// skipped, and the first span never carries a block break.
    pub fn resolve(&self, a: (usize, usize), b: (usize, usize)) -> Vec<Span<T>> {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let mut spans = Vec::new();
        let last = self.entries.len().saturating_sub(1);
        for index in start.0..=end.0.min(last) {
            let entry = &self.entries[index];
            let text = entry.text.as_ref();
            let from = if index == start.0 { start.1 } else { 0 };
            let to = if index == end.0 { end.1 } else { text.len() };
            let from = clamp_boundary(text, from);
            let to = clamp_boundary(text, to);
            // A fully crossed empty code line carries no glyph range to wash,
            // but keeping its span preserves the blank line when copying.
            let crossed_empty = text.is_empty() && index > start.0 && index < end.0;
            if from < to || crossed_empty {
                spans.push(Span {
                    key: entry.key.clone(),
                    range: from..to,
                    text: entry.text.clone(),
                    separator: entry.separator,
                });
            }
        }
        spans
    }
}

/// Clamp a byte offset into `text` and snap it down to a char boundary. Mouse
/// hit-testing lands on boundaries already; this guards the arithmetic paths.
fn clamp_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Shared handles the renderer clones into paint closures.
pub struct SelectionState<G = (), T = Rc<str>> {
    pub selection: Rc<RefCell<Selection<T>>>,
    pub registry: Rc<RefCell<SelectionRegistry<G, T>>>,
    /// Last known pointer position `(x, y)` during an active drag, used for
    /// edge-driven autoscroll across frames.
    pub drag_pointer: Rc<Cell<Option<(f32, f32)>>>,
}

impl<G, T> Clone for SelectionState<G, T> {
    fn clone(&self) -> Self {
        Self {
            selection: self.selection.clone(),
            registry: self.registry.clone(),
            drag_pointer: self.drag_pointer.clone(),
        }
    }
}

impl<G, T> Default for SelectionState<G, T> {
    fn default() -> Self {
        Self {
            selection: Rc::default(),
            registry: Rc::default(),
            drag_pointer: Rc::new(Cell::new(None)),
        }
    }
}

impl<G, T> SelectionState<G, T> {
    /// Drop both the persisted spans and this frame's hit-test geometry.
    pub fn clear(&self) {
        self.selection.borrow_mut().clear();
        self.registry.borrow_mut().clear();
        self.drag_pointer.set(None);
    }
}

/// Byte range around `offset` for a double click: a Unicode UAX #29 word
/// boundary segment (with trailing-edge word preference across spaces).
pub fn word_range(text: &str, offset: usize) -> Range<usize> {
    let offset = clamp_boundary(text, offset);
    let is_word_segment = |segment: &str| {
        segment
            .chars()
            .any(|ch| ch.is_alphanumeric() || ch == '_')
    };
    let mut prev: Option<(usize, &str)> = None;
    for (index, segment) in text.split_word_bound_indices() {
        let end = index + segment.len();
        if offset < end {
            if segment.chars().all(char::is_whitespace)
                && let Some((prev_index, prev_segment)) = prev
                && prev_index + prev_segment.len() == offset
                && is_word_segment(prev_segment)
            {
                return prev_index..offset;
            }
            return index..end;
        }
        prev = Some((index, segment));
    }
    if let Some((prev_index, prev_segment)) = prev
        && prev_index + prev_segment.len() == offset
        && is_word_segment(prev_segment)
    {
        return prev_index..offset;
    }
    offset..offset
}

/// Byte range of the logical line containing `offset`, for a triple click.
pub fn line_range(text: &str, offset: usize) -> Range<usize> {
    let offset = clamp_boundary(text, offset);
    let start = text[..offset].rfind('\n').map_or(0, |newline| newline + 1);
    let end = text[offset..]
        .find('\n')
        .map_or(text.len(), |newline| offset + newline);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(entries: &[(&str, &str)]) -> SelectionRegistry {
        // Geometry defaults to `()` here: resolve() is pure index arithmetic.
        let mut registry = SelectionRegistry::default();
        for (index, (row, text)) in entries.iter().enumerate() {
            registry.push(RegisteredText {
                key: TextKey::new(*row, index),
                text: Rc::from(*text),
                separator: SpanBreak::from_block_break(index > 0),
                geometry: (),
            });
        }
        registry
    }

    fn sample() -> SelectionRegistry {
        registry(&[
            ("r1", "first paragraph"),
            ("r1", "second"),
            ("r2", "third one"),
        ])
    }

    fn selected(registry: &SelectionRegistry, spans: &[Span]) -> Vec<String> {
        let _ = registry;
        spans
            .iter()
            .map(|span| span.text[span.range.clone()].to_owned())
            .collect()
    }

    #[test]
    fn resolves_within_one_element() {
        let registry = sample();
        let spans = registry.resolve((0, 6), (0, 15));
        assert_eq!(selected(&registry, &spans), vec!["paragraph"]);
        // Direction does not matter.
        assert_eq!(registry.resolve((0, 15), (0, 6)), spans);
    }

    #[test]
    fn resolves_across_elements_covering_middles_whole() {
        let registry = sample();
        let spans = registry.resolve((0, 6), (2, 5));
        assert_eq!(
            selected(&registry, &spans),
            vec!["paragraph", "second", "third"]
        );
        // A bottom-up drag resolves identically.
        assert_eq!(registry.resolve((2, 5), (0, 6)), spans);
    }

    #[test]
    fn resolve_clamps_offsets_and_indexes() {
        let registry = sample();
        let spans = registry.resolve((0, 0), (99, 999));
        assert_eq!(
            selected(&registry, &spans),
            vec!["first paragraph", "second", "third one"]
        );
    }

    #[test]
    fn resolve_snaps_offsets_to_char_boundaries() {
        let registry = registry(&[("r1", "héllo")]);
        // Byte 2 is inside the 'é'; snapping down keeps the slice valid.
        let spans = registry.resolve((0, 2), (0, 5));
        assert_eq!(spans[0].range.start, 1);
        assert!(!spans.is_empty());
    }

    #[test]
    fn drag_lifecycle_and_copy_joining() {
        let registry = sample();
        let mut selection = Selection::default();
        let anchor = TextKey::new("r1", 0);

        selection.begin(anchor.clone(), 6);
        assert_eq!(selection.drag_anchor(&anchor), Some(6));
        assert_eq!(selection.drag_anchor(&TextKey::new("r1", 1)), None);

        let spans = registry.resolve((0, 6), (1, 6));
        assert!(selection.set_spans(spans.clone()));
        // An unchanged resolve must not force a repaint.
        assert!(!selection.set_spans(spans));

        assert_eq!(selection.wash_range(&anchor), Some(6..15));
        assert_eq!(selection.wash_range(&TextKey::new("r1", 1)), Some(0..6));
        assert_eq!(selection.wash_range(&TextKey::new("r2", 2)), None);

        // Elements starting a new block join with a paragraph break.
        assert_eq!(
            selection.end_drag(&anchor).as_deref(),
            Some("paragraph\n\nsecond")
        );
        assert_eq!(selection.text(), "paragraph\n\nsecond");

        // A mouse-down outside every text element clears the settled selection.
        selection.clear();
        assert!(selection.is_empty());
        assert_eq!(selection.anchor(), None);
    }

    #[test]
    fn line_oriented_copy_uses_single_newlines_and_preserves_blank_rows() {
        let registry = registry(&[("line-1", "one"), ("line-2", ""), ("line-3", "two")]);
        let mut selection = Selection::default();
        selection.set_spans(registry.resolve((0, 0), (2, 3)));

        // The fixture marks later elements as block starts; Review overrides
        // that flag because every registered element is one logical code line.
        for span in &mut selection.spans {
            span.separator = SpanBreak::Line;
        }
        assert_eq!(selection.text(), "one\n\ntwo");
    }

    #[test]
    fn a_click_without_movement_clears_on_release() {
        let mut selection: Selection = Selection::default();
        let key = TextKey::new("r1", 0);
        selection.begin(key.clone(), 3);
        assert_eq!(selection.end_drag(&key), None);
        assert!(selection.is_empty());
        assert_eq!(selection.anchor(), None);
    }

    #[test]
    fn double_and_triple_click_spans() {
        let mut selection = Selection::default();
        let key = TextKey::new("r1", 0);
        let text: Rc<str> = Rc::from("hello world");
        selection.begin_with_span(key.clone(), text.clone(), 6..11);
        assert_eq!(selection.wash_range(&key), Some(6..11));
        assert_eq!(selection.end_drag(&key).as_deref(), Some("world"));
    }

    #[test]
    fn word_ranges_follow_word_characters() {
        let text = "let foo_bar = 12;";
        assert_eq!(word_range(text, 5), 4..11);
        assert_eq!(word_range(text, 4), 4..11);
        assert_eq!(word_range(text, 11), 4..11);
        assert_eq!(word_range(text, 15), 14..16);
        assert_eq!(&text[word_range(text, 12)], "=");
        assert_eq!(word_range(text, 3), 0..3);

        // Mid-character offsets snap down rather than panicking.
        let unicode = "héllo wörld";
        assert_eq!(&unicode[word_range(unicode, 2)], "héllo");
    }

    #[test]
    fn line_ranges_cover_the_surrounding_logical_line() {
        let text = "first line\nsecond line\nthird";
        assert_eq!(line_range(text, 3), 0..10);
        assert_eq!(line_range(text, 15), 11..22);
        assert_eq!(line_range(text, text.len()), 23..28);
    }

    #[test]
    fn registry_positions_survive_rebuilds() {
        let mut registry: SelectionRegistry<(), Rc<str>> = SelectionRegistry::default();
        registry.push(RegisteredText {
            key: TextKey::new("row-a", 0),
            text: Rc::from("a"),
            separator: SpanBreak::Line,
            geometry: (),
        });
        assert_eq!(registry.position(&TextKey::new("row-a", 0)), Some(0));
        assert_eq!(registry.position(&TextKey::new("row-b", 0)), None);
        registry.clear();
        assert!(registry.is_empty());
        assert_eq!(registry.position(&TextKey::new("row-a", 0)), None);
    }

    #[test]
    fn resolve_clones_shared_text_handles_without_reallocating() {
        let mut registry: SelectionRegistry<(), Rc<str>> = SelectionRegistry::default();
        let handle: Rc<str> = Rc::from("shared block text");
        registry.push(RegisteredText {
            key: TextKey::new("row-a", 0),
            text: handle.clone(),
            separator: SpanBreak::Line,
            geometry: (),
        });

        let spans = registry.resolve((0, 0), (0, 6));
        assert_eq!(spans.len(), 1);
        assert!(Rc::ptr_eq(&spans[0].text, &handle));
    }

    #[test]
    fn table_copy_uses_tabs_within_rows_and_newlines_across_rows_and_paragraphs() {
        let mut registry = SelectionRegistry::default();
        let cells = [
            ("t1", "Header A", SpanBreak::Paragraph),
            ("t1", "Header B", SpanBreak::Tab),
            ("t1", "Cell 1", SpanBreak::Line),
            ("t1", "Cell 2", SpanBreak::Tab),
            ("after", "Following paragraph", SpanBreak::Paragraph),
        ];
        for (index, (row, text, separator)) in cells.iter().enumerate() {
            registry.push(RegisteredText {
                key: TextKey::new(*row, index),
                text: Rc::from(*text),
                separator: *separator,
                geometry: (),
            });
        }
        let mut selection = Selection::default();
        selection.set_spans(registry.resolve((0, 0), (4, 9)));
        assert_eq!(
            selection.text(),
            "Header A\tHeader B\nCell 1\tCell 2\n\nFollowing"
        );
    }

    #[test]
    fn word_and_line_granularity_extend_forwards_and_backwards_keeping_anchor() {
        let registry = registry(&[("r1", "alpha beta gamma"), ("r2", "delta epsilon")]);
        let mut selection = Selection::default();
        let r1 = TextKey::new("r1", 0);

        selection.begin_with_granularity(
            r1.clone(),
            Rc::from("alpha beta gamma"),
            6..10,
            SelectionGranularity::Word,
        );
        // Extend forward into the next block's second word ("epsilon", ending at 13).
        assert!(selection.extend_to(&registry, (1, 10)));
        assert_eq!(selection.text(), "beta gamma\n\ndelta epsilon");

        // Reverse backwards before anchor ("alpha", starting at 0); anchor word "beta" stays included.
        assert!(selection.extend_to(&registry, (0, 2)));
        assert_eq!(selection.text(), "alpha beta");

        // Returning over the anchor snaps back cleanly to the anchor word.
        assert!(selection.extend_to(&registry, (0, 8)));
        assert_eq!(selection.text(), "beta");

        // Line granularity includes full logical lines across paragraphs.
        selection.clear();
        selection.begin_with_granularity(
            TextKey::new("r2", 1),
            Rc::from("delta epsilon"),
            0..13,
            SelectionGranularity::Line,
        );
        assert!(selection.extend_to(&registry, (0, 12)));
        assert_eq!(selection.text(), "alpha beta gamma\n\ndelta epsilon");
    }

    #[test]
    fn word_range_supports_cjk_contractions_and_trailing_edge() {
        let text = "don't stop 世界こんにちは";
        // "don't" is kept together as one UAX #29 word, including trailing edge.
        assert_eq!(&text[word_range(text, 1)], "don't");
        assert_eq!(&text[word_range(text, 5)], "don't");
        // Trailing edge after "stop" picks "stop", not the space after it.
        assert_eq!(&text[word_range(text, 10)], "stop");
        // Non-empty CJK segment selected rather than panicking or merging everything.
        let cjk_offset = text.find('世').unwrap();
        let cjk_word = word_range(text, cjk_offset);
        assert!(text[cjk_word.clone()].contains('世'));
    }

    #[test]
    fn virtualized_offscreen_anchor_preserves_spans_and_recovers_when_scrolled_back() {
        fn slice_registry(rows: &[(usize, &str)]) -> SelectionRegistry {
            let mut reg = SelectionRegistry::default();
            for (index, text) in rows {
                reg.push(RegisteredText {
                    key: TextKey::new(format!("row-{index}"), *index),
                    text: Rc::from(*text),
                    separator: SpanBreak::Paragraph,
                    geometry: (),
                });
            }
            reg
        }

        // Downward drag: anchor at row 0 scrolls out the top while dragging down.
        let full = slice_registry(&[
            (0, "zero zero"),
            (1, "one one"),
            (2, "two two"),
            (3, "three three"),
        ]);
        let mut selection = Selection::default();
        selection.begin(TextKey::new("row-0", 0), 5);
        assert!(selection.extend_to(&full, (1, 3)));
        assert_eq!(selection.text(), "zero\n\none");

        // Rows 0 and 1 unmount; registry now holds rows 2 and 3.
        let scrolled_down = slice_registry(&[(2, "two two"), (3, "three three")]);
        assert!(selection.extend_to(&scrolled_down, (1, 5)));
        assert_eq!(
            selection.text(),
            "zero\n\none one\n\ntwo two\n\nthree"
        );

        // Scrolling back so row 0 re-enters the registry resumes normal resolution.
        assert!(selection.extend_to(&full, (1, 7)));
        assert_eq!(selection.text(), "zero\n\none one");

        // Upward drag: anchor at row 3 scrolls out the bottom while dragging up.
        selection.clear();
        selection.begin(TextKey::new("row-3", 3), 5);
        assert!(selection.extend_to(&full, (2, 4)));
        assert_eq!(selection.text(), "two\n\nthree");

        let scrolled_up = slice_registry(&[(0, "zero zero"), (1, "one one")]);
        assert!(selection.extend_to(&scrolled_up, (0, 5)));
        assert_eq!(
            selection.text(),
            "zero\n\none one\n\ntwo two\n\nthree"
        );

        // Scrolling back down recovers the original anchor cleanly.
        assert!(selection.extend_to(&full, (1, 4)));
        assert_eq!(selection.text(), "one\n\ntwo two\n\nthree");
    }
}
