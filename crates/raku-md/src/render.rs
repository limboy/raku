//! [`BlockTree`] → GPUI elements.
//!
//! Two properties drive every decision here.
//!
//! **One shaped element per block.** A paragraph becomes a single
//! [`StyledText`] over one flat string with `TextRun`s for its inline styles —
//! not one element per line, and not an element per styled span. Layout cost
//! per block is therefore one measured-layout node and one `shape_text` call,
//! which GPUI's line-layout cache reuses verbatim across frames when the text
//! and wrap width are unchanged.
//! Math paragraphs use one measured element with retained native glyph layouts
//! and cached formula images (see [`math_text`]); ordinary prose stays on the
//! StyledText path.
//!
//! **Color is paint, geometry is layout.** Syntax highlighting, inline-code
//! washes and the selection wash are all painted from geometry read back out of
//! the text's own [`TextLayout`], so none of them can change a row's measured
//! height. That is what lets a streaming code block colorize progressively
//! without ever reflowing, and what keeps the transcript's row measurements
//! stable while a selection is dragged across it.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, BorderStyle, Bounds, ClipboardItem, CursorStyle, DispatchPhase, FocusHandle, Font,
    FontFallbacks, FontStyle, FontWeight, Hsla, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, SharedString,
    StrikethroughStyle, StyledText, TextAlign, TextLayout, TextRun, UnderlineStyle, Window, canvas,
    div, font, point, prelude::*, px, quad, relative, size,
};
use raku_protocol::composer::PromptToken;
use raku_ui::platform::{LookUpRequest, utf8_offset_to_utf16, utf16_offset_to_utf8};
use regex::Regex;

use super::file_links::FileLinks;
use super::highlight::{self, Lang, TokenClass};
use super::mend::PENDING_LINK_URL;
use super::parser::{Block, IncrementalParser, InlineRun, ListItem, TableAlign, TopBlock};
use super::selection::{
    RegisteredText, SelectionGranularity, SelectionRegistry, SelectionState, SpanBreak, TextKey,
    line_range, word_range,
};
use super::veil::{RowVeil, apply_veil};
use raku_ui::theme::{DEFAULT_FONT_WEIGHT, SMALL_UI_FONT_SIZE, Theme, sp};
use raku_ui::ui::FocusOutline as _;
use raku_ui::ui::menu::{ContextMenuHandle, context_menu};
use raku_ui::ui::tooltip::Tooltip;

mod math_text;

fn intersect_non_empty(
    bounds: Bounds<Pixels>,
    clip: Option<Bounds<Pixels>>,
) -> Option<Bounds<Pixels>> {
    let visible = match clip {
        Some(clip) => bounds.intersect(&clip),
        None => bounds,
    };
    (visible.size.width > px(0.0) && visible.size.height > px(0.0)).then_some(visible)
}

#[derive(Clone, Copy)]
struct AlignedPaintMetrics {
    align: TextAlign,
    hit_bounds: Option<Bounds<Pixels>>,
    clip_bounds: Option<Bounds<Pixels>>,
}

impl Default for AlignedPaintMetrics {
    fn default() -> Self {
        Self {
            align: TextAlign::Left,
            hit_bounds: None,
            clip_bounds: None,
        }
    }
}

/// Laid-out `TextLayout` paired with the alignment, hit-test box, clip mask,
/// font family, code ranges, and link ranges recorded during paint.
#[derive(Clone)]
pub struct AlignedTextLayout {
    layout: TextLayout,
    metrics: Rc<Cell<AlignedPaintMetrics>>,
    font_family: SharedString,
    code_family: SharedString,
    code_ranges: Rc<[Range<usize>]>,
    links: Option<Rc<[(Range<usize>, String)]>>,
}

impl AlignedTextLayout {
    fn new(
        layout: TextLayout,
        font_family: SharedString,
        code_family: SharedString,
        code_ranges: Rc<[Range<usize>]>,
        links: Option<Rc<[(Range<usize>, String)]>>,
    ) -> Self {
        Self {
            layout,
            metrics: Rc::default(),
            font_family,
            code_family,
            code_ranges,
            links,
        }
    }

    fn set_paint_metrics(
        &self,
        align: TextAlign,
        hit_bounds: Bounds<Pixels>,
        clip_bounds: Bounds<Pixels>,
    ) {
        self.metrics.set(AlignedPaintMetrics {
            align,
            hit_bounds: Some(hit_bounds),
            clip_bounds: Some(clip_bounds),
        });
    }

    fn font_family_at(&self, offset: usize) -> &str {
        if self.code_ranges.iter().any(|range| range.contains(&offset)) {
            self.code_family.as_ref()
        } else {
            self.font_family.as_ref()
        }
    }

    fn is_missing(&self) -> bool {
        layout_missing(&self.layout)
    }

    fn bounds(&self) -> Bounds<Pixels> {
        if self.is_missing() {
            Bounds::default()
        } else {
            self.layout.bounds()
        }
    }

    fn visible_hit_bounds(&self) -> Option<Bounds<Pixels>> {
        let metrics = self.metrics.get();
        let hit = metrics.hit_bounds.unwrap_or_else(|| self.bounds());
        intersect_non_empty(hit, metrics.clip_bounds)
    }

    fn visible_text_bounds(&self) -> Option<Bounds<Pixels>> {
        intersect_non_empty(self.bounds(), self.metrics.get().clip_bounds)
    }

    fn range_rects(&self, range: &Range<usize>, pad_x: f32, inset_y: f32) -> Vec<Bounds<Pixels>> {
        range_rects_aligned(
            &self.layout,
            self.metrics.get().align,
            range,
            pad_x,
            inset_y,
        )
    }

    fn index_for_position(&self, position: Point<Pixels>, closest: bool) -> Result<usize, usize> {
        if self.is_missing() {
            return Err(0);
        }
        let bounds = self.layout.bounds();
        let len = self.layout.len();
        if position.y < bounds.top() {
            return Err(0);
        }
        if position.y > bounds.bottom() {
            return Err(len);
        }

        let align = self.metrics.get().align;
        let line_height = self.layout.line_height();
        let lines = self.layout.line_layouts();
        let mut row_top = bounds.top();
        let mut line_start = 0;

        for (line_ix, line) in lines.iter().enumerate() {
            let line_end = line_start + line.len();
            let unwrapped = &line.unwrapped_layout;
            let is_last_line = line_ix + 1 == lines.len();
            let wrap_boundaries = line.wrap_boundaries();
            let row_count = wrap_boundaries.len() + 1;
            let mut row_start = line_start;
            let mut row_start_x = Pixels::ZERO;

            for row_ix in 0..row_count {
                let (row_end, row_end_x) = if let Some(boundary) = wrap_boundaries.get(row_ix) {
                    let glyph = &unwrapped.runs[boundary.run_ix].glyphs[boundary.glyph_ix];
                    (line_start + glyph.index, glyph.position.x)
                } else {
                    (line_end, unwrapped.width)
                };
                let row_bottom = row_top + line_height;
                let is_last_row = is_last_line && row_ix + 1 == row_count;
                if position.y < row_bottom || (is_last_row && position.y <= bounds.bottom()) {
                    let row_width = row_end_x - row_start_x;
                    let row_origin_x = aligned_row_origin_x(&bounds, align, row_width);
                    let local_x = position.x - row_origin_x;
                    if local_x < Pixels::ZERO {
                        return Err(row_start);
                    }
                    if local_x >= row_width {
                        return Err(row_end);
                    }
                    let unwrapped_x = row_start_x + local_x;
                    let local_start = row_start - line_start;
                    let local_end = row_end - line_start;
                    return if closest {
                        let idx = unwrapped
                            .closest_index_for_x(unwrapped_x)
                            .clamp(local_start, local_end);
                        Ok(line_start + idx)
                    } else {
                        let idx = unwrapped
                            .index_for_x(unwrapped_x)
                            .unwrap_or(local_end)
                            .clamp(local_start, local_end);
                        Ok(line_start + idx)
                    };
                }
                row_start = row_end;
                row_start_x = row_end_x;
                row_top = row_bottom;
            }
            line_start = line_end + 1;
        }
        Err(len)
    }

    fn baseline_origin_for_index(&self, index: usize) -> Option<(Point<Pixels>, f32)> {
        if self.is_missing() {
            return None;
        }
        let bounds = self.layout.bounds();
        let align = self.metrics.get().align;
        let line_height = self.layout.line_height();
        let lines = self.layout.line_layouts();
        let index = index.min(self.layout.len());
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
                        let row_width = row_end_x - row_start_x;
                        let row_origin_x = aligned_row_origin_x(&bounds, align, row_width);
                        let x = row_origin_x + unwrapped.x_for_index(clamped - line_start)
                            - row_start_x;
                        let padding_top =
                            (line_height - unwrapped.ascent - unwrapped.descent) / 2.0;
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
}

/// Selection geometry: the laid-out text handle for one painted element.
#[derive(Clone)]
pub enum TextGeometry {
    Text(AlignedTextLayout),
    Math(math_text::Geometry),
}

impl TextGeometry {
    pub fn bounds(&self) -> Bounds<Pixels> {
        match self {
            Self::Text(layout) => layout.bounds(),
            Self::Math(layout) => layout.bounds(),
        }
    }

    pub fn visible_hit_bounds(&self) -> Option<Bounds<Pixels>> {
        match self {
            Self::Text(layout) => layout.visible_hit_bounds(),
            Self::Math(layout) => layout.visible_hit_bounds(),
        }
    }

    pub fn visible_text_bounds(&self) -> Option<Bounds<Pixels>> {
        match self {
            Self::Text(layout) => layout.visible_text_bounds(),
            Self::Math(layout) => layout.visible_text_bounds(),
        }
    }

    pub fn index_for_position(&self, position: Point<Pixels>) -> Result<usize, usize> {
        self.char_index_for_position(position)
    }

    pub fn char_index_for_position(&self, position: Point<Pixels>) -> Result<usize, usize> {
        match self {
            Self::Text(layout) => layout.index_for_position(position, false),
            Self::Math(layout) => layout.char_index_for_position(position),
        }
    }

    pub fn caret_index_for_position(&self, position: Point<Pixels>) -> usize {
        match self {
            Self::Text(layout) => match layout.index_for_position(position, true) {
                Ok(offset) | Err(offset) => offset,
            },
            Self::Math(layout) => layout.caret_index_for_position(position),
        }
    }

    pub fn baseline_origin_for_index(&self, index: usize) -> Option<(Point<Pixels>, f32)> {
        match self {
            Self::Text(layout) => layout.baseline_origin_for_index(index),
            Self::Math(layout) => layout.baseline_origin_for_index(index),
        }
    }

    pub fn link_at_offset(&self, offset: usize) -> Option<&str> {
        match self {
            Self::Text(layout) => layout
                .links
                .as_deref()?
                .iter()
                .find(|(range, _)| range.contains(&offset))
                .map(|(_, url)| url.as_str()),
            Self::Math(layout) => layout.link_at_offset(offset),
        }
    }

    pub fn font_family_at(&self, offset: usize) -> &str {
        match self {
            Self::Text(layout) => layout.font_family_at(offset),
            Self::Math(layout) => layout.font_family_at(offset),
        }
    }

    fn is_missing(&self) -> bool {
        match self {
            Self::Text(layout) => layout.is_missing(),
            Self::Math(layout) => layout.is_missing(),
        }
    }

    fn range_rects(&self, range: &Range<usize>, pad_x: f32, inset_y: f32) -> Vec<Bounds<Pixels>> {
        match self {
            Self::Text(layout) => layout.range_rects(range, pad_x, inset_y),
            Self::Math(layout) => layout.range_rects(range),
        }
    }
}

/// The transcript's shared selection handles, specialised to real geometry.
pub type TranscriptSelection = SelectionState<TextGeometry, SharedString>;

/// An optional app-owned override for clicked markdown links.
///
/// The markdown renderer stays unaware of projects and workspace surfaces;
/// callers that do have that context can intercept a link, while every other
/// markdown view continues to use GPUI's ordinary URL opener.
pub type LinkHandler = Rc<dyn Fn(&str, &mut Window, &mut gpui::App)>;

/// Target prefix for a clickable agent mention.
///
/// The renderer only says which agent the mention stands for; the app resolves
/// it against Settings and ignores a name that no longer exists.
pub const AGENT_LINK_PREFIX: &str = "raku-agent:";

/// App-owned hooks that make a `sh run` fence runnable. The block itself is
/// never rewritten; a run's terminal renders beneath it. Keys are the block's
/// element ordinal, stable for a settled message.
#[derive(Clone)]
pub struct CodeRunHooks {
    pub runs: Rc<HashMap<usize, CodeRunView>>,
    pub run: CodeRunAction,
}

#[derive(Clone)]
pub struct CodeRunView {
    pub running: bool,
    pub terminal: gpui::AnyView,
}

/// Run the block at an ordinal with its source.
pub type CodeRunAction = Rc<dyn Fn(usize, SharedString, &mut Window, &mut gpui::App)>;

// ── Layout metrics ─────────────────────────────────────────────────────────
//
// Everything in this block participates in measurement, so these are the only
// numbers that can change a transcript row's height.

/// Paragraph and inline metrics for one text scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub text_size: f32,
    pub line_height: f32,
    pub code_text_size: f32,
    pub code_line_height: f32,
    /// Vertical gap between sibling blocks.
    pub block_gap: f32,
}

impl Metrics {
    /// Assistant response scale, matching the transcript's body text.
    pub const BODY: Self = Self {
        text_size: 14.0,
        line_height: 21.0,
        code_text_size: 13.0,
        code_line_height: 19.5,
        block_gap: 10.0,
    };

    /// User-message scale. Markdown blocks keep the bubble's established body
    /// geometry instead of making every existing plain prompt subtly reflow.
    pub const USER_MESSAGE: Self = Self {
        text_size: 14.5,
        line_height: 21.0,
        code_text_size: 13.0,
        code_line_height: 19.5,
        block_gap: 10.0,
    };

    /// Compact scale for reasoning, tool detail, and other secondary content.
    /// One notch under [`Metrics::BODY`], not a miniature: secondary reading
    /// text stays close to prose size and leans on color for its hierarchy.
    pub const COMPACT: Self = Self {
        text_size: 13.5,
        line_height: 19.5,
        code_text_size: 13.0,
        code_line_height: 19.5,
        block_gap: 7.0,
    };

    /// The prose and code font sizes the constants above were authored against.
    /// [`Metrics::scaled`] is the identity at these values, so the settings'
    /// defaults reproduce the authored transcript exactly.
    const AUTHORED_UI_FONT_SIZE: f32 = 14.0;
    const AUTHORED_CODE_FONT_SIZE: f32 = 13.0;

    /// These metrics rescaled to a prose size (the transcript setting, or the
    /// fixed chrome size elsewhere) and the code font size setting; each
    /// surface keeps its authored proportions. Values land on half pixels so
    /// scaled text stays as crisp as the authored sizes.
    pub fn scaled(self, prose_font_size: f32, code_font_size: f32) -> Self {
        let ui = prose_font_size / Self::AUTHORED_UI_FONT_SIZE;
        let code = code_font_size / Self::AUTHORED_CODE_FONT_SIZE;
        let half = |value: f32| (value * 2.0).round() / 2.0;
        Self {
            text_size: half(self.text_size * ui),
            line_height: half(self.line_height * ui),
            code_text_size: half(self.code_text_size * code),
            code_line_height: half(self.code_line_height * code),
            block_gap: half(self.block_gap * ui),
        }
    }
}

pub const SANS_FAMILY: &str = ".SystemUIFont";
/// The bundled mono face. "SF Mono" only exists on machines that installed it
/// with Xcode or Terminal, and silently falls back to the sans face when it
/// does not — which reads as proportional code.
pub const MONO_FAMILY: &str = raku_ui::theme::DEFAULT_CODE_FAMILY;
/// Inline `code` in prose. A GPUI paragraph is shaped at one font size, so an
/// inline run cannot be set smaller than the text around it: this is the same
/// mono design drawn at 0.9 em inside an unchanged em box (ascender and
/// descender are preserved), so code sits a notch under the prose size while
/// sharing its baseline. See `scripts/derive-inline-mono.py`.
pub const INLINE_MONO_FAMILY: &str = "JetBrains Mono Small";

/// Inline-code wash geometry. Paint-only: the box overhangs the glyphs
/// horizontally and insets vertically inside the line box.
const CODE_WASH_RADIUS: f32 = 4.0;
const CODE_WASH_PAD_X: f32 = 2.5;
const CODE_WASH_INSET_Y: f32 = 1.5;

/// A link's underline: a faint stroke of the link's own text color, so the
/// rule marks the link without competing with the words above it.
fn link_underline(text: Hsla) -> Hsla {
    text.opacity(0.32)
}

/// Heading scale relative to body text, by level.
fn heading_metrics(level: u8, metrics: &Metrics) -> (f32, f32, FontWeight) {
    let (scale, weight) = match level {
        1 => (1.45, FontWeight::BOLD),
        2 => (1.28, FontWeight::BOLD),
        3 => (1.14, FontWeight::SEMIBOLD),
        4 => (1.05, FontWeight::SEMIBOLD),
        _ => (1.0, FontWeight::SEMIBOLD),
    };
    let size = (metrics.text_size * scale).round();
    (size, (size * 1.42).round(), weight)
}

// ── Palette ────────────────────────────────────────────────────────────────

/// Colors for markdown paint, resolved once per render from the theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub text: Hsla,
    pub secondary: Hsla,
    pub tertiary: Hsla,
    pub ghost: Hsla,
    pub border: Hsla,
    pub inset: Hsla,
    pub overlay: Hsla,
    pub code_wash: Hsla,
    pub selection: Hsla,
    pub search_match: Hsla,
    pub active_search_match: Hsla,
    pub accent: Hsla,
    pub focus_ring: Hsla,
    pub added: Hsla,
    pub removed: Hsla,
    pub code: crate::code_theme::CodeTheme,
}

impl Palette {
    pub fn from_theme(theme: &Theme) -> Self {
        let search_yellow = gpui::hsla(
            48.0 / 360.0,
            0.95,
            if theme.is_dark { 0.48 } else { 0.55 },
            1.0,
        );
        let active_search_orange = gpui::hsla(
            30.0 / 360.0,
            1.0,
            if theme.is_dark { 0.50 } else { 0.54 },
            1.0,
        );
        Self {
            text: theme.text,
            secondary: theme.text_secondary,
            tertiary: theme.text_tertiary,
            ghost: theme.text_ghost,
            border: theme.border,
            inset: theme.inset,
            overlay: theme.overlay,
            code_wash: theme.code_wash,
            selection: theme.selection,
            search_match: search_yellow.opacity(if theme.is_dark { 0.18 } else { 0.20 }),
            active_search_match: active_search_orange.opacity(if theme.is_dark {
                0.78
            } else {
                0.70
            }),
            accent: theme.accent,
            focus_ring: theme.focus_ring(),
            added: theme.success,
            removed: theme.danger,
            code: crate::code_theme::CodeTheme::from_theme(theme),
        }
    }

    pub fn token(&self, class: TokenClass) -> Hsla {
        self.code.token(class)
    }
}

// ── Flattened inline text ──────────────────────────────────────────────────

/// One block's inline content, ready to shape: a flat string, the `TextRun`s
/// that tile it exactly, plus the byte ranges that need paint-only decoration.
#[derive(Debug)]
pub struct FlatText {
    pub text: SharedString,
    pub runs: Vec<TextRun>,
    pub links: Rc<[(Range<usize>, String)]>,
    pub code_ranges: Rc<[Range<usize>]>,
    pub math: Option<Rc<math_text::MathData>>,
    pub active_link: Option<Rc<Cell<Option<usize>>>>,
}

/// One literal find-in-page hit inside a shaped markdown text element.
///
/// `ordinal` is the same stable per-row element ordinal used by [`TextKey`],
/// so a search performed before an off-screen row is mounted can still point
/// at the exact range the renderer will paint after navigation reveals it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextSearchMatch {
    pub ordinal: usize,
    pub range: Range<usize>,
}

/// Paint-only search state for one markdown row. The match list is prepared
/// when the query changes; rendering only indexes the ranges for each visible
/// text element and never scans the message again on a frame.
#[derive(Clone)]
pub struct SearchHighlights {
    pub matches: Rc<Vec<TextSearchMatch>>,
    pub active: Option<TextSearchMatch>,
}

/// A range of one rendered text element that links to something Raku owns,
/// such as the side chat started from that quote. It is drawn with a dashed
/// underline and behaves like a link: click, Tab focus, and Enter all route
/// `target` through the context's link handler.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InlineAnchor {
    /// The element's ordinal within its row, as in [`TextKey::index`].
    pub index: usize,
    pub range: Range<usize>,
    pub target: Rc<str>,
}

pub type InlineAnchors = Rc<[InlineAnchor]>;

/// Flatten inline runs for shaping. Pure given the palette and base weight.
pub fn flatten(
    runs: &[InlineRun],
    palette: &Palette,
    base_weight: FontWeight,
    base_color: Hsla,
    file_links: Option<&FileLinks>,
) -> FlatText {
    let mut text = String::new();
    let mut out: Vec<TextRun> = Vec::with_capacity(runs.len());
    let mut links: Vec<(Range<usize>, String)> = Vec::new();
    let mut code_ranges: Vec<Range<usize>> = Vec::new();
    let mut math = Vec::new();

    for run in runs {
        if run.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&run.text);
        let end = text.len();
        if run.style.math {
            math.push(math_text::MathSpan {
                range: start..end,
                latex: std::sync::Arc::from(run.text.as_str()),
                display: false,
            });
        }
        // A mention reads as ordinary text; an agent mention is a link the
        // app resolves to that agent's settings.
        let agent_target = (run.style.prompt_token
            == Some(raku_protocol::composer::PromptTokenKind::Agent)
            && run.style.link.is_none())
        .then(|| run.text.strip_prefix('@'))
        .flatten()
        .filter(|name| !name.is_empty())
        .map(|name| format!("{AGENT_LINK_PREFIX}{name}"));

        // Only a code span resolves a workspace file, but a span that resolves
        // is a link: the mono face, the code colour and the wash would put the
        // link underline inside the chip, so clickable code takes the
        // paragraph's link styling instead.
        let file_target = ((run.style.code
            || run.style.prompt_token == Some(raku_protocol::composer::PromptTokenKind::File))
            && run.style.link.is_none())
        .then(|| {
            file_links.and_then(|index| {
                index.resolve(&run.text).or_else(|| {
                    run.text
                        .strip_prefix('@')
                        .and_then(|path| index.resolve(path))
                })
            })
        })
        .flatten();
        let link = run
            .style
            .link
            .as_ref()
            .or(file_target.as_ref())
            .or(agent_target.as_ref());
        let as_code = run.style.code && link.is_none();

        let mut run_font = font(if as_code {
            INLINE_MONO_FAMILY
        } else {
            SANS_FAMILY
        });
        run_font.weight = if as_code {
            // Inline code keeps the default weight inside bold prose and headings.
            DEFAULT_FONT_WEIGHT
        } else if run.style.bold && base_weight < FontWeight::SEMIBOLD {
            FontWeight::SEMIBOLD
        } else {
            base_weight
        };
        run_font.style = if run.style.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };

        if as_code {
            // Merge neighbouring code runs so their washes form one box.
            match code_ranges.last_mut() {
                Some(range) if range.end == start => range.end = end,
                _ => code_ranges.push(start..end),
            }
        }
        if let Some(url) = link {
            // A still-streaming link keeps link styling — so the URL settling
            // changes nothing visually — but must not become clickable.
            if url != PENDING_LINK_URL {
                match links.last_mut() {
                    Some((range, last)) if range.end == start && last == url => range.end = end,
                    _ => links.push((start..end, url.clone())),
                }
            }
        }

        let text_run = TextRun {
            len: run.text.len(),
            font: run_font,
            // Inline code keeps the prose color; the mono face and the wash
            // already set it apart, so a hue would only add noise.
            // A mention carries the key colour so it reads as one unit.
            color: if run.style.prompt_token.is_some() {
                palette.accent
            } else {
                base_color
            },
            // Inline code's wash is painted as *rounded* quads by the canvas
            // underlay; a run background could only ever be a square box.
            background_color: None,
            // A mention's key colour is its affordance; no link underline.
            underline: (link.is_some() && run.style.prompt_token.is_none()).then_some(
                UnderlineStyle {
                    color: Some(link_underline(base_color)),
                    thickness: px(1.0),
                    wavy: false,
                },
            ),
            strikethrough: run.style.strikethrough.then_some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(palette.tertiary),
            }),
        };
        if link.is_none()
            && !run.style.code
            && !run.style.math
            && run.style.prompt_token.is_none()
            && let Some(index) = file_links
        {
            let mut cursor = 0;
            for (range, target) in index.mentions(&run.text) {
                if range.start > cursor {
                    out.push(TextRun {
                        len: range.start - cursor,
                        ..text_run.clone()
                    });
                }
                out.push(TextRun {
                    len: range.len(),
                    underline: Some(UnderlineStyle {
                        color: Some(link_underline(base_color)),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..text_run.clone()
                });
                cursor = range.end;
                links.push((start + range.start..start + range.end, target));
            }
            if cursor < run.text.len() {
                out.push(TextRun {
                    len: run.text.len() - cursor,
                    ..text_run
                });
            }
        } else {
            out.push(text_run);
        }
    }

    let active_link = (!links.is_empty()).then(|| Rc::new(Cell::new(None)));
    FlatText {
        text: text.into(),
        runs: out,
        links: Rc::from(links),
        code_ranges: Rc::from(code_ranges),
        math: (!math.is_empty()).then(|| Rc::new(math_text::MathData::new(math))),
        active_link,
    }
}

/// A flat string with uniform styling, for non-markdown transcript text.
pub fn flatten_plain(
    text: impl Into<SharedString>,
    family: impl Into<SharedString>,
    weight: FontWeight,
    color: Hsla,
) -> FlatText {
    let text: SharedString = text.into();
    let mut run_font = font(family);
    run_font.weight = weight;
    let runs = if text.is_empty() {
        Vec::new()
    } else {
        vec![TextRun {
            len: text.len(),
            font: run_font,
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }]
    };
    FlatText {
        text,
        runs,
        links: Rc::from([]),
        code_ranges: Rc::from([]),
        math: None,
        active_link: None,
    }
}

// ── Per-message state ──────────────────────────────────────────────────────

#[derive(PartialEq)]
struct CachedStyle {
    palette: Palette,
    metrics: Metrics,
    font_family: SharedString,
    code_family: SharedString,
    fallbacks: Option<FontFallbacks>,
}

/// Everything the renderer keeps between frames for one markdown body.
///
/// The flatten cache is keyed by element ordinal and pruned only back to the
/// parser's stable prefix, so a streamed delta rebuilds the final block's
/// elements and reuses every settled one.
pub struct MarkdownView {
    parser: IncrementalParser,
    prompt_tokens: Vec<PromptToken>,
    /// Mended replacement for the final block while streaming.
    tail: Vec<TopBlock>,
    flats: RefCell<HashMap<usize, Rc<FlatText>>>,
    /// First element ordinal belonging to the final block — the only block an
    /// append can change. Recorded during render, because only the renderer
    /// knows how many text elements each block expands into.
    volatile_from: Cell<usize>,
    /// Style the cached flats were built for. Colors live inside `TextRun`s, so
    /// a theme or font switch has to drop them or the transcript keeps the old
    /// colors or glyph geometry.
    style: RefCell<Option<CachedStyle>>,
    /// Index changes refresh settled links once. A weak reference preserves
    /// identity without off-screen rows keeping obsolete file indexes alive.
    file_links: RefCell<Option<Weak<FileLinks>>>,
    /// Per-element opacity spans for the live response. Text is committed to
    /// layout immediately; only these paint colors animate.
    veil: RefCell<RowVeil>,
    /// Code-block ordinals currently showing successful copy feedback. Kept
    /// outside the parsed/flattened caches so a three-second icon change never
    /// invalidates text shaping.
    copied_code_blocks: Rc<RefCell<HashMap<usize, u64>>>,
    streaming: Cell<bool>,
}

impl Default for MarkdownView {
    fn default() -> Self {
        Self::new()
    }
}

impl MarkdownView {
    pub fn new() -> Self {
        Self {
            parser: IncrementalParser::new(),
            prompt_tokens: Vec::new(),
            tail: Vec::new(),
            flats: RefCell::new(HashMap::new()),
            volatile_from: Cell::new(0),
            style: RefCell::new(None),
            file_links: RefCell::new(None),
            veil: RefCell::new(RowVeil::default()),
            copied_code_blocks: Rc::new(RefCell::new(HashMap::new())),
            streaming: Cell::new(false),
        }
    }

    /// A view attached to an already-streaming body. Its first rendered text
    /// becomes the full-opacity baseline; later appends fade normally.
    pub fn seeded() -> Self {
        let view = Self::new();
        *view.veil.borrow_mut() = RowVeil::seeded();
        view
    }

    /// Reattach an existing parsed view without animating text that arrived
    /// while its session was off screen.
    pub fn seed_streaming_baseline(&self) {
        *self.veil.borrow_mut() = RowVeil::seeded();
    }

    /// Point the view at `text`. `mend` closes hanging inline markers, which is
    /// wanted while a response streams and not once it has settled.
    /// Bytes of source this view retains. Parsed structures run to roughly
    /// seventeen times this, so it is the honest unit for bounding a cache.
    pub fn source_len(&self) -> usize {
        self.parser.text().len()
    }

    pub fn set_text(&mut self, text: &str, mend: bool) {
        let was_streaming = self.streaming.replace(mend);
        if !mend && was_streaming {
            *self.veil.borrow_mut() = RowVeil::default();
        } else if mend && !was_streaming && !self.parser.text().is_empty() {
            // A completed body that starts streaming again already has a
            // rendered baseline. Do not make that history dissolve again.
            *self.veil.borrow_mut() = RowVeil::seeded();
        }
        let changed = self.parser.text() != text;
        let append = !changed || text.starts_with(self.parser.text());
        if changed {
            self.parser.set_text(text);
        }
        // The mended display tail depends only on the source and the
        // streaming flag. Deriving it re-mends — and, with a hanging marker,
        // re-parses — the final block, and `set_text` runs for every visible
        // row on every frame, so a frame that changed neither input must not
        // pay for it.
        if changed || mend != was_streaming {
            let tail = if mend {
                self.parser.display_tail().unwrap_or_default()
            } else {
                Vec::new()
            };
            if changed || tail != self.tail {
                self.tail = tail;
                // Markdown block structure only ever extends the final block,
                // so every element before it is still valid. A streamed delta
                // thus re-flattens one block instead of the whole response.
                let boundary = if append { self.volatile_from.get() } else { 0 };
                self.flats
                    .borrow_mut()
                    .retain(|ordinal, _| *ordinal < boundary);
            }
        }
    }

    /// Cache a settled prompt's token-aware parse once, keeping work off frames.
    pub fn set_prompt(&mut self, text: &str, tokens: &[PromptToken]) {
        if self.parser.text() == text && self.prompt_tokens == tokens {
            return;
        }
        // Cache the received metadata, including invalid spans, so malformed
        // persisted data cannot force a reparse on every frame. The parser
        // validates spans before using them.
        self.prompt_tokens = tokens.to_vec();
        if self.prompt_tokens.is_empty() {
            self.parser.reset(text);
        } else {
            self.parser.reset_prompt(text, &self.prompt_tokens);
        }
        self.tail.clear();
        self.flats.borrow_mut().clear();
        self.streaming.set(false);
    }

    pub fn is_fading(&self) -> bool {
        self.streaming.get() && self.veil.borrow().is_fading()
    }

    /// Drop cached flats if the style they were built for no longer applies.
    fn sync_style(&self, ctx: &Ctx) {
        let current = CachedStyle {
            palette: *ctx.palette,
            metrics: ctx.metrics,
            font_family: ctx.font_family.clone(),
            code_family: ctx.code_family.clone(),
            fallbacks: ctx.font_fallbacks.clone(),
        };
        let mut style = self.style.borrow_mut();
        if style.as_ref() != Some(&current) {
            *style = Some(current);
            self.flats.borrow_mut().clear();
        }
    }

    fn sync_file_links(&self, links: Option<&Arc<FileLinks>>) {
        let mut previous = self.file_links.borrow_mut();
        let unchanged = match (previous.as_ref(), links) {
            (None, None) => true,
            (Some(previous), Some(current)) => {
                std::ptr::eq(previous.as_ptr(), Arc::as_ptr(current))
            }
            _ => false,
        };
        if !unchanged {
            *previous = links.map(Arc::downgrade);
            self.flats.borrow_mut().clear();
        }
    }

    /// Flattened inline content for the element at `ordinal`, built on miss.
    fn flat(&self, ordinal: usize, build: impl FnOnce() -> FlatText) -> Rc<FlatText> {
        self.flats
            .borrow_mut()
            .entry(ordinal)
            .or_insert_with(|| Rc::new(build()))
            .clone()
    }

    /// Display blocks in document order: the settled prefix, then the mended
    /// tail when one is active.
    fn blocks(&self) -> impl Iterator<Item = &Block> + '_ {
        let all = &self.parser.tree().blocks;
        let settled = if self.tail.is_empty() {
            all.len()
        } else {
            self.parser.display_tail_start()
        };
        all[..settled]
            .iter()
            .chain(self.tail.iter())
            .map(|top| &top.block)
    }
}

// ── Render context ─────────────────────────────────────────────────────────

/// Everything a render pass needs, plus the element counter that assigns
/// document-ordered keys. Keys stay stable frame to frame as long as the block
/// structure does, which is what lets a selection survive scrolling.
pub struct Ctx<'a> {
    row: Rc<str>,
    palette: &'a Palette,
    metrics: Metrics,
    font_family: SharedString,
    code_family: SharedString,
    font_fallbacks: Option<FontFallbacks>,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    link_handler: Option<LinkHandler>,
    code_run: Option<CodeRunHooks>,
    image_renderer: Option<ImageRenderer>,
    file_links: Option<Arc<FileLinks>>,
    /// Cross-frame flatten cache, when this render has one to consult.
    cache: Option<&'a MarkdownView>,
    next_ordinal: Cell<usize>,
    /// Separator inserted before the next element when copying across elements.
    next_separator: Cell<SpanBreak>,
    animate_streaming: bool,
    math_enabled: bool,
    math_menu: Option<ContextMenuHandle>,
    wrap_math_menu: bool,
    anchors: Option<InlineAnchors>,
    now: Instant,
}

impl<'a> Ctx<'a> {
    /// Paragraph metrics at this context's scale.
    pub fn metrics(&self) -> Metrics {
        self.metrics
    }

    pub fn new(
        row: impl Into<Rc<str>>,
        palette: &'a Palette,
        metrics: Metrics,
        selection: TranscriptSelection,
    ) -> Self {
        Self {
            row: row.into(),
            palette,
            metrics,
            font_family: SANS_FAMILY.into(),
            code_family: MONO_FAMILY.into(),
            font_fallbacks: None,
            selection,
            search: None,
            link_handler: None,
            code_run: None,
            image_renderer: None,
            file_links: None,
            cache: None,
            next_ordinal: Cell::new(0),
            next_separator: Cell::new(SpanBreak::Paragraph),
            animate_streaming: true,
            math_enabled: true,
            math_menu: None,
            wrap_math_menu: false,
            anchors: None,
            now: Instant::now(),
        }
    }

    pub fn selection(&self) -> &TranscriptSelection {
        &self.selection
    }

    pub fn with_font_family(mut self, family: SharedString) -> Self {
        self.font_family = family;
        self
    }

    pub fn with_code_font_family(mut self, family: SharedString) -> Self {
        self.code_family = family;
        self
    }

    /// Fallbacks for text this context shapes itself. These runs never reach
    /// the element tree's text style, so the fallback must travel with them.
    pub fn with_font_fallbacks(mut self, fallbacks: Option<FontFallbacks>) -> Self {
        self.font_fallbacks = fallbacks;
        self
    }

    pub fn with_link_handler(mut self, handler: LinkHandler) -> Self {
        self.link_handler = Some(handler);
        self
    }

    /// Offer Run on `sh run` fences. Surfaces without hooks render them as
    /// ordinary code blocks.
    pub fn with_code_run(mut self, hooks: CodeRunHooks) -> Self {
        self.code_run = Some(hooks);
        self
    }

    pub fn with_image_renderer(mut self, renderer: ImageRenderer) -> Self {
        self.image_renderer = Some(renderer);
        self
    }

    pub fn with_file_links(mut self, links: Option<Arc<FileLinks>>) -> Self {
        self.file_links = links;
        self
    }

    pub fn with_search_highlights(mut self, highlights: SearchHighlights) -> Self {
        self.search = Some(highlights);
        self
    }

    /// Draw dashed, clickable anchors over ranges of this row's text.
    pub fn with_inline_anchors(mut self, anchors: Option<InlineAnchors>) -> Self {
        self.anchors = anchors.filter(|anchors| !anchors.is_empty());
        self
    }

    pub fn with_streaming_animation(mut self, animate: bool) -> Self {
        self.animate_streaming = animate;
        self
    }

    pub fn with_math_enabled(mut self, enabled: bool) -> Self {
        self.math_enabled = enabled;
        self
    }

    /// Contribute formula actions to an existing message menu.
    pub fn with_context_menu(mut self, menu: ContextMenuHandle) -> Self {
        self.math_menu = Some(menu);
        self.wrap_math_menu = false;
        self
    }

    /// Give a standalone Markdown surface its own formula context menu.
    pub fn with_math_context_menu(mut self, menu: ContextMenuHandle) -> Self {
        self.math_menu = Some(menu);
        self.wrap_math_menu = true;
        self
    }

    fn with_cache(&self, view: &'a MarkdownView) -> Self {
        Self {
            row: self.row.clone(),
            palette: self.palette,
            metrics: self.metrics,
            font_family: self.font_family.clone(),
            code_family: self.code_family.clone(),
            font_fallbacks: self.font_fallbacks.clone(),
            selection: self.selection.clone(),
            search: self.search.clone(),
            link_handler: self.link_handler.clone(),
            code_run: self.code_run.clone(),
            image_renderer: self.image_renderer.clone(),
            file_links: self.file_links.clone(),
            cache: Some(view),
            next_ordinal: Cell::new(self.next_ordinal.get()),
            next_separator: Cell::new(self.next_separator.get()),
            animate_streaming: self.animate_streaming,
            math_enabled: self.math_enabled,
            math_menu: self.math_menu.clone(),
            wrap_math_menu: self.wrap_math_menu,
            anchors: self.anchors.clone(),
            now: Instant::now(),
        }
    }

    fn next_key(&self) -> TextKey {
        let ordinal = self.next_ordinal.get();
        self.next_ordinal.set(ordinal + 1);
        TextKey::new(self.row.clone(), ordinal)
    }

    fn take_separator(&self) -> SpanBreak {
        self.next_separator.replace(SpanBreak::Line)
    }

    /// Flatten through the cache when one is wired: a settled block reuses its
    /// string and `TextRun`s untouched, so an unchanged paragraph costs one
    /// `Rc` clone per frame instead of a fresh allocation.
    fn flat(&self, ordinal: usize, build: impl FnOnce() -> FlatText) -> Rc<FlatText> {
        // Resolve the authored families once per cache miss. Only the bundled
        // code face has a separate optical cut for inline code.
        let build = || {
            let mut flat = build();
            let custom_code = self.code_family != MONO_FAMILY;
            for run in &mut flat.runs {
                if run.font.family == SANS_FAMILY {
                    run.font.family = self.font_family.clone();
                } else if custom_code
                    && matches!(run.font.family.as_ref(), MONO_FAMILY | INLINE_MONO_FAMILY)
                {
                    run.font.family = self.code_family.clone();
                }
                run.font.fallbacks = self.font_fallbacks.clone();
            }
            flat
        };
        match self.cache {
            Some(view) => view.flat(ordinal, build),
            None => Rc::new(build()),
        }
    }
}

// ── The shared text primitive ──────────────────────────────────────────────

fn link_key_handler(
    flat: &FlatText,
    handler: Option<LinkHandler>,
) -> impl Fn(&KeyDownEvent, &mut Window, &mut gpui::App) + 'static {
    let links = flat.links.clone();
    let active = flat
        .active_link
        .as_ref()
        .expect("clickable links have keyboard state")
        .clone();
    move |event, window, cx| {
        if links.is_empty() || event.keystroke.modifiers != Default::default() {
            return;
        }
        let current = active.get().filter(|index| *index < links.len());
        match event.keystroke.key.as_str() {
            "right" | "down" => {
                active.set(Some(current.map_or(0, |index| (index + 1) % links.len())))
            }
            "left" | "up" => active.set(Some(current.map_or(links.len() - 1, |index| {
                (index + links.len() - 1) % links.len()
            }))),
            "home" => active.set(Some(0)),
            "end" => active.set(Some(links.len() - 1)),
            "escape" => active.set(None),
            "enter" | "space" => {
                let url = &links[current.unwrap_or(0)].1;
                if let Some(handler) = &handler {
                    handler(url, window, cx);
                } else {
                    cx.open_url(url);
                }
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
        window.refresh();
    }
}

fn link_index_at(
    geometry: &AlignedTextLayout,
    links: &[(Range<usize>, String)],
    position: Point<Pixels>,
) -> Option<usize> {
    let offset = geometry.index_for_position(position, false).ok()?;
    links.iter().position(|(range, _)| range.contains(&offset))
}

#[derive(IntoElement)]
struct LinkableTextElement {
    id: SharedString,
    styled: StyledText,
    underlay: AnyElement,
    geometry: AlignedTextLayout,
    links: Rc<[(Range<usize>, String)]>,
    active_link: Rc<Cell<Option<usize>>>,
    link_handler: Option<LinkHandler>,
    selection: TranscriptSelection,
    cell_padding: Option<(f32, f32)>,
    link_focus: Rc<RefCell<Option<FocusHandle>>>,
}

impl gpui::RenderOnce for LinkableTextElement {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        let state = window.use_keyed_state(self.id.clone(), cx, |_, cx| {
            (
                cx.focus_handle().tab_index(0).tab_stop(true),
                Rc::new(Cell::new(None::<usize>)),
                Rc::new(Cell::new(false)),
            )
        });
        let (focus, down_link, hovered_link) = state.read(cx).clone();
        *self.link_focus.borrow_mut() = Some(focus.clone());

        let links_for_key = self.links.clone();
        let active_for_key = self.active_link.clone();
        let handler_for_key = self.link_handler.clone();

        let geometry_for_move = self.geometry.clone();
        let links_for_move = self.links.clone();
        let hovered_for_move = hovered_link.clone();

        let hovered_for_exit = hovered_link.clone();

        let geometry_for_down = self.geometry.clone();
        let links_for_down = self.links.clone();
        let down_for_down = down_link.clone();

        let geometry_for_up = self.geometry;
        let links_for_up = self.links;
        let down_for_up = down_link;
        let selection_for_up = self.selection;
        let handler_for_up = self.link_handler;

        let mut wrapper = div().relative().w_full().min_w_0();
        if let Some((pad_x, pad_y)) = self.cell_padding {
            wrapper = wrapper
                .flex_auto()
                .flex()
                .flex_col()
                .px(px(pad_x))
                .py(px(pad_y));
        }

        wrapper
            .id(self.id)
            .track_focus(&focus)
            .tab_group()
            .tab_index(0)
            .tab_stop(true)
            .cursor(if hovered_link.get() {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            })
            .on_key_down(move |event, window, cx| {
                if links_for_key.is_empty() || event.keystroke.modifiers != Default::default() {
                    return;
                }
                let current = active_for_key
                    .get()
                    .filter(|index| *index < links_for_key.len());
                match event.keystroke.key.as_str() {
                    "right" | "down" => active_for_key.set(Some(
                        current.map_or(0, |index| (index + 1) % links_for_key.len()),
                    )),
                    "left" | "up" => {
                        active_for_key.set(Some(current.map_or(links_for_key.len() - 1, |index| {
                            (index + links_for_key.len() - 1) % links_for_key.len()
                        })))
                    }
                    "home" => active_for_key.set(Some(0)),
                    "end" => active_for_key.set(Some(links_for_key.len() - 1)),
                    "escape" => active_for_key.set(None),
                    "enter" | "space" => {
                        let url = &links_for_key[current.unwrap_or(0)].1;
                        if let Some(handler) = &handler_for_key {
                            handler(url, window, cx);
                        } else {
                            cx.open_url(url);
                        }
                    }
                    _ => return,
                }
                window.prevent_default();
                cx.stop_propagation();
                window.refresh();
            })
            .on_hover(move |hovered, window, _| {
                if !hovered && hovered_for_exit.replace(false) {
                    window.refresh();
                }
            })
            .on_mouse_move(move |event, window, _| {
                let over =
                    link_index_at(&geometry_for_move, &links_for_move, event.position).is_some();
                if hovered_for_move.replace(over) != over {
                    window.refresh();
                }
            })
            .on_mouse_down(MouseButton::Left, move |event, window, _| {
                // Suppress GPUI's automatic mouse-down focus transfer so
                // selecting text and pressing Cmd+C/Ctrl+C never activates
                // keyboard focus treatment on the paragraph.
                window.prevent_default();
                down_for_down.set(link_index_at(
                    &geometry_for_down,
                    &links_for_down,
                    event.position,
                ));
            })
            .on_mouse_down(MouseButton::Right, |_, window, _| {
                window.prevent_default();
            })
            .on_mouse_up(MouseButton::Left, move |event, window, cx| {
                let pressed = down_for_up.take();
                if !selection_for_up.selection.borrow().is_empty() {
                    return;
                }
                if let Some(index) = pressed
                    && link_index_at(&geometry_for_up, &links_for_up, event.position) == Some(index)
                {
                    let url = &links_for_up[index].1;
                    if let Some(handler) = &handler_for_up {
                        handler(url, window, cx);
                    } else {
                        cx.open_url(url);
                    }
                }
            })
            .child(self.underlay)
            .child(self.styled)
    }
}

/// One selectable, decorated text element.
///
/// The `canvas` underlay is an *earlier sibling* than the text, so GPUI paints
/// it first — underneath the glyphs — while the text's prepaint has already
/// filled in the shared [`TextLayout`]. That ordering is what lets a pure-paint
/// pass read real glyph geometry without a second layout pass.
#[allow(clippy::too_many_arguments)]
fn text_element_with_selection(
    flat: &FlatText,
    runs: Vec<TextRun>,
    code_family: SharedString,
    key: TextKey,
    selection: TranscriptSelection,
    search: Option<SearchHighlights>,
    link_handler: Option<LinkHandler>,
    code_wash: Hsla,
    selection_wash: Hsla,
    search_match_wash: Hsla,
    active_search_match_wash: Hsla,
    link_focus_color: Hsla,
    separator: SpanBreak,
    dashed: Vec<Range<usize>>,
    dashed_color: Hsla,
    emphasis: (Rc<[Range<usize>]>, Hsla),
    cell_padding: Option<(f32, f32)>,
) -> AnyElement {
    let font_family = runs
        .first()
        .map(|run| run.font.family.clone())
        .unwrap_or_else(|| SharedString::from(SANS_FAMILY));
    let styled = StyledText::new(flat.text.clone()).with_runs(runs);
    let links_rc: Option<Rc<[(Range<usize>, String)]>> =
        (!flat.links.is_empty()).then(|| flat.links.clone());
    let aligned = AlignedTextLayout::new(
        styled.layout().clone(),
        font_family,
        code_family,
        flat.code_ranges.clone(),
        links_rc.clone(),
    );
    let link_focus: Rc<RefCell<Option<FocusHandle>>> = Rc::new(RefCell::new(None));

    let underlay = canvas(|_, _, _| (), {
        let text = flat.text.clone();
        let code_ranges = flat.code_ranges.clone();
        let aligned = aligned.clone();
        let geometry = TextGeometry::Text(aligned.clone());
        let key = key.clone();
        let links = flat.links.clone();
        let active_link = flat.active_link.clone();
        let link_focus = link_focus.clone();
        let selection = selection.clone();
        move |bounds, _, window, _| {
            aligned.set_paint_metrics(
                window.text_style().text_align,
                bounds,
                window.content_mask().bounds,
            );
            for range in code_ranges.iter() {
                for rect in geometry.range_rects(range, CODE_WASH_PAD_X, CODE_WASH_INSET_Y) {
                    window.paint_quad(quad(
                        rect,
                        px(CODE_WASH_RADIUS),
                        code_wash,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
            if let Some(search) = &search {
                let first = search
                    .matches
                    .partition_point(|found| found.ordinal < key.index);
                for found in search.matches[first..]
                    .iter()
                    .take_while(|found| found.ordinal == key.index)
                {
                    let color = if search.active.as_ref() == Some(found) {
                        active_search_match_wash
                    } else {
                        search_match_wash
                    };
                    for rect in geometry.range_rects(&found.range, 1.0, 1.0) {
                        window.paint_quad(quad(
                            rect,
                            px(2.0),
                            color,
                            px(0.0),
                            gpui::transparent_black(),
                            BorderStyle::default(),
                        ));
                    }
                }
            }
            for range in &dashed {
                for rect in geometry.range_rects(range, 0.0, 0.0) {
                    paint_dashed_underline(window, rect, dashed_color);
                }
            }
            for range in emphasis.0.iter() {
                for rect in geometry.range_rects(range, 1.0, 1.0) {
                    window.paint_quad(quad(
                        rect,
                        px(3.0),
                        emphasis.1,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
            if let Some(range) = selection.selection.borrow().wash_range(&key) {
                for rect in geometry.range_rects(&range, 0.0, 0.0) {
                    window.paint_quad(quad(
                        rect,
                        px(0.0),
                        selection_wash,
                        px(0.0),
                        gpui::transparent_black(),
                        BorderStyle::default(),
                    ));
                }
            }
            let keyboard_link_index = link_focus
                .borrow()
                .as_ref()
                .filter(|focus| focus.is_focused(window) && window.last_input_was_keyboard())
                .map(|_| {
                    active_link
                        .as_ref()
                        .and_then(|active| active.get())
                        .filter(|index| *index < links.len())
                        .unwrap_or(0)
                });
            let active_index = keyboard_link_index
                .or_else(|| active_link.as_ref().and_then(|active| active.get()));
            if let Some(index) = active_index
                && let Some((range, _)) = links.get(index)
            {
                for rect in geometry.range_rects(range, 1.0, 0.0) {
                    window.paint_quad(quad(
                        rect,
                        px(2.0),
                        gpui::transparent_black(),
                        px(1.0),
                        link_focus_color,
                        BorderStyle::default(),
                    ));
                }
            }
            // Paint order is document order, so simply appending here
            // rebuilds the frame's selection continuity.
            selection.registry.borrow_mut().push(RegisteredText {
                key: key.clone(),
                text: text.clone(),
                separator,
                geometry: geometry.clone(),
            });
        }
    })
    .absolute()
    .top_0()
    .left_0()
    .size_full()
    .into_any_element();

    if let Some(links) = links_rc {
        return LinkableTextElement {
            id: SharedString::from(format!("links-{}-{}", key.row, key.index)),
            styled,
            underlay,
            geometry: aligned,
            links,
            active_link: flat.active_link.clone().unwrap_or_default(),
            link_handler,
            selection,
            cell_padding,
            link_focus,
        }
        .into_any_element();
    }

    let mut wrapper = div().relative().w_full().min_w_0();
    if let Some((pad_x, pad_y)) = cell_padding {
        wrapper = wrapper
            .flex_auto()
            .flex()
            .flex_col()
            .px(px(pad_x))
            .py(px(pad_y));
    }
    wrapper
        .cursor(CursorStyle::IBeam)
        .child(underlay)
        .child(styled)
        .into_any_element()
}

fn text_element(flat: &Rc<FlatText>, key: TextKey, ctx: &Ctx) -> AnyElement {
    text_element_with_padding(flat, key, ctx, None)
}

fn text_element_with_padding(
    flat: &Rc<FlatText>,
    key: TextKey,
    ctx: &Ctx,
    cell_padding: Option<(f32, f32)>,
) -> AnyElement {
    if ctx.math_enabled && flat.math.is_some() {
        return math_text::element(flat.clone(), key, ctx, cell_padding);
    }
    let runs = match ctx
        .cache
        .filter(|view| ctx.animate_streaming && view.streaming.get())
    {
        Some(view) => {
            let spans = view
                .veil
                .borrow_mut()
                .advance(key.index, flat.text.as_ref(), ctx.now);
            apply_veil(flat.runs.clone(), &spans)
        }
        None => flat.runs.clone(),
    };
    let anchors = ctx
        .anchors
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|anchor| {
            anchor.index == key.index
                && !anchor.range.is_empty()
                && anchor.range.end <= flat.text.len()
                && flat.text.is_char_boundary(anchor.range.start)
                && flat.text.is_char_boundary(anchor.range.end)
        })
        .collect::<Vec<_>>();
    let anchored = (!anchors.is_empty()).then(|| {
        // Anchors join the element's links so click, Tab and Enter reuse the
        // link path. Only the rare anchored element pays for this copy.
        let mut links = flat.links.to_vec();
        links.extend(
            anchors
                .iter()
                .map(|anchor| (anchor.range.clone(), anchor.target.to_string())),
        );
        links.sort_by_key(|(range, _)| range.start);
        FlatText {
            text: flat.text.clone(),
            runs: flat.runs.clone(),
            links: Rc::from(links),
            code_ranges: flat.code_ranges.clone(),
            math: flat.math.clone(),
            active_link: Some(flat.active_link.clone().unwrap_or_default()),
        }
    });
    let dashed = anchors
        .iter()
        .map(|anchor| anchor.range.clone())
        .collect::<Vec<_>>();
    text_element_with_selection(
        anchored.as_ref().unwrap_or(flat),
        runs,
        ctx.code_family.clone(),
        key,
        ctx.selection.clone(),
        ctx.search.clone(),
        ctx.link_handler.clone(),
        ctx.palette.code_wash,
        ctx.palette.selection,
        ctx.palette.search_match,
        ctx.palette.active_search_match,
        ctx.palette.accent,
        ctx.take_separator(),
        dashed,
        ctx.palette.accent,
        (Rc::from([]), gpui::transparent_black()),
        cell_padding,
    )
}

/// A 1px dashed rule along the bottom of one wrapped row of an anchor.
fn paint_dashed_underline(window: &mut Window, rect: Bounds<Pixels>, color: Hsla) {
    const DASH: f32 = 3.0;
    const GAP: f32 = 2.0;
    let y = rect.bottom() - px(1.0);
    let end = rect.right();
    let mut x = rect.left();
    while x < end {
        let width = (end - x).min(px(DASH));
        window.paint_quad(gpui::fill(
            Bounds::new(point(x, y), size(width, px(1.0))),
            color,
        ));
        x += px(DASH + GAP);
    }
}

/// A selectable styled line outside the markdown block renderer.
///
/// Diff viewers and other virtualized code surfaces can share the transcript's
/// cross-element selection behavior without manufacturing a markdown tree.
/// The caller supplies a stable key in paint order and decides whether copying
/// across this element should insert a paragraph break or a single newline.
pub fn selectable_flat_text(
    flat: &FlatText,
    key: TextKey,
    selection: TranscriptSelection,
    code_wash: Hsla,
    selection_wash: Hsla,
    block_break: bool,
) -> AnyElement {
    selectable_flat_text_with_highlights(
        flat,
        key,
        selection,
        code_wash,
        selection_wash,
        &[],
        gpui::transparent_black(),
        block_break,
    )
}

/// Like [`selectable_flat_text`], painting rounded emphasis pills behind the
/// given byte ranges underneath the selection wash and glyphs.
#[allow(clippy::too_many_arguments)]
pub fn selectable_flat_text_with_highlights(
    flat: &FlatText,
    key: TextKey,
    selection: TranscriptSelection,
    code_wash: Hsla,
    selection_wash: Hsla,
    emphasis_ranges: &[Range<usize>],
    emphasis_color: Hsla,
    block_break: bool,
) -> AnyElement {
    text_element_with_selection(
        flat,
        flat.runs.clone(),
        MONO_FAMILY.into(),
        key,
        selection,
        None,
        None,
        code_wash,
        selection_wash,
        gpui::transparent_black(),
        gpui::transparent_black(),
        selection_wash,
        SpanBreak::from_block_break(block_break),
        Vec::new(),
        gpui::transparent_black(),
        (Rc::from(emphasis_ranges), emphasis_color),
        None,
    )
}

/// A selectable plain-text element: user messages, tool output, anything that
/// is not markdown but still takes part in transcript-wide selection.
pub fn plain_text(
    text: impl Into<SharedString>,
    family: &'static str,
    weight: FontWeight,
    color: Hsla,
    ctx: &Ctx,
) -> AnyElement {
    let key = ctx.next_key();
    let flat = ctx.flat(key.index, || flatten_plain(text, family, weight, color));
    text_element(&flat, key, ctx)
}

/// A flat string lexer-painted for one language, for surfaces that show code
/// outside a fenced block — a shell command, shown as it would run.
pub fn flatten_tinted(
    text: impl Into<SharedString>,
    lang: Option<Lang>,
    family: &'static str,
    weight: FontWeight,
    color: Hsla,
    palette: &Palette,
) -> FlatText {
    let text: SharedString = text.into();
    let mut run_font = font(family);
    run_font.weight = weight;
    FlatText {
        runs: code_runs(&text, lang, &run_font, color, palette),
        text,
        links: Rc::from([]),
        code_ranges: Rc::from([]),
        math: None,
        active_link: None,
    }
}

/// The selectable twin of [`flatten_tinted`]. Paint only differs; the runs tile
/// the same string in the same font, so highlighting never reflows the row.
pub fn tinted_text(
    text: impl Into<SharedString>,
    lang: Option<Lang>,
    family: &'static str,
    weight: FontWeight,
    color: Hsla,
    ctx: &Ctx,
) -> AnyElement {
    let key = ctx.next_key();
    let palette = ctx.palette;
    let flat = ctx.flat(key.index, || {
        flatten_tinted(text, lang, family, weight, color, palette)
    });
    text_element(&flat, key, ctx)
}

/// A zero-size canvas that clears the frame's registry. Paint it *before* any
/// transcript text so the registry holds exactly this frame's visible elements.
pub fn frame_reset(selection: TranscriptSelection) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, _, _| selection.registry.borrow_mut().clear(),
    )
    .absolute()
    .w(px(0.0))
    .h(px(0.0))
}

// ── Selection geometry and input ───────────────────────────────────────────

fn aligned_row_origin_x(bounds: &Bounds<Pixels>, align: TextAlign, row_width: Pixels) -> Pixels {
    match align {
        TextAlign::Left => bounds.left(),
        TextAlign::Center => bounds.left() + (bounds.size.width - row_width) / 2.0,
        TextAlign::Right => bounds.left() + bounds.size.width - row_width,
    }
}

/// Wash boxes for one byte range: one box per visual row the range covers, in
/// window coordinates, from the laid-out text's own geometry. `pad_x` overhangs
/// horizontally (inline code) and `inset_y` shrinks vertically; a selection
/// wash passes zero for both so its boxes tile seamlessly across wrapped rows.
pub fn range_rects(
    layout: &TextLayout,
    range: &Range<usize>,
    pad_x: f32,
    inset_y: f32,
) -> Vec<Bounds<Pixels>> {
    range_rects_aligned(layout, TextAlign::Left, range, pad_x, inset_y)
}

fn range_rects_aligned(
    layout: &TextLayout,
    align: TextAlign,
    range: &Range<usize>,
    pad_x: f32,
    inset_y: f32,
) -> Vec<Bounds<Pixels>> {
    let mut rects = Vec::new();
    if range.is_empty() || layout_missing(layout) {
        return rects;
    }

    let bounds = layout.bounds();
    let line_height = layout.line_height();
    let mut row_top = bounds.top();
    let mut line_start = 0;

    // A soft-wrap boundary belongs to both adjacent rows, but GPUI's generic
    // `position_for_index` gives it the preceding row's caret affinity. Walking
    // with that API therefore has to jump beyond the boundary to make progress,
    // dropping the first glyph of every continuation row. Use the shaped wrap
    // boundaries directly, as Zed's Markdown renderer does, so adjacent visual
    // rows share the exact same byte boundary without a gap.
    for line in layout.line_layouts() {
        let line_end = line_start + line.len();
        let unwrapped = &line.unwrapped_layout;
        let row_ends = line
            .wrap_boundaries()
            .iter()
            .map(|boundary| {
                let glyph = &unwrapped.runs[boundary.run_ix].glyphs[boundary.glyph_ix];
                (line_start + glyph.index, glyph.position.x)
            })
            .chain([(line_end, unwrapped.width)]);
        let mut row_start = line_start;
        let mut row_start_x = Pixels::ZERO;

        for (row_end, row_end_x) in row_ends {
            let selected_start = range.start.max(row_start);
            let selected_end = range.end.min(row_end);
            if selected_start < selected_end {
                let row_origin_x = aligned_row_origin_x(&bounds, align, row_end_x - row_start_x);
                let x_for_index =
                    |index| row_origin_x + unwrapped.x_for_index(index - line_start) - row_start_x;
                let start_x = x_for_index(selected_start);
                let end_x = x_for_index(selected_end);
                if end_x > start_x {
                    rects.push(Bounds::new(
                        point(start_x - px(pad_x), row_top + px(inset_y)),
                        size(
                            end_x - start_x + px(2.0 * pad_x),
                            line_height - px(2.0 * inset_y),
                        ),
                    ));
                }
            }

            row_start = row_end;
            row_start_x = row_end_x;
            row_top += line_height;
        }

        // `TextLayout` separates hard lines with one newline byte, which has
        // no glyph box of its own.
        line_start = line_end + 1;
        if line_start > range.end {
            break;
        }
    }
    rects
}

/// Painted glyph boxes for a byte range in a registered text element.
/// Find-in-page uses this after a virtualized row mounts to reveal the exact
/// wrapped line rather than stopping at the top of a long message.
pub fn text_range_bounds(layout: &TextGeometry, range: &Range<usize>) -> Vec<Bounds<Pixels>> {
    layout.range_rects(range, 0.0, 0.0)
}

/// `TextLayout::bounds` panics before prepaint has run. A row that was spliced
/// this frame can reach paint with a fresh layout, so probe first.
fn layout_missing(layout: &TextLayout) -> bool {
    layout.line_layouts().is_empty()
}

fn point_to_bounds_distance(bounds: Bounds<Pixels>, position: Point<Pixels>) -> (f32, f32) {
    let dy = if position.y < bounds.top() {
        f32::from(bounds.top() - position.y)
    } else if position.y > bounds.bottom() {
        f32::from(position.y - bounds.bottom())
    } else {
        0.0
    };
    let dx = if position.x < bounds.left() {
        f32::from(bounds.left() - position.x)
    } else if position.x > bounds.right() {
        f32::from(position.x - bounds.right())
    } else {
        0.0
    };
    (dy, dx)
}

/// The registry entry containing `position`, else the nearest by 2D distance
/// `(dy, dx)` so a drag through a gutter or across table columns tracks the
/// column under the pointer.
fn registry_point(
    registry: &SelectionRegistry<TextGeometry, SharedString>,
    position: Point<Pixels>,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, (f32, f32))> = None;
    for (index, entry) in registry.entries().iter().enumerate() {
        if entry.geometry.is_missing() {
            continue;
        }
        let Some(bounds) = entry.geometry.visible_hit_bounds() else {
            continue;
        };
        if bounds.contains(&position) {
            return Some((index, entry.geometry.caret_index_for_position(position)));
        }
        let distance = point_to_bounds_distance(bounds, position);
        if best.is_none_or(|(_, best)| distance < best) {
            best = Some((index, distance));
        }
    }
    let (index, _) = best?;
    let offset = registry.entries()[index]
        .geometry
        .caret_index_for_position(position);
    Some((index, offset))
}

/// Scrollable container attached to a markdown selection surface so dragging
/// past its top or bottom edge scrolls the surface and extends the selection.
#[derive(Clone)]
pub enum SelectionScroll {
    List(gpui::ListState),
    Handle(gpui::ScrollHandle),
}

impl raku_ui::ui::scrollbar::Scrollable for SelectionScroll {
    fn viewport_bounds(&self) -> Bounds<Pixels> {
        match self {
            Self::List(list) => list.viewport_bounds(),
            Self::Handle(handle) => handle.bounds(),
        }
    }

    fn viewport_height(&self) -> Pixels {
        match self {
            Self::List(list) => raku_ui::ui::scrollbar::Scrollable::viewport_height(list),
            Self::Handle(handle) => raku_ui::ui::scrollbar::Scrollable::viewport_height(handle),
        }
    }

    fn max_offset(&self) -> Pixels {
        match self {
            Self::List(list) => raku_ui::ui::scrollbar::Scrollable::max_offset(list),
            Self::Handle(handle) => raku_ui::ui::scrollbar::Scrollable::max_offset(handle),
        }
    }

    fn scrolled(&self) -> Pixels {
        match self {
            Self::List(list) => raku_ui::ui::scrollbar::Scrollable::scrolled(list),
            Self::Handle(handle) => raku_ui::ui::scrollbar::Scrollable::scrolled(handle),
        }
    }

    fn scroll_to(&self, offset: Pixels) {
        match self {
            Self::List(list) => raku_ui::ui::scrollbar::Scrollable::scroll_to(list, offset),
            Self::Handle(handle) => raku_ui::ui::scrollbar::Scrollable::scroll_to(handle, offset),
        }
    }
}

fn drag_autoscroll_delta(viewport: Bounds<Pixels>, pointer: Point<Pixels>) -> f32 {
    const EDGE_ZONE: f32 = 24.0;
    const MIN_STEP: f32 = 2.0;
    const MAX_STEP: f32 = 26.0;
    if viewport.size.height <= Pixels::ZERO {
        return 0.0;
    }
    let top_edge = f32::from(viewport.top()) + EDGE_ZONE;
    let bottom_edge = f32::from(viewport.bottom()) - EDGE_ZONE;
    let y = f32::from(pointer.y);
    if y < top_edge {
        let depth = (top_edge - y).clamp(0.0, 120.0);
        -(MIN_STEP + (MAX_STEP - MIN_STEP) * (depth / 120.0))
    } else if y > bottom_edge {
        let depth = (y - bottom_edge).clamp(0.0, 120.0);
        MIN_STEP + (MAX_STEP - MIN_STEP) * (depth / 120.0)
    } else {
        0.0
    }
}

fn can_autoscroll(scroll: &SelectionScroll, delta: f32) -> bool {
    use raku_ui::ui::scrollbar::Scrollable;
    if delta < 0.0 {
        scroll.scrolled() > px(0.5)
    } else if delta > 0.0 {
        scroll.scrolled() + px(0.5) < scroll.max_offset()
    } else {
        false
    }
}

/// Install the frame's selection mouse listeners.
///
/// These live once per frame at the transcript root rather than once per
/// painted text element: the registry already holds every element's geometry,
/// so three closures replace three-per-element and a mouse move costs one
/// registry scan instead of one dispatch per visible paragraph.
pub fn install_selection_input(window: &mut Window, state: &TranscriptSelection) {
    install_selection_input_with_scroll(window, state, None, None);
}

/// Variant of [`install_selection_input`] that moves window focus to `focus`
/// whenever a left press starts or extends selection on registered text.
pub fn install_selection_input_with_focus(
    window: &mut Window,
    state: &TranscriptSelection,
    focus: Option<FocusHandle>,
) {
    install_selection_input_with_scroll(window, state, focus, None);
}

/// Variant of [`install_selection_input_with_focus`] that also drives
/// edge-based autoscroll on `scroll` while dragging a selection.
pub fn install_selection_input_with_scroll(
    window: &mut Window,
    state: &TranscriptSelection,
    focus: Option<FocusHandle>,
    scroll: Option<SelectionScroll>,
) {
    use raku_ui::ui::scrollbar::Scrollable;

    if state.selection.borrow().is_dragging()
        && let Some((px_x, px_y)) = state.drag_pointer.get()
        && let Some(scroll) = &scroll
    {
        let pointer = point(px(px_x), px(px_y));
        let delta = drag_autoscroll_delta(scroll.viewport_bounds(), pointer);
        if can_autoscroll(scroll, delta) {
            let max_offset = scroll.max_offset();
            scroll.scroll_to((scroll.scrolled() + px(delta)).clamp(Pixels::ZERO, max_offset));
            let registry = state.registry.borrow();
            if let Some(head) = registry_point(&registry, pointer) {
                state.selection.borrow_mut().extend_to(&registry, head);
            }
            drop(registry);
            let view = window.current_view();
            window.on_next_frame(move |_, cx| cx.notify(view));
        }
    }

    window.on_mouse_event({
        let state = state.clone();
        move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            let registry = state.registry.borrow();
            let hit = registry.entries().iter().enumerate().find(|(_, entry)| {
                !entry.geometry.is_missing()
                    && entry
                        .geometry
                        .visible_hit_bounds()
                        .is_some_and(|bounds| bounds.contains(&event.position))
            });
            let mut selection = state.selection.borrow_mut();
            if event.modifiers.shift && !selection.is_empty() {
                let shift_head = hit
                    .as_ref()
                    .map(|(index, entry)| {
                        (
                            *index,
                            entry.geometry.caret_index_for_position(event.position),
                        )
                    })
                    .or_else(|| {
                        let candidate = registry_point(&registry, event.position)?;
                        let bounds = registry.entries()[candidate.0]
                            .geometry
                            .visible_hit_bounds()?;
                        let (dy, dx) = point_to_bounds_distance(bounds, event.position);
                        (dy <= 16.0 && dx <= 24.0).then_some(candidate)
                    });
                if let Some(head) = shift_head
                    && selection.start_shift_extend(&registry, head)
                {
                    state.drag_pointer.set(Some((
                        f32::from(event.position.x),
                        f32::from(event.position.y),
                    )));
                    if let Some(focus) = &focus {
                        window.focus(focus, cx);
                    }
                    drop(selection);
                    drop(registry);
                    window.refresh();
                    return;
                }
            }
            match hit {
                Some((_, entry)) => {
                    state.drag_pointer.set(Some((
                        f32::from(event.position.x),
                        f32::from(event.position.y),
                    )));
                    if let Some(focus) = &focus {
                        window.focus(focus, cx);
                    }
                    match event.click_count {
                        2 => match entry.geometry.char_index_for_position(event.position) {
                            Ok(offset) => selection.begin_with_granularity(
                                entry.key.clone(),
                                entry.text.clone(),
                                word_range(&entry.text, offset),
                                SelectionGranularity::Word,
                            ),
                            Err(offset) => selection.begin(entry.key.clone(), offset),
                        },
                        3 => {
                            let offset = entry.geometry.caret_index_for_position(event.position);
                            selection.begin_with_granularity(
                                entry.key.clone(),
                                entry.text.clone(),
                                line_range(&entry.text, offset),
                                SelectionGranularity::Line,
                            );
                        }
                        count if count >= 4 => {
                            selection.begin_with_granularity(
                                entry.key.clone(),
                                entry.text.clone(),
                                0..entry.text.len(),
                                SelectionGranularity::Line,
                            );
                        }
                        _ => {
                            let offset = entry.geometry.caret_index_for_position(event.position);
                            selection.begin(entry.key.clone(), offset);
                        }
                    }
                    drop(selection);
                    drop(registry);
                    window.refresh();
                }
                None => {
                    state.drag_pointer.set(None);
                    let had_selection = !selection.is_empty();
                    selection.clear();
                    drop(selection);
                    drop(registry);
                    if had_selection {
                        window.refresh();
                    }
                }
            }
        }
    });

    window.on_mouse_event({
        let state = state.clone();
        let scroll = scroll.clone();
        move |event: &MouseMoveEvent, phase, window, _| {
            if phase != DispatchPhase::Bubble || !event.dragging() {
                return;
            }
            if !state.selection.borrow().is_dragging() {
                return;
            }
            state.drag_pointer.set(Some((
                f32::from(event.position.x),
                f32::from(event.position.y),
            )));
            let registry = state.registry.borrow();
            let changed = registry_point(&registry, event.position)
                .is_some_and(|head| state.selection.borrow_mut().extend_to(&registry, head));
            drop(registry);
            let should_scroll = scroll.as_ref().is_some_and(|scroll| {
                let delta = drag_autoscroll_delta(scroll.viewport_bounds(), event.position);
                can_autoscroll(scroll, delta)
            });
            if should_scroll || changed {
                window.refresh();
            }
        }
    });

    window.on_mouse_event({
        let state = state.clone();
        move |_: &MouseUpEvent, phase, _, _| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            state.drag_pointer.set(None);
            let key = state.selection.borrow().anchor().cloned();
            if let Some(key) = key {
                state.selection.borrow_mut().end_drag(&key);
            }
        }
    });
}

fn clamp_char_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn clamp_char_boundary_up(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while offset < text.len() && !text.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

fn build_look_up_range(
    text: &str,
    geometry: &TextGeometry,
    raw_range: Range<usize>,
) -> Option<(LookUpRequest, String)> {
    const MAX_SLICE_BYTES: usize = 512;
    let start = clamp_char_boundary(text, raw_range.start);
    let mut end = clamp_char_boundary(text, raw_range.end);
    if start >= end || text[start..end].trim().is_empty() {
        return None;
    }
    if end - start > MAX_SLICE_BYTES {
        end = clamp_char_boundary(text, start + MAX_SLICE_BYTES);
        if start >= end {
            return None;
        }
    }
    let preview = text[start..end].to_owned();
    let line = line_range(text, start);
    let (slice_start, slice_end) = if end <= line.end {
        let s = clamp_char_boundary(
            text,
            start.saturating_sub(MAX_SLICE_BYTES / 2).max(line.start),
        );
        let e = clamp_char_boundary_up(text, end.saturating_add(MAX_SLICE_BYTES / 2).min(line.end));
        (s.min(start), e.max(end))
    } else {
        (start, end)
    };
    let slice_text = text[slice_start..slice_end].to_owned();
    let target_start = utf8_offset_to_utf16(&slice_text, start - slice_start);
    let target_end = utf8_offset_to_utf16(&slice_text, end - slice_start);
    let font_size = geometry
        .baseline_origin_for_index(start)
        .map_or(14.0, |(_, size)| size);
    let geometry_clone = geometry.clone();
    let slice_clone = slice_text.clone();
    let baseline_origin = Rc::new(move |adjusted_utf16: Range<usize>| {
        let local_byte = utf16_offset_to_utf8(&slice_clone, adjusted_utf16.start);
        let full_byte = (slice_start + local_byte).min(slice_end);
        geometry_clone
            .baseline_origin_for_index(full_byte)
            .map_or_else(|| geometry_clone.bounds().origin, |(pt, _)| pt)
    });
    Some((
        LookUpRequest {
            text: slice_text,
            target_utf16: target_start..target_end,
            font_size,
            font_family: Some(geometry.font_family_at(start).to_owned()),
            baseline_origin,
        },
        preview,
    ))
}

/// Resolve a macOS Look Up request + preview word/phrase under `position` in a
/// markdown or plain-text selection surface.
pub fn look_up_at(
    selection: &TranscriptSelection,
    position: Point<Pixels>,
) -> Option<(LookUpRequest, String)> {
    const CONTEXT_RADIUS_BYTES: usize = 256;
    let registry = selection.registry.borrow();
    let (entry, offset) = registry.entries().iter().rev().find_map(|entry| {
        if entry.geometry.is_missing() {
            return None;
        }
        let bounds = entry.geometry.visible_text_bounds()?;
        if !bounds.contains(&position) {
            return None;
        }
        let offset = entry.geometry.char_index_for_position(position).ok()?;
        Some((entry, offset))
    })?;

    if let Some(sel_range) = selection.selection.borrow().wash_range(&entry.key)
        && sel_range.start <= offset
        && offset < sel_range.end
    {
        return build_look_up_range(&entry.text, &entry.geometry, sel_range);
    }

    let word = word_range(&entry.text, offset);
    if word.is_empty() || entry.text[word.clone()].trim().is_empty() {
        return None;
    }
    let line = line_range(&entry.text, offset);
    let slice_start = clamp_char_boundary(
        &entry.text,
        offset.saturating_sub(CONTEXT_RADIUS_BYTES).max(line.start),
    )
    .min(word.start);
    let slice_end = clamp_char_boundary_up(
        &entry.text,
        offset.saturating_add(CONTEXT_RADIUS_BYTES).min(line.end),
    )
    .max(word.end);
    let slice_text = entry.text[slice_start..slice_end].to_owned();
    let utf16_pos = utf8_offset_to_utf16(&slice_text, offset - slice_start);
    let font_size = entry
        .geometry
        .baseline_origin_for_index(offset)
        .map_or(14.0, |(_, size)| size);
    let geometry_clone = entry.geometry.clone();
    let slice_clone = slice_text.clone();
    let baseline_origin = Rc::new(move |adjusted_utf16: Range<usize>| {
        let local_byte = utf16_offset_to_utf8(&slice_clone, adjusted_utf16.start);
        let full_byte = (slice_start + local_byte).min(slice_end);
        geometry_clone
            .baseline_origin_for_index(full_byte)
            .map_or_else(|| geometry_clone.bounds().origin, |(pt, _)| pt)
    });
    Some((
        LookUpRequest {
            text: slice_text,
            target_utf16: utf16_pos..utf16_pos,
            font_size,
            font_family: Some(entry.geometry.font_family_at(offset).to_owned()),
            baseline_origin,
        },
        entry.text[word].to_owned(),
    ))
}

/// Resolve a macOS Look Up request + preview string for the current active
/// selection in `selection`, anchored to its first visible span.
pub fn look_up_selection(selection: &TranscriptSelection) -> Option<(LookUpRequest, String)> {
    const MAX_SELECTION_BYTES: usize = 512;
    let sel = selection.selection.borrow();
    if sel.is_empty() {
        return None;
    }
    let registry = selection.registry.borrow();
    let non_empty_spans = sel
        .spans()
        .iter()
        .filter(|span| !span.range.is_empty())
        .collect::<Vec<_>>();
    let first_visible = non_empty_spans.iter().find_map(|span| {
        let ix = registry.position(&span.key)?;
        let entry = &registry.entries()[ix];
        if entry.geometry.is_missing() {
            return None;
        }
        entry.geometry.visible_text_bounds()?;
        Some((span, entry))
    })?;
    if non_empty_spans.len() == 1 {
        let (span, entry) = first_visible;
        return build_look_up_range(&entry.text, &entry.geometry, span.range.clone());
    }
    let full = sel.selected_text()?;
    if full.trim().is_empty() {
        return None;
    }
    let end = clamp_char_boundary(&full, MAX_SELECTION_BYTES);
    let preview = full[..end].to_owned();
    let target_end = utf8_offset_to_utf16(&preview, preview.len());
    let (span, entry) = first_visible;
    let span_start = clamp_char_boundary(&entry.text, span.range.start);
    let span_end = clamp_char_boundary(&entry.text, span.range.end);
    let font_size = entry
        .geometry
        .baseline_origin_for_index(span_start)
        .map_or(14.0, |(_, size)| size);
    let geometry_clone = entry.geometry.clone();
    let preview_clone = preview.clone();
    let baseline_origin = Rc::new(move |adjusted_utf16: Range<usize>| {
        let local_byte = utf16_offset_to_utf8(&preview_clone, adjusted_utf16.start);
        let full_byte = (span_start + local_byte).min(span_end);
        geometry_clone
            .baseline_origin_for_index(full_byte)
            .map_or_else(|| geometry_clone.bounds().origin, |(pt, _)| pt)
    });
    Some((
        LookUpRequest {
            text: preview.clone(),
            target_utf16: 0..target_end,
            font_size,
            font_family: Some(entry.geometry.font_family_at(span_start).to_owned()),
            baseline_origin,
        },
        preview,
    ))
}

/// Return the link URL under `position` in a rendered markdown surface, if any.
pub fn link_at(selection: &TranscriptSelection, position: Point<Pixels>) -> Option<String> {
    let registry = selection.registry.borrow();
    registry.entries().iter().rev().find_map(|entry| {
        if entry.geometry.is_missing() {
            return None;
        }
        let bounds = entry.geometry.visible_text_bounds()?;
        if !bounds.contains(&position) {
            return None;
        }
        let offset = entry.geometry.char_index_for_position(position).ok()?;
        entry.geometry.link_at_offset(offset).map(str::to_owned)
    })
}

// ── Blocks ─────────────────────────────────────────────────────────────────

/// Per-top-level-block ordinal stride: an element's ordinal is
/// `block_index << 16 | position_within_block`. Deriving keys from the
/// block's document index rather than a running document counter means a
/// walk that skips leading blocks ([`markdown_tail`]) hands every rendered
/// block exactly the flatten-cache and veil keys a full walk would, so the
/// two can alternate without thrashing either.
const BLOCK_ORDINAL_STRIDE_BITS: u32 = 16;

fn block_ordinal_base(block_ix: usize) -> usize {
    block_ix << BLOCK_ORDINAL_STRIDE_BITS
}

/// Find every non-empty regex match in the text elements produced by the
/// markdown renderer, in paint order. This deliberately walks the same block
/// shapes and advances the same element ordinals as [`render_block`], keeping
/// off-screen search results aligned with the exact glyph ranges that appear
/// once their virtualized transcript row mounts.
#[cfg(test)]
pub fn markdown_search_matches(
    source: &str,
    regex: &Regex,
    cap: usize,
) -> (Vec<TextSearchMatch>, bool) {
    markdown_prompt_search_matches(source, &[], regex, cap)
}

pub fn markdown_prompt_search_matches(
    source: &str,
    tokens: &[PromptToken],
    regex: &Regex,
    cap: usize,
) -> (Vec<TextSearchMatch>, bool) {
    let tree = super::parser::parse_with_tokens(source, tokens);
    let mut matches = Vec::new();
    for (block_ix, top) in tree.blocks.iter().enumerate() {
        let mut ordinal = block_ordinal_base(block_ix);
        if search_block(&top.block, &mut ordinal, regex, cap, &mut matches) {
            return (matches, true);
        }
    }
    (matches, false)
}

/// Find matches in one non-markdown text element.
pub fn plain_search_matches(
    text: &str,
    ordinal: usize,
    regex: &Regex,
    cap: usize,
) -> (Vec<TextSearchMatch>, bool) {
    let mut matches = Vec::new();
    let limited = search_text(text, ordinal, regex, cap, &mut matches);
    (matches, limited)
}

fn search_block(
    block: &Block,
    ordinal: &mut usize,
    regex: &Regex,
    cap: usize,
    matches: &mut Vec<TextSearchMatch>,
) -> bool {
    match block {
        Block::Paragraph { runs } | Block::Heading { runs, .. } => {
            let text = runs.iter().map(|run| run.text.as_str()).collect::<String>();
            let current = *ordinal;
            *ordinal += 1;
            search_text(&text, current, regex, cap, matches)
        }
        Block::CodeBlock { code, .. } | Block::DisplayMath { latex: code } => {
            let current = *ordinal;
            *ordinal += 1;
            search_text(code, current, regex, cap, matches)
        }
        Block::Image { .. } => {
            // The renderer consumes an ordinal for the image id, but its alt
            // caption is not a selectable/shaped text element and therefore
            // has no glyph geometry for a find highlight.
            *ordinal += 1;
            false
        }
        Block::BlockQuote { children } => children
            .iter()
            .any(|child| search_block(child, ordinal, regex, cap, matches)),
        Block::List { items, .. } => items.iter().any(|item| {
            item.blocks
                .iter()
                .any(|child| search_block(child, ordinal, regex, cap, matches))
        }),
        Block::Table { header, rows, .. } => header
            .iter()
            .chain(rows.iter().flat_map(|row| row.iter()))
            .any(|cell| {
                let text = cell.iter().map(|run| run.text.as_str()).collect::<String>();
                let current = *ordinal;
                *ordinal += 1;
                search_text(&text, current, regex, cap, matches)
            }),
        Block::Rule => false,
    }
}

fn search_text(
    text: &str,
    ordinal: usize,
    regex: &Regex,
    cap: usize,
    matches: &mut Vec<TextSearchMatch>,
) -> bool {
    for found in regex.find_iter(text).filter(|found| !found.is_empty()) {
        if matches.len() >= cap {
            return true;
        }
        matches.push(TextSearchMatch {
            ordinal,
            range: found.range(),
        });
    }
    false
}

/// Render a markdown body. Returns `None` when it has no content.
pub fn markdown<'a>(view: &'a MarkdownView, ctx: &Ctx<'a>) -> Option<AnyElement> {
    markdown_capped(view, ctx, usize::MAX)
}

/// Like [`markdown`], but builds only the trailing `max_blocks` top-level
/// blocks. The live reasoning peek shows a tail-pinned viewport while a
/// thought streams, and building the whole growing document every pulse tick
/// made a long think O(document) per frame; the cap makes it O(window).
pub fn markdown_tail<'a>(
    view: &'a MarkdownView,
    ctx: &Ctx<'a>,
    max_blocks: usize,
) -> Option<AnyElement> {
    markdown_capped(view, ctx, max_blocks.max(1))
}

fn markdown_capped<'a>(
    view: &'a MarkdownView,
    ctx: &Ctx<'a>,
    max_blocks: usize,
) -> Option<AnyElement> {
    let blocks = view.blocks().collect::<Vec<_>>();
    let Some((&last, leading)) = blocks.split_last() else {
        if ctx.animate_streaming && view.streaming.get() {
            let mut veil = view.veil.borrow_mut();
            veil.begin_frame();
            veil.finish_frame();
        }
        return None;
    };

    view.sync_style(ctx);
    view.sync_file_links(ctx.file_links.as_ref());
    let ctx = ctx.with_cache(view);
    if ctx.animate_streaming && view.streaming.get() {
        view.veil.borrow_mut().begin_frame();
    }
    let first = blocks.len().saturating_sub(max_blocks);
    let mut children = Vec::with_capacity(blocks.len() - first);
    for (block_ix, block) in leading.iter().enumerate().skip(first) {
        ctx.next_ordinal.set(block_ordinal_base(block_ix));
        children.push(render_block(block, &ctx));
        debug_assert!(
            ctx.next_ordinal.get() - block_ordinal_base(block_ix) < 1 << BLOCK_ORDINAL_STRIDE_BITS,
            "a single block overflowed its ordinal stride"
        );
    }
    // Everything before the final block is settled, so its flattened elements
    // stay cacheable across appends.
    let last_base = block_ordinal_base(blocks.len() - 1);
    ctx.next_ordinal.set(last_base);
    view.volatile_from
        .set(block_ordinal_base(view.parser.display_tail_start()));
    children.push(render_block(last, &ctx));
    if ctx.animate_streaming && view.streaming.get() {
        // Every element visible on the attach pass has synchronously adopted
        // its baseline. Elements introduced by later appends should now fade.
        view.veil.borrow_mut().finish_frame();
    }

    let element = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(ctx.metrics.block_gap))
        .children(children);
    Some(
        if ctx.math_enabled
            && ctx.wrap_math_menu
            && let Some(menu) = &ctx.math_menu
        {
            context_menu(
                element,
                SharedString::from(format!("math-menu-{}", ctx.row)),
                menu,
                |_| Vec::new(),
            )
        } else {
            element.into_any_element()
        },
    )
}

fn render_block(block: &Block, ctx: &Ctx) -> AnyElement {
    ctx.next_separator.set(SpanBreak::Paragraph);
    match block {
        Block::Paragraph { runs } => {
            let key = ctx.next_key();
            let flat = ctx.flat(key.index, || {
                flatten(
                    runs,
                    ctx.palette,
                    DEFAULT_FONT_WEIGHT,
                    ctx.palette.text,
                    ctx.file_links.as_deref(),
                )
            });
            div()
                .w_full()
                .min_w_0()
                .text_size(px(ctx.metrics.text_size))
                .line_height(px(ctx.metrics.line_height))
                .child(text_element(&flat, key, ctx))
                .into_any_element()
        }
        Block::Heading { level, runs } => {
            let (size, line_height, weight) = heading_metrics(*level, &ctx.metrics);
            let key = ctx.next_key();
            let flat = ctx.flat(key.index, || {
                flatten(
                    runs,
                    ctx.palette,
                    weight,
                    ctx.palette.text,
                    ctx.file_links.as_deref(),
                )
            });
            div()
                .w_full()
                .min_w_0()
                .when(*level <= 2, |element| element.pt(px(4.0)))
                .text_size(px(size))
                .line_height(px(line_height))
                .child(text_element(&flat, key, ctx))
                .into_any_element()
        }
        Block::Image { url, alt } => render_image(url, alt, ctx),
        Block::DisplayMath { latex } => {
            let key = ctx.next_key();
            let flat = ctx.flat(key.index, || {
                let mut flat = flatten_plain(
                    latex.clone(),
                    MONO_FAMILY,
                    DEFAULT_FONT_WEIGHT,
                    ctx.palette.text,
                );
                flat.math = Some(Rc::new(math_text::MathData::new(vec![
                    math_text::MathSpan {
                        range: 0..latex.len(),
                        latex: std::sync::Arc::from(latex.as_str()),
                        display: true,
                    },
                ])));
                flat
            });
            div()
                .w_full()
                .min_w_0()
                .text_size(px(ctx.metrics.text_size))
                .line_height(px(ctx.metrics.line_height))
                .child(text_element(&flat, key, ctx))
                .into_any_element()
        }
        Block::CodeBlock {
            language,
            code,
            runnable,
        } => render_code_block(language.as_deref(), code, *runnable, ctx),
        Block::BlockQuote { children } => {
            let rendered = children
                .iter()
                .map(|child| render_block(child, ctx))
                .collect::<Vec<_>>();
            div()
                .w_full()
                .min_w_0()
                .flex()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(2.0))
                        .flex_none()
                        .rounded_full()
                        .bg(ctx.palette.border),
                )
                .child(
                    div()
                        // flex_auto, not flex_1: a zero flex-basis erases the
                        // content's intrinsic width, collapsing shrink-wrapped
                        // user bubbles to the quote bar.
                        .flex_auto()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(ctx.metrics.block_gap))
                        .children(rendered),
                )
                .into_any_element()
        }
        Block::List {
            ordered_start,
            items,
        } => render_list(*ordered_start, items, ctx),
        Block::Table {
            header,
            rows,
            align,
        } => render_table(header, rows, align, ctx),
        Block::Rule => div()
            .w_full()
            .h(px(1.0))
            .my(px(4.0))
            .bg(ctx.palette.border)
            .into_any_element(),
    }
}

fn render_list(ordered_start: Option<u64>, items: &[ListItem], ctx: &Ctx) -> AnyElement {
    let marker_width = if ordered_start.is_some() {
        22.0
    } else {
        (ctx.metrics.text_size * 1.45).round()
    };
    let rendered = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let marker = match (ordered_start, item.task) {
                (_, Some(checked)) => div()
                    .w(px(marker_width))
                    .flex_none()
                    .flex()
                    .justify_start()
                    .child(checkbox(checked, ctx))
                    .into_any_element(),
                (Some(start), None) => {
                    marker_text(format!("{}.", start + index as u64), marker_width, ctx)
                }
                (None, None) => bullet(marker_width, ctx),
            };
            let blocks = item
                .blocks
                .iter()
                .map(|block| render_block(block, ctx))
                .collect::<Vec<_>>();
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_start()
                .child(marker)
                .child(
                    div()
                        // flex_auto, not flex_1: a zero flex-basis erases the
                        // content's intrinsic width, collapsing shrink-wrapped
                        // user bubbles to the marker column.
                        .flex_auto()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(ctx.metrics.block_gap * 0.6))
                        .children(blocks),
                )
                .into_any_element()
        })
        .collect::<Vec<_>>();

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(ctx.metrics.block_gap * 0.5))
        .children(rendered)
        .into_any_element()
}

/// A list marker. Markers are not selectable: they are generated ornament, not
/// content the user typed, so they stay out of the selection registry.
fn marker_text(label: String, width: f32, ctx: &Ctx) -> AnyElement {
    div()
        .w(px(width))
        .flex_none()
        .text_size(px(ctx.metrics.text_size))
        .line_height(px(ctx.metrics.line_height))
        .text_color(ctx.palette.tertiary)
        .child(SharedString::from(label))
        .into_any_element()
}

/// An unordered-list marker: a solid disc in the body text color, set
/// slightly in from the margin and centred on the first line's x-height, so
/// the list hangs from the prose instead of trailing a faint glyph.
fn bullet(width: f32, ctx: &Ctx) -> AnyElement {
    let em = ctx.metrics.text_size;
    let diameter = ((em * 0.36) * 2.0).round() / 2.0;
    // Half-pixel snapped centre of the x-height band: the line box centre plus
    // the system face's baseline offset (≈ 0.09 em below centre).
    let top = ((ctx.metrics.line_height / 2.0 + em * 0.09 - diameter / 2.0) * 2.0).round() / 2.0;
    div()
        .w(px(width))
        .h(px(ctx.metrics.line_height))
        .flex_none()
        .child(
            div()
                .absolute()
                .left(px((em * 0.3).round()))
                .top(px(top))
                .size(px(diameter))
                .rounded_full()
                .bg(ctx.palette.text),
        )
        .relative()
        .into_any_element()
}

fn checkbox(checked: bool, ctx: &Ctx) -> AnyElement {
    let box_size = (ctx.metrics.text_size * 0.92).round();
    div()
        .size(px(box_size))
        .my(px(((ctx.metrics.line_height - box_size) / 2.0).max(0.0)))
        .flex_none()
        .rounded(px(3.0))
        .border_1()
        .border_color(if checked {
            ctx.palette.accent
        } else {
            ctx.palette.border
        })
        .when(checked, |element| element.bg(ctx.palette.accent))
        .flex()
        .items_center()
        .justify_center()
        .when(checked, |element| {
            element.child(raku_ui::ui::icon(
                "icons/check.svg",
                box_size - 4.0,
                ctx.palette.inset,
            ))
        })
        .into_any_element()
}

/// Let the owning app supply image preview and context-menu interactions.
pub type ImageRenderer = Rc<dyn Fn(SharedString, &str, &str) -> AnyElement>;

/// The owning surface can supply an interactive image. Other surfaces use
/// GPUI's image loader; alt text remains beneath either form as a caption.
fn render_image(url: &str, alt: &str, ctx: &Ctx) -> AnyElement {
    use raku_ui::ui::image::{
        TRANSCRIPT_IMAGE_MAX_HEIGHT, TRANSCRIPT_IMAGE_MAX_WIDTH, fitted_image,
    };

    let key = ctx.next_key();
    let id = SharedString::from(format!("image-{}-{}", key.row, key.index));
    let image = if let Some(renderer) = &ctx.image_renderer {
        renderer(id.clone(), url, alt)
    } else {
        let source: gpui::ImageSource = match decode_data_url(url) {
            Some(decoded) => decoded.into(),
            None => {
                if let Some(path_str) = url.strip_prefix("file://") {
                    url::Url::parse(url)
                        .ok()
                        .and_then(|url| url.to_file_path().ok())
                        .unwrap_or_else(|| std::path::PathBuf::from(path_str))
                        .into()
                } else if url.starts_with('/') {
                    std::path::PathBuf::from(url).into()
                } else {
                    url.to_owned().into()
                }
            }
        };
        fitted_image(
            source,
            gpui::size(
                px(TRANSCRIPT_IMAGE_MAX_WIDTH),
                px(TRANSCRIPT_IMAGE_MAX_HEIGHT),
            ),
            px(6.0),
        )
        .into_any_element()
    };
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .items_start()
        .gap(px(4.0))
        .child(image)
        .when(!alt.trim().is_empty(), |element| {
            element.child(
                div()
                    .text_size(px((ctx.metrics.text_size - 2.0).max(12.5)))
                    .line_height(px(ctx.metrics.line_height - 4.0))
                    .text_color(ctx.palette.ghost)
                    .child(SharedString::from(alt.to_owned())),
            )
        })
        .into_any_element()
}

const CODE_COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(3);

/// Code-block header controls draw at 15px so the copy and run affordances
/// read as buttons rather than decoration; the `*-bold` derivatives keep
/// their stroke near 1.5px at this size.
const CODE_HEADER_ICON_SIZE: f32 = 13.0;
const CODE_HEADER_BUTTON_SIZE: f32 = 22.0;
type CodeCopyFeedback = Rc<RefCell<HashMap<usize, u64>>>;

fn begin_code_copy_feedback(feedback: &CodeCopyFeedback, ordinal: usize) -> u64 {
    let mut feedback = feedback.borrow_mut();
    let generation = feedback
        .get(&ordinal)
        .copied()
        .unwrap_or_default()
        .wrapping_add(1);
    feedback.insert(ordinal, generation);
    generation
}

fn clear_code_copy_feedback(feedback: &CodeCopyFeedback, ordinal: usize, generation: u64) -> bool {
    let mut feedback = feedback.borrow_mut();
    if feedback.get(&ordinal) != Some(&generation) {
        return false;
    }
    feedback.remove(&ordinal);
    true
}

fn show_code_copied(feedback: CodeCopyFeedback, ordinal: usize, cx: &mut gpui::App) {
    let generation = begin_code_copy_feedback(&feedback, ordinal);
    cx.refresh_windows();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(CODE_COPY_FEEDBACK_DURATION)
            .await;
        if clear_code_copy_feedback(&feedback, ordinal, generation) {
            cx.refresh();
        }
    })
    .detach();
}

/// Decode a `data:` image URL. Shared with the transcript's tool-output images.
pub fn decode_data_url(url: &str) -> Option<std::sync::Arc<gpui::Image>> {
    use base64::Engine as _;

    let (header, encoded) = url.split_once(',')?;
    let mime_type = header.strip_prefix("data:")?.split(';').next()?;
    let format = gpui::ImageFormat::from_mime_type(mime_type)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    (!bytes.is_empty()).then(|| std::sync::Arc::new(gpui::Image::from_bytes(format, bytes)))
}

#[derive(IntoElement)]
struct MermaidPreviewButton {
    id: SharedString,
    source: SharedString,
    palette: Palette,
}

impl gpui::RenderOnce for MermaidPreviewButton {
    fn render(self, window: &mut Window, cx: &mut gpui::App) -> impl IntoElement {
        // Keep focus stable across streaming frames and retire it when this
        // virtualized row leaves the element tree.
        let state = window.use_keyed_state(self.id.clone(), cx, |_, cx| {
            cx.focus_handle().tab_index(0).tab_stop(true)
        });
        let focus = state.read(cx).clone();
        let source = self.source;
        let keyboard_source = source.clone();
        div()
            .id(self.id)
            .track_focus(&focus)
            .tab_index(0)
            .size(px(CODE_HEADER_BUTTON_SIZE))
            .flex_none()
            .rounded(px(5.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.focus_outline(self.palette.focus_ring))
            .hover(|style| style.bg(self.palette.overlay))
            .child(raku_ui::ui::icon(
                "icons/eye-bold.svg",
                CODE_HEADER_ICON_SIZE,
                self.palette.code.line_number(),
            ))
            .tooltip(Tooltip::text(tr!("mermaid.preview")))
            .on_click(move |_, window, cx| {
                super::mermaid::open(source.clone(), window, cx);
                cx.stop_propagation();
            })
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    super::mermaid::open(keyboard_source.clone(), window, cx);
                    cx.stop_propagation();
                }
            })
    }
}

fn render_code_block(language: Option<&str>, code: &str, runnable: bool, ctx: &Ctx) -> AnyElement {
    let key = ctx.next_key();
    // Tokenizing is the most expensive flatten in the document, so a settled
    // code block is exactly the case the cache exists for.
    let flat = ctx.flat(key.index, || {
        let lang = language.and_then(highlight::lang_for_tag);
        let mut code_font = font(MONO_FAMILY);
        code_font.weight = DEFAULT_FONT_WEIGHT;
        FlatText {
            text: SharedString::from(code.to_owned()),
            runs: code_runs(
                code,
                lang,
                &code_font,
                ctx.palette.code.foreground(),
                ctx.palette,
            ),
            links: Rc::from([]),
            code_ranges: Rc::from([]),
            math: None,
            active_link: None,
        }
    });
    let label = language
        .filter(|language| !language.is_empty())
        .map(|language| language.to_ascii_lowercase());
    // Reuse the cached shaped string. Settled code blocks render every frame,
    // so cloning the whole source here would turn the copy affordance into a
    // permanent O(code length) render cost; allocate only when it is invoked.
    let copy_content = flat.text.clone();
    let preview_button = super::mermaid::is_mermaid(language).then(|| MermaidPreviewButton {
        id: format!("preview-mermaid-{}-{}", key.row, key.index).into(),
        source: flat.text.clone(),
        palette: *ctx.palette,
    });
    let run_hooks = ctx.code_run.as_ref().filter(|_| runnable);
    let run = run_hooks.and_then(|hooks| hooks.runs.get(&key.index).cloned());
    let run_button = run_hooks.map(|hooks| {
        render_code_run_button(
            &hooks.run,
            run.as_ref().is_some_and(|run| run.running),
            &key,
            flat.text.clone(),
            ctx.palette,
        )
    });
    let keyboard_copy_content = copy_content.clone();
    let copy_feedback = ctx.cache.map(|view| view.copied_code_blocks.clone());
    let copied = copy_feedback
        .as_ref()
        .is_some_and(|feedback| feedback.borrow().contains_key(&key.index));
    let keyboard_copy_feedback = copy_feedback.clone();
    let ordinal = key.index;
    let copy_button = div()
        .id(SharedString::from(format!(
            "copy-code-{}-{}",
            key.row, key.index
        )))
        .tab_index(0)
        .size(px(CODE_HEADER_BUTTON_SIZE))
        .flex_none()
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_default()
        .focus_visible(|style| style.focus_outline(ctx.palette.focus_ring))
        .hover(|style| style.bg(ctx.palette.overlay))
        .child(raku_ui::ui::icon(
            if copied {
                "icons/check-bold.svg"
            } else {
                "icons/copy-bold.svg"
            },
            CODE_HEADER_ICON_SIZE,
            ctx.palette.code.line_number(),
        ))
        .tooltip(Tooltip::text(if copied {
            tr!("common.copied")
        } else {
            tr!("common.copy_code")
        }))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copy_content.to_string()));
            if let Some(feedback) = copy_feedback.clone() {
                show_code_copied(feedback, ordinal, cx);
            }
        })
        .on_key_down(move |event: &KeyDownEvent, _, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                cx.write_to_clipboard(ClipboardItem::new_string(keyboard_copy_content.to_string()));
                if let Some(feedback) = keyboard_copy_feedback.clone() {
                    show_code_copied(feedback, ordinal, cx);
                }
                cx.stop_propagation();
            }
        });

    let block = div()
        .id(SharedString::from(format!(
            "code-block-{}-{}",
            key.row, key.index
        )))
        .tab_group()
        .tab_stop(false)
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .border_1()
        .border_color(ctx.palette.border)
        .overflow_hidden()
        .child(
            div()
                .w_full()
                .h(px(28.0))
                .pl(px(10.0))
                .pr(px(2.0))
                .flex()
                .items_center()
                .bg(ctx.palette.code.active_line())
                .rounded_t(px(7.0))
                .border_b_1()
                .border_color(ctx.palette.border)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .line_height(px(14.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(ctx.palette.code.line_number())
                        .when_some(label, |element, label| {
                            element.child(SharedString::from(label))
                        }),
                )
                .children(preview_button)
                .children(run_button)
                .child(copy_button),
        )
        .child(
            div()
                .id(SharedString::from(format!(
                    "code-{}-{}",
                    key.row, key.index
                )))
                .w_full()
                .min_w_0()
                .px(px(10.0))
                .py(px(8.0))
                .bg(ctx.palette.code.background())
                .rounded_b(px(7.0))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(ctx.metrics.code_text_size))
                        .line_height(px(ctx.metrics.code_line_height))
                        .text_color(ctx.palette.code.foreground())
                        .child(text_element(&flat, key, ctx)),
                ),
        );
    let Some(run) = run else {
        return block.into_any_element();
    };
    // The run's live terminal sits under the untouched block as its own card.
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(block)
        .child(
            div()
                .w_full()
                .min_w_0()
                .rounded(px(8.0))
                .border_1()
                .border_color(ctx.palette.border)
                .overflow_hidden()
                .child(run.terminal),
        )
        .into_any_element()
}

/// Icon-only like Copy; the tooltip names the action. While the command runs
/// it becomes a spinner, and its tooltip says so.
fn render_code_run_button(
    action: &CodeRunAction,
    running: bool,
    key: &TextKey,
    code: SharedString,
    palette: &Palette,
) -> AnyElement {
    let ordinal = key.index;
    let id = SharedString::from(format!("run-code-{}-{}", key.row, key.index));
    let button = div()
        .id(id)
        .tab_index(0)
        .size(px(CODE_HEADER_BUTTON_SIZE))
        .flex_none()
        .rounded(px(5.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_default()
        .focus_visible(|style| style.focus_outline(palette.focus_ring));
    if running {
        return button
            .child(raku_ui::ui::motion::spin_slow(raku_ui::ui::icon(
                "icons/loader-circle-bold.svg",
                CODE_HEADER_ICON_SIZE,
                palette.code.line_number(),
            )))
            .tooltip(Tooltip::text(tr!("code_run.running")))
            .into_any_element();
    }
    let click_action = action.clone();
    let click_code = code.clone();
    let keyboard_action = action.clone();
    button
        .hover(|style| style.bg(palette.overlay))
        .child(raku_ui::ui::icon(
            "icons/play-bold.svg",
            CODE_HEADER_ICON_SIZE,
            palette.code.line_number(),
        ))
        .tooltip(Tooltip::text(tr!("code_run.run_tooltip")))
        .on_click(move |_, window, cx| {
            click_action(ordinal, click_code.clone(), window, cx);
            cx.stop_propagation();
        })
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            if !event.keystroke.modifiers.modified()
                && matches!(event.keystroke.key.as_str(), "enter" | "space")
            {
                keyboard_action(ordinal, code.clone(), window, cx);
                cx.stop_propagation();
            }
        })
        .into_any_element()
}

/// `TextRun`s that tile `code` exactly, colored by the lexer. Every run shares
/// one font, so the shaped width of a line is identical with or without
/// highlighting — the property that makes coloring safe to defer.
fn code_runs(
    code: &str,
    lang: Option<Lang>,
    code_font: &Font,
    plain: Hsla,
    palette: &Palette,
) -> Vec<TextRun> {
    let mut runs: Vec<TextRun> = Vec::new();
    let push = |runs: &mut Vec<TextRun>, len: usize, color: Hsla| {
        if len == 0 {
            return;
        }
        match runs.last_mut() {
            Some(last) if last.color == color => last.len += len,
            _ => runs.push(TextRun {
                len,
                font: code_font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            }),
        }
    };

    let tokenized = lang.map(|lang| highlight::tokenize(lang, code));
    let lines = code.split('\n').collect::<Vec<_>>();
    for (index, line) in lines.iter().enumerate() {
        let tokens = tokenized
            .as_ref()
            .and_then(|lines| lines.get(index))
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut cursor = 0;
        for token in tokens {
            push(&mut runs, token.range.start.saturating_sub(cursor), plain);
            push(&mut runs, token.range.len(), palette.token(token.class));
            cursor = token.range.end;
        }
        push(&mut runs, line.len().saturating_sub(cursor), plain);
        if index + 1 < lines.len() {
            // The '\n' separator must belong to a run or shaping rejects them.
            push(&mut runs, 1, plain);
        }
    }
    runs
}

fn render_table(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    align: &[TableAlign],
    ctx: &Ctx,
) -> AnyElement {
    let columns = header
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return div().into_any_element();
    }
    let widths = column_widths(header, rows, columns);
    let table_text_size = (ctx.metrics.text_size - 0.5).max(12.5);
    let min_width = table_min_width(header, rows, columns, table_text_size);
    let scroll_id = SharedString::from(format!(
        "table-scroll-{}-{}",
        ctx.row,
        ctx.next_ordinal.get()
    ));

    let mut table = div().w_full().min_w(px(min_width)).flex().flex_col();

    let mut first_row = true;
    if !header.is_empty() {
        table = table.child(
            table_row(
                header,
                &widths,
                align,
                ctx,
                FontWeight::SEMIBOLD,
                true,
                first_row,
            )
            .bg(ctx.palette.overlay),
        );
        first_row = false;
    }
    for (index, row) in rows.iter().enumerate() {
        table = table.child(table_row(
            row,
            &widths,
            align,
            ctx,
            DEFAULT_FONT_WEIGHT,
            index + 1 < rows.len(),
            first_row,
        ));
        first_row = false;
    }
    div()
        .w_full()
        .min_w_0()
        .rounded(px(8.0))
        .border_1()
        .border_color(ctx.palette.border)
        .overflow_hidden()
        .child(
            div()
                .id(scroll_id)
                .w_full()
                .min_w_0()
                .overflow_x_scroll()
                // A vertical wheel belongs to the page the table sits in.
                .restrict_scroll_to_axis()
                .child(table),
        )
        .into_any_element()
}

fn table_row(
    cells: &[Vec<InlineRun>],
    widths: &[f32],
    align: &[TableAlign],
    ctx: &Ctx,
    weight: FontWeight,
    divider: bool,
    first_row: bool,
) -> gpui::Div {
    let mut row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_stretch()
        .when(divider, |element| {
            element.border_b_1().border_color(ctx.palette.border)
        });
    for (index, cell) in cells.iter().enumerate() {
        if index > 0 {
            ctx.next_separator.set(SpanBreak::Tab);
        } else if !first_row {
            ctx.next_separator.set(SpanBreak::Line);
        }
        let key = ctx.next_key();
        let flat = ctx.flat(key.index, || {
            flatten(
                cell,
                ctx.palette,
                weight,
                ctx.palette.text,
                ctx.file_links.as_deref(),
            )
        });
        let alignment = align.get(index).copied().unwrap_or_default();
        row = row.child(
            div()
                .w(relative(widths.get(index).copied().unwrap_or(0.0)))
                .min_w_0()
                .flex()
                .flex_col()
                .text_size(px((ctx.metrics.text_size - 0.5).max(12.5)))
                .line_height(px(ctx.metrics.line_height - 2.0))
                .map(|element| match alignment {
                    TableAlign::Left => element,
                    TableAlign::Center => element.text_center(),
                    TableAlign::Right => element.text_right(),
                })
                .child(text_element_with_padding(&flat, key, ctx, Some((9.0, 6.0)))),
        );
    }
    row
}

fn column_content_lengths(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    columns: usize,
) -> Vec<usize> {
    let mut content = vec![0usize; columns];
    let mut note = |index: usize, cell: &Vec<InlineRun>| {
        if let Some(slot) = content.get_mut(index) {
            // A `<br>` splits a cell into lines; its width follows the
            // longest line, not the whole cell.
            let mut length = 0usize;
            let mut line = 0usize;
            for run in cell {
                for character in run.text.chars() {
                    if character == '\n' {
                        length = length.max(line);
                        line = 0;
                    } else {
                        line += 1;
                    }
                }
            }
            let length = length.max(line);
            *slot = (*slot).max(length);
        }
    };
    for (index, cell) in header.iter().enumerate() {
        note(index, cell);
    }
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            note(index, cell);
        }
    }
    content
}

fn table_min_width(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    columns: usize,
    text_size: f32,
) -> f32 {
    column_content_lengths(header, rows, columns)
        .into_iter()
        .map(|longest_line_chars| {
            (longest_line_chars as f32 * (text_size * 0.56) + 22.0).clamp(56.0, 120.0)
        })
        .sum()
}

/// Content-proportional column widths as fractions of the table, floored so a
/// narrow column stays readable.
fn column_widths(
    header: &[Vec<InlineRun>],
    rows: &[Vec<Vec<InlineRun>>],
    columns: usize,
) -> Vec<f32> {
    const MIN_FRACTION_SCALE: f32 = 0.55;

    let content = column_content_lengths(header, rows, columns)
        .into_iter()
        .map(|len| len as f32)
        .collect::<Vec<_>>();

    let even = 1.0 / columns as f32;
    let floor = even * MIN_FRACTION_SCALE;
    if content.iter().sum::<f32>() <= 0.0 {
        return vec![even; columns];
    }

    // Water-fill rather than clamp-then-renormalise: renormalising after a
    // clamp erodes the very floor it just applied. Each pass pins whatever fell
    // under the floor at exactly the floor and shares the remaining budget
    // among the rest, so the fractions still sum to one and every column clears
    // the floor. Terminates in at most `columns` passes.
    let mut widths = vec![even; columns];
    let mut pinned = vec![false; columns];
    loop {
        let free = (0..columns).filter(|index| !pinned[*index]).count();
        if free == 0 {
            break;
        }
        let budget = 1.0 - floor * (columns - free) as f32;
        let free_content = (0..columns)
            .filter(|index| !pinned[*index])
            .map(|index| content[index])
            .sum::<f32>();
        let mut pinned_any = false;
        for index in 0..columns {
            if pinned[index] {
                continue;
            }
            widths[index] = if free_content > 0.0 {
                budget * content[index] / free_content
            } else {
                budget / free as f32
            };
            if widths[index] < floor {
                widths[index] = floor;
                pinned[index] = true;
                pinned_any = true;
            }
        }
        if !pinned_any {
            break;
        }
    }
    widths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser;
    use gpui::TestAppContext;

    fn palette() -> Palette {
        Palette::from_theme(&Theme::dark())
    }

    #[test]
    fn prompt_tokens_keep_their_kind_when_a_file_has_the_same_name() {
        use raku_protocol::composer::{PromptToken, PromptTokenKind};
        let source = "@deploy";
        let files = FileLinks::new(std::path::Path::new("/workspace"), ["deploy"]);
        for kind in [PromptTokenKind::Skill, PromptTokenKind::File] {
            let tree = parser::parse_with_tokens(
                source,
                &[PromptToken {
                    start: 0,
                    end: 7,
                    kind,
                    name: "deploy".into(),
                }],
            );
            let Block::Paragraph { runs } = &tree.blocks[0].block else {
                panic!("paragraph");
            };
            let flat = flatten(
                runs,
                &palette(),
                FontWeight::NORMAL,
                palette().text,
                Some(&files),
            );
            assert_eq!(flat.text.as_ref(), source);
            assert_eq!(flat.links.is_empty(), kind == PromptTokenKind::Skill);
        }
    }

    #[test]
    fn agent_mentions_are_plain_links_to_their_agent() {
        use raku_protocol::composer::{PromptToken, PromptTokenKind};
        let source = "subagent @explore ?";
        let tree = parser::parse_with_tokens(
            source,
            &[PromptToken {
                start: 9,
                end: 17,
                kind: PromptTokenKind::Agent,
                name: "explore".into(),
            }],
        );
        let Block::Paragraph { runs } = &tree.blocks[0].block else {
            panic!("paragraph");
        };
        let palette = palette();
        let flat = flatten(runs, &palette, FontWeight::NORMAL, palette.text, None);
        assert_eq!(flat.text.as_ref(), source);
        assert_eq!(
            &*flat.links,
            &[(9..17, format!("{AGENT_LINK_PREFIX}explore"))]
        );
        // A mention reads in the key colour, without a link underline.
        let mut offset = 0;
        for run in &flat.runs {
            let linked = offset >= 9 && offset < 17;
            assert!(run.underline.is_none());
            assert_eq!(
                run.color,
                if linked { palette.accent } else { palette.text }
            );
            offset += run.len;
        }
    }

    #[gpui::test]
    fn inline_prompt_mentions_keep_source_selection(cx: &mut TestAppContext) {
        use raku_protocol::composer::{PromptToken, PromptTokenKind};

        struct TestWindow {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }
        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let ctx = Ctx::new(
                    "prompt-gap",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(400.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }

        let source = "subagent @explore ?";
        let mut view = MarkdownView::new();
        view.set_prompt(
            source,
            &[PromptToken {
                start: 9,
                end: 17,
                kind: PromptTokenKind::Agent,
                name: "explore".into(),
            }],
        );
        let selection = TranscriptSelection::default();
        let (_view, cx) = cx.add_window_view(|_, _| TestWindow {
            markdown: view,
            selection: selection.clone(),
        });
        cx.run_until_parked();
        let registry = selection.registry.borrow();
        let entry = &registry.entries()[0];
        let label = text_range_bounds(&entry.geometry, &(9..17))[0];
        assert_eq!(entry.text.as_ref(), source);
        assert_eq!(
            entry
                .geometry
                .index_for_position(point(label.left(), label.center().y)),
            Ok(9)
        );
        selection.selection.borrow_mut().begin_with_span(
            entry.key.clone(),
            entry.text.clone(),
            0..source.len(),
        );
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some(source)
        );
    }

    #[test]
    fn invalid_prompt_metadata_is_cached_without_reparsing_each_frame() {
        use raku_protocol::composer::{PromptToken, PromptTokenKind};
        let tokens = [PromptToken {
            start: 1,
            end: 1000,
            kind: PromptTokenKind::Skill,
            name: "deploy".into(),
        }];
        let mut view = MarkdownView::new();
        view.set_prompt("@deploy", &tokens);
        let original = view.flat(0, || {
            flatten_plain("@deploy", SANS_FAMILY, FontWeight::NORMAL, palette().text)
        });
        view.set_prompt("@deploy", &tokens);
        let cached = view.flat(0, || {
            panic!("unchanged metadata must keep the flattened cache")
        });
        assert!(Rc::ptr_eq(&original, &cached));
    }

    #[test]
    fn image_interactions_survive_markdown_caching_and_streaming_updates() {
        let palette = palette();
        let calls = Rc::new(RefCell::new(Vec::new()));
        let rendered = calls.clone();
        let ctx = Ctx::new(
            "image-row",
            &palette,
            Metrics::BODY,
            TranscriptSelection::default(),
        )
        .with_image_renderer(Rc::new(move |id, url, alt| {
            rendered
                .borrow_mut()
                .push((id, url.to_owned(), alt.to_owned()));
            div().w(px(120.0)).h(px(80.0)).into_any_element()
        }));
        let mut view = MarkdownView::new();
        let source = "![Flying cat](file:///tmp/flying%20cat.png)";
        view.set_text(source, true);
        assert!(markdown(&view, &ctx).is_some());
        view.set_text(&format!("{source}\n\nThe image is ready."), false);
        assert!(markdown(&view, &ctx).is_some());
        let calls = calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0], calls[1],
            "settling preserves the image's identity and handlers"
        );
        assert_eq!(calls[0].1, "file:///tmp/flying%20cat.png");
        assert_eq!(calls[0].2, "Flying cat");
    }

    #[test]
    fn math_search_uses_the_same_source_ranges_and_ordinals_as_selection() {
        let source = "before $x^2$ after\n\n$$x^2$$\n\n| Value |\n| --- |\n| $x^2$ |";
        let (matches, limited) = markdown_search_matches(source, &Regex::new(r"x\^2").unwrap(), 20);
        assert!(!limited);
        assert_eq!(
            matches
                .iter()
                .map(|found| (found.ordinal, found.range.clone()))
                .collect::<Vec<_>>(),
            vec![(0, 7..10), (1 << 16, 0..3), ((2 << 16) + 1, 0..3)]
        );
    }

    fn runs_of(source: &str) -> Vec<InlineRun> {
        match &parser::parse(source).blocks[0].block {
            Block::Paragraph { runs } => runs.clone(),
            other => panic!("expected a paragraph, got {other:?}"),
        }
    }

    /// `StyledText::with_runs` panics unless the runs tile the text exactly.
    fn assert_runs_tile(flat: &FlatText) {
        let total = flat.runs.iter().map(|run| run.len).sum::<usize>();
        assert_eq!(
            total,
            flat.text.len(),
            "runs must tile the text exactly: {:?}",
            flat.text
        );
    }

    /// Font family covering a byte offset, for asserting per-span styling.
    fn font_family_at(flat: &FlatText, index: usize) -> SharedString {
        let mut end = 0;
        flat.runs
            .iter()
            .find(|run| {
                end += run.len;
                end > index
            })
            .map(|run| run.font.family.clone())
            .expect("index inside the text")
    }

    #[test]
    fn flattened_runs_tile_the_text_and_carry_styles() {
        let flat = flatten(
            &runs_of("plain **bold** `code` [link](https://example.com) ~~gone~~"),
            &palette(),
            FontWeight::NORMAL,
            palette().text,
            None,
        );
        assert_runs_tile(&flat);
        assert_eq!(flat.text.as_ref(), "plain bold code link gone");
        assert_eq!(flat.links.len(), 1);
        assert_eq!(&flat.text[flat.links[0].0.clone()], "link");
        assert_eq!(flat.links[0].1, "https://example.com");
        assert_eq!(flat.code_ranges.len(), 1);
        assert_eq!(&flat.text[flat.code_ranges[0].clone()], "code");
        assert!(
            flat.runs
                .iter()
                .any(|run| run.strikethrough.is_some() && run.len == 4)
        );
        assert!(flat.runs.iter().any(|run| run.underline.is_some()));
    }

    #[test]
    fn inline_code_uses_the_small_cut_and_default_weight() {
        let code_run = |source: &str, base: FontWeight| {
            let flat = flatten(&runs_of(source), &palette(), base, palette().text, None);
            flat.runs
                .iter()
                .find(|run| run.font.family == INLINE_MONO_FAMILY)
                .cloned()
                .expect("inline code uses the small mono family")
        };

        let regular = code_run("a `code` b", FontWeight::NORMAL);
        assert_eq!(regular.font.weight, DEFAULT_FONT_WEIGHT);
        assert_eq!(regular.font.style, FontStyle::Normal);
        // Bold prose and headings never bolden the code inside them.
        assert_eq!(
            code_run("**`code`**", DEFAULT_FONT_WEIGHT).font.weight,
            DEFAULT_FONT_WEIGHT
        );
        assert_eq!(
            code_run("`code`", FontWeight::BOLD).font.weight,
            DEFAULT_FONT_WEIGHT
        );
        // Italic code resolves the italic face of the same cut.
        assert_eq!(
            code_run("*`code`*", FontWeight::NORMAL).font.style,
            FontStyle::Italic
        );
    }

    #[test]
    fn inline_filenames_link_without_changing_text_or_explicit_links() {
        let source = "Changed **`src/lib/utils.server.ts`**, `articles/new.astro:12`, \
            and `remainingPosts`. [`README.md`](https://example.com/readme) \
            stays explicit; src/lib/utils.server.ts stays prose.";
        let files = FileLinks::new(
            std::path::Path::new("/workspace"),
            [
                "src/lib/utils.server.ts",
                "src/pages/articles/new.astro",
                "README.md",
            ],
        );
        let runs = runs_of(source);
        let plain = flatten(&runs, &palette(), FontWeight::NORMAL, palette().text, None);
        let linked = flatten(
            &runs,
            &palette(),
            FontWeight::NORMAL,
            palette().text,
            Some(&files),
        );
        assert_runs_tile(&linked);
        assert_eq!(linked.text, plain.text);
        // Resolving makes a span a link, so only code that stayed code keeps the
        // chip and the mono face.
        assert_eq!(
            linked
                .code_ranges
                .iter()
                .map(|range| &linked.text[range.clone()])
                .collect::<Vec<_>>(),
            vec!["remainingPosts"]
        );
        // The explicit `[`README.md`](…)] span is already a link unindexed.
        assert_eq!(plain.code_ranges.len(), 3);
        assert_eq!(
            linked
                .links
                .iter()
                .map(|(range, target)| (&linked.text[range.clone()], target.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (
                    "src/lib/utils.server.ts",
                    "file:///workspace/src/lib/utils.server.ts"
                ),
                (
                    "articles/new.astro:12",
                    "file:///workspace/src/pages/articles/new.astro:12"
                ),
                ("README.md", "https://example.com/readme"),
            ]
        );
        let linked_path = linked.text.find("src/lib/utils.server.ts").unwrap();
        assert_eq!(font_family_at(&linked, linked_path).as_ref(), SANS_FAMILY);
        assert_eq!(
            font_family_at(&plain, linked_path).as_ref(),
            INLINE_MONO_FAMILY
        );
    }

    #[test]
    fn file_index_updates_refresh_settled_links_and_reuse_unchanged_flats() {
        let view = MarkdownView::new();
        let runs = runs_of("Open @README.md.");
        let build = |files: Option<&FileLinks>| {
            flatten(&runs, &palette(), FontWeight::NORMAL, palette().text, files)
        };
        let pending = view.flat(0, || build(None));
        assert!(pending.links.is_empty());

        let files = Arc::new(FileLinks::new(
            std::path::Path::new("/workspace"),
            ["README.md"],
        ));
        view.sync_file_links(Some(&files));
        assert_eq!(
            Arc::strong_count(&files),
            1,
            "rows must not retain old indexes"
        );
        let linked = view.flat(0, || build(Some(&files)));
        assert!(!Rc::ptr_eq(&pending, &linked));
        assert_eq!(linked.links[0].1, "file:///workspace/README.md");
        view.sync_file_links(Some(&files));
        assert!(Rc::ptr_eq(
            &linked,
            &view.flat(0, || panic!("unchanged file index must reuse flats"))
        ));

        let other = Arc::new(FileLinks::new(
            std::path::Path::new("/other"),
            ["README.md"],
        ));
        view.sync_file_links(Some(&other));
        let switched = view.flat(0, || build(Some(&other)));
        assert_eq!(switched.links[0].1, "file:///other/README.md");
        view.sync_file_links(None);
        assert!(view.flat(0, || build(None)).links.is_empty());
    }

    #[test]
    fn file_mentions_keep_markdown_styles_and_explicit_link_targets() {
        let source = "review 下 @docs/plan-mode-plan.md 这个方案。\
            **@a.rs** `@b.rs` @missing.rs user@a.rs \
            [@a.rs](https://example.com) $@a.rs$ `cat @a.rs`";
        let files = FileLinks::new(
            std::path::Path::new("/workspace"),
            ["docs/plan-mode-plan.md", "a.rs", "b.rs"],
        );
        let runs = runs_of(source);
        let plain = flatten(&runs, &palette(), FontWeight::NORMAL, palette().text, None);
        let linked = flatten(
            &runs,
            &palette(),
            FontWeight::NORMAL,
            palette().text,
            Some(&files),
        );
        assert_runs_tile(&linked);
        assert_eq!(linked.text, plain.text);
        // `@b.rs` is a link now; `cat @a.rs` is not a path, so it stays code.
        assert_eq!(
            linked
                .code_ranges
                .iter()
                .map(|range| &linked.text[range.clone()])
                .collect::<Vec<_>>(),
            vec!["cat @a.rs"]
        );
        assert_eq!(
            linked
                .links
                .iter()
                .map(|(range, target)| (&linked.text[range.clone()], target.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    "@docs/plan-mode-plan.md",
                    "file:///workspace/docs/plan-mode-plan.md",
                ),
                ("@a.rs", "file:///workspace/a.rs"),
                ("@b.rs", "file:///workspace/b.rs"),
                ("@a.rs", "https://example.com"),
            ],
        );
        // A clickable span renders as a paragraph link, not as code.
        let linked_code = linked.text.find("@b.rs").unwrap();
        assert_eq!(font_family_at(&linked, linked_code).as_ref(), SANS_FAMILY);
        assert_eq!(
            font_family_at(&plain, linked_code).as_ref(),
            INLINE_MONO_FAMILY
        );
    }

    #[gpui::test]
    fn a_wide_table_pans_only_with_a_horizontal_gesture(cx: &mut TestAppContext) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new(
                    "wide-table",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(200.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }
        let mut markdown = MarkdownView::new();
        markdown.set_text(
            "| first column | second column | third column | fourth column |\n\
             | --- | --- | --- | --- |\n\
             | one value | another value | a third value | the last value |\n",
            false,
        );
        let selection = TranscriptSelection::default();
        let (_view, cx) = cx.add_window_view(|_, _| Harness {
            markdown,
            selection: selection.clone(),
        });
        cx.run_until_parked();

        let first_cell = || selection.registry.borrow().entries()[0].geometry.bounds();
        let start = first_cell();
        let mut wheel = |x: f32, y: f32| {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: start.center(),
                delta: gpui::ScrollDelta::Pixels(point(px(x), px(y))),
                touch_phase: gpui::TouchPhase::Started,
                ..Default::default()
            });
            first_cell().left() - start.left()
        };
        assert_eq!(wheel(0.0, -40.0), px(0.0));
        assert_eq!(wheel(-40.0, 0.0), px(-40.0));
    }

    #[gpui::test]
    fn inline_file_links_support_keyboard_clicks_and_text_selection(cx: &mut TestAppContext) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            files: Arc<FileLinks>,
            opened: Rc<RefCell<Vec<String>>>,
        }
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let opened = self.opened.clone();
                let selection = self.selection.clone();
                let ctx = Ctx::new(
                    "file-link-input",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                )
                .with_file_links(Some(self.files.clone()))
                .with_link_handler(Rc::new(move |target, _, _| {
                    opened.borrow_mut().push(target.into())
                }));
                div()
                    .w(px(600.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |_, _, window, _| {
                                install_selection_input(window, &selection);
                            },
                        )
                        .absolute()
                        .w(px(0.0))
                        .h(px(0.0)),
                    )
            }
        }
        for source in [
            "Open `a.rs` then `b.rs`.",
            "Open `a.rs` and $x$ then `b.rs`.",
            "review 下 @a.rs 这个方案，然后 @b.rs。",
            "Open @a.rs and $x$ then @b.rs.",
        ] {
            let mut markdown = MarkdownView::new();
            markdown.set_text(source, false);
            let opened = Rc::new(RefCell::new(Vec::new()));
            let (view, cx) = cx.add_window_view(|_, _| Harness {
                markdown,
                selection: TranscriptSelection::default(),
                files: Arc::new(FileLinks::new(
                    std::path::Path::new("/workspace"),
                    ["a.rs", "b.rs"],
                )),
                opened: opened.clone(),
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.focus_next(cx));
            cx.simulate_keystrokes("enter end space home right enter home enter escape left enter");
            assert_eq!(
                *opened.borrow(),
                ["a.rs", "b.rs", "b.rs", "a.rs", "b.rs"]
                    .map(|file| format!("file:///workspace/{file}")),
                "{source}",
            );

            let bounds = view.read_with(cx, |view, _| {
                let registry = view.selection.registry.borrow();
                let entry = &registry.entries()[0];
                let start = entry.text.find("a.rs").unwrap();
                text_range_bounds(&entry.geometry, &(start..start + 4))[0]
            });
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            assert_eq!(
                opened.borrow().len(),
                6,
                "click should open the filename: {source}"
            );
            assert_eq!(opened.borrow()[5], "file:///workspace/a.rs");

            let start = point(bounds.left() + px(1.0), bounds.center().y);
            let end = point(bounds.right() - px(1.0), bounds.center().y);
            cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::none());
            cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::none());
            assert_eq!(
                opened.borrow().len(),
                6,
                "selecting a filename must not open it: {source}"
            );
            view.read_with(cx, |view, _| {
                assert!(!view.selection.selection.borrow().is_empty())
            });
        }
    }

    #[test]
    fn a_streaming_link_is_styled_but_not_clickable() {
        let flat = flatten(
            &runs_of(&format!("see [docs]({PENDING_LINK_URL})")),
            &palette(),
            FontWeight::NORMAL,
            palette().text,
            None,
        );
        assert_runs_tile(&flat);
        assert!(
            flat.links.is_empty(),
            "the pending sentinel must not register a clickable range"
        );
        assert!(
            flat.runs.iter().any(|run| run.underline.is_some()),
            "but it should still look like a link"
        );
    }

    #[test]
    fn adjacent_code_and_link_runs_merge_into_one_range() {
        let flat = flatten(
            &runs_of("[**a** `b`](https://x) tail"),
            &palette(),
            FontWeight::NORMAL,
            palette().text,
            None,
        );
        assert_runs_tile(&flat);
        assert_eq!(flat.links.len(), 1, "one link, not one per styled run");
        assert_eq!(&flat.text[flat.links[0].0.clone()], "a b");
    }

    #[test]
    fn plain_flatten_tiles_and_handles_empty_text() {
        let flat = flatten_plain("hello", MONO_FAMILY, FontWeight::NORMAL, palette().text);
        assert_runs_tile(&flat);
        assert_eq!(flat.runs.len(), 1);

        let empty = flatten_plain("", SANS_FAMILY, FontWeight::NORMAL, palette().text);
        assert_runs_tile(&empty);
        assert!(empty.runs.is_empty());
    }

    #[test]
    fn code_runs_tile_the_block_including_newlines() {
        let code = "fn main() {\n    let x = 1; // c\n}";
        let mut code_font = font(MONO_FAMILY);
        code_font.weight = FontWeight::NORMAL;
        let runs = code_runs(
            code,
            Some(Lang::Rust),
            &code_font,
            palette().secondary,
            &palette(),
        );
        assert_eq!(
            runs.iter().map(|run| run.len).sum::<usize>(),
            code.len(),
            "code runs must tile the whole block, newlines included"
        );
        assert!(runs.len() > 1, "highlighting should produce several runs");

        // Without a language the block is one plain run of the same length.
        let plain = code_runs(code, None, &code_font, palette().secondary, &palette());
        assert_eq!(plain.iter().map(|run| run.len).sum::<usize>(), code.len());
        assert_eq!(plain.len(), 1);
    }

    #[test]
    fn code_block_rendering_wraps_and_exposes_a_keyboard_copy_control() {
        let source = include_str!("render.rs");
        let start = source
            .find("\nfn render_code_block(")
            .expect("code block renderer");
        let body = &source[start + 1..];
        let end = body
            .find("\nfn code_runs(")
            .expect("code block renderer end");
        let body = &body[..end];

        assert!(body.contains(".whitespace_normal()"));
        assert!(!body.contains(".overflow_x_scroll()"));
        assert!(!body.contains(".whitespace_nowrap()"));
        assert!(body.contains("\"icons/copy-bold.svg\""));
        assert!(body.contains("\"icons/check-bold.svg\""));
        assert!(body.contains("CODE_HEADER_ICON_SIZE"));
        assert!(body.contains("ClipboardItem::new_string"));
        assert!(body.contains("show_code_copied"));
        assert!(body.contains(".tab_index(0)"));
        assert!(body.contains(".on_key_down"));
    }

    #[gpui::test]
    fn mermaid_fence_opens_its_preview_from_the_keyboard_and_preserves_source(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Harness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new(
                    "mermaid-keyboard",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(600.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
            }
        }
        let source = "flowchart LR\n A[Hello] --> B[World]";
        let mut markdown = MarkdownView::new();
        markdown.set_text(&format!("```mermaid\n{source}\n```"), false);
        let (view, cx) = cx.add_window_view(|_, _| Harness {
            markdown,
            selection: TranscriptSelection::default(),
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|_, cx| {
            assert_eq!(
                cx.windows().len(),
                2,
                "Enter on Preview should open the diagram window"
            )
        });
        view.read_with(cx, |view, _| {
            assert!(
                view.markdown
                    .flats
                    .borrow()
                    .values()
                    .any(|flat| flat.text.as_str() == source)
            );
        });
    }

    #[test]
    fn copied_code_feedback_resets_after_three_seconds_and_ignores_stale_timers() {
        assert_eq!(CODE_COPY_FEEDBACK_DURATION, Duration::from_secs(3));

        let feedback = Rc::new(RefCell::new(HashMap::new()));
        let first = begin_code_copy_feedback(&feedback, 4);
        let second = begin_code_copy_feedback(&feedback, 4);

        assert!(!clear_code_copy_feedback(&feedback, 4, first));
        assert!(feedback.borrow().contains_key(&4));
        assert!(clear_code_copy_feedback(&feedback, 4, second));
        assert!(!feedback.borrow().contains_key(&4));
    }

    /// A soft-wrap boundary has two caret affinities. GPUI's generic
    /// `position_for_index` resolves it to the preceding row, so selection
    /// geometry must use the wrapped rows themselves or it can skip the first
    /// glyph on every continuation row.
    #[gpui::test]
    fn wrapped_selection_starts_at_each_continuation_row_origin(cx: &mut TestAppContext) {
        struct TestWindow;

        impl gpui::Render for TestWindow {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                div()
            }
        }

        let (_, cx) = cx.add_window_view(|_, _| TestWindow);
        let text: SharedString =
            "one two three four five six seven eight nine ten eleven twelve".into();
        let styled = StyledText::new(text.clone());
        let layout = styled.layout().clone();

        cx.draw(Point::default(), size(px(96.0), px(400.0)), move |_, _| {
            div()
                .w(px(96.0))
                .text_size(px(14.0))
                .line_height(px(20.0))
                .child(styled)
        });

        let rects = range_rects(&layout, &(0..text.len()), 0.0, 0.0);
        assert!(rects.len() >= 3, "fixture must wrap across several rows");
        let left = layout.bounds().left();
        assert!(
            rects.iter().all(|rect| rect.left() == left),
            "a full selection must include each wrapped row's first glyph: {rects:?}"
        );
    }

    /// Highlighting must never change the shaped length of a code block, or a
    /// deferred colorize would reflow the row.
    #[test]
    fn highlighting_never_changes_run_lengths() {
        let code = "const a = `t ${b}`;\n// note\nlet n = 0x1F;";
        let mut code_font = font(MONO_FAMILY);
        code_font.weight = FontWeight::NORMAL;
        let highlighted = code_runs(
            code,
            Some(Lang::Script),
            &code_font,
            palette().secondary,
            &palette(),
        );
        let plain = code_runs(code, None, &code_font, palette().secondary, &palette());
        assert_eq!(
            highlighted.iter().map(|run| run.len).sum::<usize>(),
            plain.iter().map(|run| run.len).sum::<usize>()
        );
        assert!(highlighted.iter().all(|run| &run.font == &code_font));
    }

    #[test]
    fn markdown_view_reuses_settled_elements_across_appends() {
        fn stub(label: &str) -> FlatText {
            flatten_plain(
                label.to_owned(),
                SANS_FAMILY,
                FontWeight::NORMAL,
                palette().text,
            )
        }

        let mut view = MarkdownView::new();
        view.set_text("First block.\n\nSecond bl", true);
        // Stand in for a render pass: two blocks, the second still streaming.
        let settled = view.flat(0, || stub("a"));
        let streaming = view.flat(1, || stub("b"));
        view.volatile_from.set(1);

        view.set_text("First block.\n\nSecond block.", true);

        // The settled block is reused by identity — no re-flatten, no alloc.
        let after = view.flat(0, || panic!("a settled block must not be rebuilt"));
        assert!(Rc::ptr_eq(&settled, &after));

        // The block that changed is rebuilt.
        let rebuilt = view.flat(1, || stub("c"));
        assert!(!Rc::ptr_eq(&streaming, &rebuilt));
        assert_eq!(rebuilt.text.as_ref(), "c");
    }

    /// Colors live inside `TextRun`s, so a theme switch has to drop the cache
    /// or the transcript keeps painting the previous palette.
    #[test]
    fn a_style_change_drops_cached_flats() {
        let view = MarkdownView::new();
        let dark = Palette::from_theme(&Theme::dark());
        let light = Palette::from_theme(&Theme::light());

        let dark_ctx = Ctx::new(
            "style",
            &dark,
            Metrics::BODY,
            TranscriptSelection::default(),
        );
        view.sync_style(&dark_ctx);
        let cached = view.flat(0, || {
            flatten_plain("a", SANS_FAMILY, FontWeight::NORMAL, dark.text)
        });

        view.sync_style(&dark_ctx);
        assert!(
            Rc::ptr_eq(
                &cached,
                &view.flat(0, || panic!("an unchanged style must reuse the cache"))
            ),
            "re-syncing the same style must not invalidate"
        );

        view.sync_style(&Ctx::new(
            "style",
            &light,
            Metrics::BODY,
            TranscriptSelection::default(),
        ));
        let relit = view.flat(0, || {
            flatten_plain("a", SANS_FAMILY, FontWeight::NORMAL, light.text)
        });
        assert!(!Rc::ptr_eq(&cached, &relit));
        assert_eq!(relit.runs[0].color, light.text);
    }

    #[test]
    fn prose_and_code_font_changes_refresh_cached_runs_independently() {
        let palette = palette();
        let view = MarkdownView::new();
        let runs = vec![
            InlineRun {
                text: "Prose ".into(),
                style: Default::default(),
            },
            InlineRun {
                text: "code".into(),
                style: super::super::parser::InlineStyle {
                    code: true,
                    ..Default::default()
                },
            },
        ];
        let build = || flatten(&runs, &palette, FontWeight::NORMAL, palette.text, None);
        let first = Ctx::new(
            "font-change",
            &palette,
            Metrics::BODY,
            TranscriptSelection::default(),
        )
        .with_font_family("Georgia".into());
        view.sync_style(&first);
        let first = first.with_cache(&view).flat(0, build);
        assert_eq!(first.runs[0].font.family.as_ref(), "Georgia");
        assert_eq!(first.runs[1].font.family.as_ref(), INLINE_MONO_FAMILY);

        let next = Ctx::new(
            "font-change",
            &palette,
            Metrics::BODY,
            TranscriptSelection::default(),
        )
        .with_font_family("Avenir Next".into());
        view.sync_style(&next);
        let next = next.with_cache(&view).flat(0, build);
        assert!(!Rc::ptr_eq(&first, &next));
        assert_eq!(next.runs[0].font.family.as_ref(), "Avenir Next");
        assert_eq!(next.runs[1].font.family.as_ref(), INLINE_MONO_FAMILY);

        let custom = Ctx::new(
            "font-change",
            &palette,
            Metrics::BODY,
            TranscriptSelection::default(),
        )
        .with_font_family("Avenir Next".into())
        .with_code_font_family("Menlo".into());
        view.sync_style(&custom);
        let custom = custom.with_cache(&view);
        let changed = custom.flat(0, build);
        assert_eq!(changed.runs[0].font.family.as_ref(), "Avenir Next");
        assert_eq!(changed.runs[1].font.family.as_ref(), "Menlo");
        let block = custom.flat(1, || {
            flatten_tinted(
                "let x = 1;",
                Some(Lang::Rust),
                MONO_FAMILY,
                FontWeight::NORMAL,
                palette.text,
                &palette,
            )
        });
        assert!(block.runs.iter().all(|run| run.font.family == "Menlo"));
    }

    /// Reasoning text goes through the same view as a response, so a plain
    /// prose block must actually produce renderable blocks.
    #[test]
    fn a_view_over_plain_prose_yields_blocks() {
        let mut view = MarkdownView::new();
        view.set_text("Let me check the parser first.", false);
        assert_eq!(view.blocks().count(), 1);

        // Streaming (mended) content too.
        let mut streaming = MarkdownView::new();
        streaming.set_text("Let me check the **parser", true);
        assert_eq!(streaming.blocks().count(), 1);

        // Empty content has nothing to render, which is the only case where
        // the renderer legitimately produces no element.
        let mut empty = MarkdownView::new();
        empty.set_text("", false);
        assert_eq!(empty.blocks().count(), 0);
    }

    #[test]
    fn markdown_view_blocks_swap_in_the_mended_tail() {
        let mut view = MarkdownView::new();
        view.set_text("Settled.\n\nNow **bold", true);
        let bold = view.blocks().any(|block| match block {
            Block::Paragraph { runs } => runs.iter().any(|run| run.style.bold),
            _ => false,
        });
        assert!(bold, "streaming emphasis should be styled");

        // Settled rendering keeps the markers literal.
        view.set_text("Settled.\n\nNow **bold", false);
        let bold = view.blocks().any(|block| match block {
            Block::Paragraph { runs } => runs.iter().any(|run| run.style.bold),
            _ => false,
        });
        assert!(!bold, "a settled response must not invent a closer");
        assert_eq!(view.blocks().count(), 2);
    }

    #[test]
    fn column_widths_are_content_proportional_and_floored() {
        let header = vec![runs_of("id"), runs_of("a much longer description column")];
        let widths = column_widths(&header, &[], 2);
        assert!(widths[1] > widths[0], "wider content gets a wider column");
        // The floor survives the fill, and the fractions still sum to one.
        let floor = 0.55 / 2.0;
        assert!(
            widths.iter().all(|width| *width >= floor - 1e-6),
            "every column keeps its floor: {widths:?}"
        );
        assert!((widths.iter().sum::<f32>() - 1.0).abs() < 1e-4);

        // A column that is merely narrow, not starved, stays proportional.
        let balanced = column_widths(&[runs_of("aaaa"), runs_of("bbbbbb")], &[], 2);
        assert!((balanced[0] - 0.4).abs() < 1e-3, "{balanced:?}");

        // An empty table falls back to even columns.
        let even = column_widths(&[], &[], 3);
        assert!(even.iter().all(|width| (width - 1.0 / 3.0).abs() < 1e-6));
    }

    #[gpui::test]
    fn table_column_selection_alignment_and_tsv_copy(cx: &mut TestAppContext) {
        struct TableHarness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for TableHarness {
            fn render(
                &mut self,
                window: &mut Window,
                _: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                let palette = palette();
                let ctx = Ctx::new(
                    "table-test",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                let sel = self.selection.clone();
                div()
                    .w(px(600.0))
                    .h(px(300.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |_, _, window, _| install_selection_input(window, &sel),
                        )
                        .absolute()
                        .size(px(0.0)),
                    )
                    .map(|d| {
                        let _ = window;
                        d
                    })
            }
        }

        let mut view = MarkdownView::new();
        view.set_text(
            "| Left | Center | Right |\n| :--- | :---: | ---: |\n| alpha | beta | gamma |\n| one | two | three |",
            false,
        );
        let selection = TranscriptSelection::default();
        let (_harness, cx) = cx.add_window_view(|_, _| TableHarness {
            markdown: view,
            selection: selection.clone(),
        });
        cx.run_until_parked();

        let (beta_entry, beta_bounds, beta_rect, gamma_rect, three_rect) = {
            let reg = selection.registry.borrow();
            assert_eq!(reg.entries().len(), 9);
            let beta = &reg.entries()[4];
            let gamma = &reg.entries()[5];
            let three = &reg.entries()[8];
            assert_eq!(beta.text.as_ref(), "beta");
            assert_eq!(gamma.text.as_ref(), "gamma");
            assert_eq!(three.text.as_ref(), "three");
            let beta_rects = beta.geometry.range_rects(&(0..beta.text.len()), 0.0, 0.0);
            let gamma_rects = gamma.geometry.range_rects(&(0..gamma.text.len()), 0.0, 0.0);
            let three_rects = three.geometry.range_rects(&(0..three.text.len()), 0.0, 0.0);
            (
                beta.geometry.bounds(),
                beta.geometry.visible_hit_bounds().unwrap(),
                beta_rects[0],
                gamma_rects[0],
                three_rects[0],
            )
        };
        assert!(
            beta_rect.left() > beta_entry.left(),
            "center-aligned cell wash must shift rightward from cell left edge: {beta_rect:?} vs {beta_entry:?}"
        );
        assert!(
            gamma_rect.right() > gamma_rect.center().x && beta_bounds.contains(&beta_rect.center()),
            "aligned rects must track glyph origin"
        );

        // Selecting within column 2 ("beta") stays strictly inside column 2.
        let start = point(beta_rect.left() + px(1.0), beta_rect.center().y);
        let mid = point(beta_rect.right() - px(1.0), beta_rect.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(mid, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(mid, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some("beta")
        );

        // Dragging from row 1 col 2 ("beta") into row 2 col 3 ("three") joins columns with \t and rows with \n.
        let end = point(three_rect.right() + px(2.0), three_rect.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some("beta\tgamma\none\ttwo\tthree")
        );
    }

    #[gpui::test]
    fn linked_paragraph_selection_and_right_click_preserve_container_focus(
        cx: &mut TestAppContext,
    ) {
        struct LinkHarness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            container_focus: FocusHandle,
            other_focus: FocusHandle,
            opened: Rc<RefCell<Vec<String>>>,
        }

        impl gpui::Render for LinkHarness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let opened = self.opened.clone();
                let ctx = Ctx::new(
                    "link-focus",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                )
                .with_link_handler(Rc::new(move |url, _, _| {
                    opened.borrow_mut().push(url.to_owned());
                }));
                let sel = self.selection.clone();
                let focus = self.container_focus.clone();
                div()
                    .w(px(400.0))
                    .h(px(200.0))
                    .track_focus(&self.container_focus)
                    .child(div().h(px(10.0)).track_focus(&self.other_focus))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |_, _, window, _| {
                                install_selection_input_with_focus(
                                    window,
                                    &sel,
                                    Some(focus.clone()),
                                )
                            },
                        )
                        .absolute()
                        .size(px(0.0)),
                    )
            }
        }

        let mut view = MarkdownView::new();
        view.set_text("Click [docs](https://example.com) now", false);
        let selection = TranscriptSelection::default();
        let opened = Rc::new(RefCell::new(Vec::new()));
        let (harness, cx) = cx.add_window_view(|_, cx| LinkHarness {
            markdown: view,
            selection: selection.clone(),
            container_focus: cx.focus_handle(),
            other_focus: cx.focus_handle(),
            opened: opened.clone(),
        });
        cx.run_until_parked();

        // Start focused on sibling `other_focus`.
        cx.update(|window, cx| {
            let other = harness.read(cx).other_focus.clone();
            window.focus(&other, cx);
        });
        cx.run_until_parked();

        let (start_pt, link_pt, end_pt) = {
            let reg = selection.registry.borrow();
            let entry = &reg.entries()[0];
            let click_rect = entry.geometry.range_rects(&(0..5), 0.0, 0.0)[0];
            let link_rect = entry.geometry.range_rects(&(6..10), 0.0, 0.0)[0];
            (
                point(click_rect.left() + px(1.0), click_rect.center().y),
                link_rect.center(),
                point(link_rect.left() + px(6.0), link_rect.center().y),
            )
        };

        // Drag across text into the link: selects partially, moves focus to container_focus, does not open link.
        cx.simulate_mouse_down(start_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(end_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(end_pt, MouseButton::Left, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(
            selection
                .selection
                .borrow()
                .selected_text()
                .is_some_and(|text| text.starts_with("Click")),
            "partial drag selection expected"
        );
        assert!(opened.borrow().is_empty());
        cx.update(|window, cx| {
            let harness = harness.read(cx);
            assert!(
                harness.container_focus.is_focused(window),
                "selection must move focus to container_focus rather than paragraph or sibling"
            );
        });

        // Pressing secondary-c / ctrl-c keeps focus on container_focus (does not highlight link paragraph).
        cx.simulate_keystrokes("secondary-c");
        cx.simulate_keystrokes("ctrl-c");
        cx.update(|window, cx| {
            let harness = harness.read(cx);
            assert!(harness.container_focus.is_focused(window));
        });

        // Right-click over the link resolves link_at and does not open the URL.
        assert_eq!(
            link_at(&selection, link_pt).as_deref(),
            Some("https://example.com")
        );
        cx.simulate_mouse_down(link_pt, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(link_pt, MouseButton::Right, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(opened.borrow().is_empty());
        cx.update(|window, cx| {
            let harness = harness.read(cx);
            assert!(harness.container_focus.is_focused(window));
        });

        // Keyboard Tab + Enter focuses the link and opens its URL.
        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(opened.borrow().as_slice(), ["https://example.com"]);
    }

    #[gpui::test]
    fn shift_click_extends_existing_selection(cx: &mut TestAppContext) {
        struct ShiftHarness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for ShiftHarness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let ctx = Ctx::new(
                    "shift-click",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                let sel = self.selection.clone();
                div()
                    .w(px(400.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |_, _, window, _| install_selection_input(window, &sel),
                        )
                        .absolute()
                        .size(px(0.0)),
                    )
            }
        }

        let mut view = MarkdownView::new();
        view.set_text("alpha beta gamma delta", false);
        let selection = TranscriptSelection::default();
        let (_harness, cx) = cx.add_window_view(|_, _| ShiftHarness {
            markdown: view,
            selection: selection.clone(),
        });
        cx.run_until_parked();

        let (alpha_left, alpha_right, delta_right) = {
            let reg = selection.registry.borrow();
            let entry = &reg.entries()[0];
            let alpha_rect = entry.geometry.range_rects(&(0..5), 0.0, 0.0)[0];
            let delta_rect = entry.geometry.range_rects(&(17..22), 0.0, 0.0)[0];
            (
                point(alpha_rect.left(), alpha_rect.center().y),
                point(alpha_rect.right(), alpha_rect.center().y),
                point(delta_rect.right(), delta_rect.center().y),
            )
        };

        cx.simulate_mouse_down(alpha_left, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(alpha_right, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_up(alpha_right, MouseButton::Left, gpui::Modifiers::none());
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some("alpha")
        );

        cx.simulate_mouse_down(delta_right, MouseButton::Left, gpui::Modifiers::shift());
        cx.simulate_mouse_up(delta_right, MouseButton::Left, gpui::Modifiers::shift());
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some("alpha beta gamma delta")
        );
    }

    #[gpui::test]
    fn look_up_resolves_unicode_selections_and_ignores_formulas_whitespace_and_clipped_rows(
        cx: &mut TestAppContext,
    ) {
        struct LookUpHarness {
            top: MarkdownView,
            bottom: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for LookUpHarness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let ctx = Ctx::new(
                    "lookup-test",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(500.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.top, &ctx))
                    .child(
                        div()
                            .w(px(500.0))
                            .h(px(12.0))
                            .overflow_hidden()
                            .child(div().pt(px(80.0)).children(markdown(&self.bottom, &ctx))),
                    )
            }
        }

        let mut top = MarkdownView::new();
        top.set_text("hello 世界 😀 $x^2$ end", false);
        let mut bottom = MarkdownView::new();
        bottom.set_text("clipped paragraph", false);
        let selection = TranscriptSelection::default();

        let (_harness, cx) = cx.add_window_view(|_, _| LookUpHarness {
            top,
            bottom,
            selection: selection.clone(),
        });
        cx.run_until_parked();

        let (hello_pos, cjk_pos, emoji_pos, math_pos, bounds, clipped_pos, top_key, top_text) = {
            let reg = selection.registry.borrow();
            let entry = &reg.entries()[0];
            let text = entry.text.as_ref();
            let hello_rect = entry.geometry.range_rects(&(0..5), 0.0, 0.0)[0];
            let cjk_start = text.find('世').unwrap();
            let cjk_end = cjk_start + '世'.len_utf8();
            let cjk_rect = entry.geometry.range_rects(&(cjk_start..cjk_end), 0.0, 0.0)[0];
            let emoji_start = text.find('😀').unwrap();
            let emoji_rect =
                entry
                    .geometry
                    .range_rects(&(emoji_start..emoji_start + '😀'.len_utf8()), 0.0, 0.0)[0];
            let math_start = text.find("x^2").unwrap_or_else(|| text.find('x').unwrap());
            let math_rect = entry
                .geometry
                .range_rects(&(math_start..math_start + 1), 0.0, 0.0)[0];
            let clipped = reg.entries().last().unwrap();
            assert!(clipped.geometry.visible_text_bounds().is_none());
            (
                hello_rect.center(),
                cjk_rect.center(),
                emoji_rect.center(),
                math_rect.center(),
                entry.geometry.bounds(),
                clipped.geometry.bounds().center(),
                entry.key.clone(),
                entry.text.clone(),
            )
        };

        let (hello_req, hello_preview) =
            look_up_at(&selection, hello_pos).expect("ASCII word lookup");
        assert_eq!(hello_preview, "hello");
        let hello_origin = (hello_req.baseline_origin)(hello_req.target_utf16);
        assert!(f32::from(hello_origin.x).is_finite() && bounds.contains(&hello_origin));

        let (cjk_req, cjk_preview) = look_up_at(&selection, cjk_pos).expect("CJK lookup");
        assert!(cjk_preview.contains('世'));
        let cjk_origin = (cjk_req.baseline_origin)(cjk_req.target_utf16);
        assert!(f32::from(cjk_origin.x).is_finite() && bounds.contains(&cjk_origin));

        if let Some((emoji_req, _)) = look_up_at(&selection, emoji_pos) {
            let emoji_origin = (emoji_req.baseline_origin)(emoji_req.target_utf16);
            assert!(f32::from(emoji_origin.x).is_finite());
        }

        assert!(
            look_up_at(&selection, math_pos).is_none(),
            "inline formula glyphs must not trigger raw LaTeX lookup"
        );
        assert!(look_up_at(&selection, clipped_pos).is_none());
        assert!(look_up_at(&selection, point(px(999.0), px(999.0))).is_none());

        // Selected phrase overrides single-word detection and works with look_up_selection.
        let sel_end = top_text.find(" 😀").unwrap();
        selection
            .selection
            .borrow_mut()
            .begin_with_span(top_key, top_text, 0..sel_end);
        let (_, sel_preview) = look_up_selection(&selection).expect("selection lookup");
        assert_eq!(sel_preview, "hello 世界");
        let (_, ptr_sel_preview) =
            look_up_at(&selection, cjk_pos).expect("pointer inside active selection");
        assert_eq!(ptr_sel_preview, "hello 世界");
    }

    #[test]
    fn drag_autoscroll_delta_scales_near_edges_and_stays_zero_inside() {
        let viewport = Bounds::new(point(px(0.0), px(100.0)), size(px(400.0), px(200.0)));
        assert_eq!(
            drag_autoscroll_delta(viewport, point(px(50.0), px(124.0))),
            0.0
        );
        assert_eq!(
            drag_autoscroll_delta(viewport, point(px(50.0), px(200.0))),
            0.0
        );
        assert_eq!(
            drag_autoscroll_delta(viewport, point(px(50.0), px(276.0))),
            0.0
        );

        let near_top = drag_autoscroll_delta(viewport, point(px(50.0), px(110.0)));
        let far_top = drag_autoscroll_delta(viewport, point(px(50.0), px(-50.0)));
        assert!(near_top < 0.0 && far_top < near_top && far_top >= -26.0);

        let near_bottom = drag_autoscroll_delta(viewport, point(px(50.0), px(290.0)));
        let far_bottom = drag_autoscroll_delta(viewport, point(px(50.0), px(450.0)));
        assert!(near_bottom > 0.0 && far_bottom > near_bottom && far_bottom <= 26.0);
    }

    #[gpui::test]
    fn drag_to_scroll_advances_scroll_handle_and_extends_selection(cx: &mut TestAppContext) {
        struct ScrollDragHarness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
            scroll: gpui::ScrollHandle,
        }

        impl gpui::Render for ScrollDragHarness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let ctx = Ctx::new(
                    "autoscroll-test",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                let sel = self.selection.clone();
                let scroll = SelectionScroll::Handle(self.scroll.clone());
                div()
                    .w(px(360.0))
                    .h(px(120.0))
                    .child(
                        div()
                            .id("autoscroll-viewport")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .child(frame_reset(self.selection.clone()))
                            .children(markdown(&self.markdown, &ctx)),
                    )
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |_, _, window, _| {
                                install_selection_input_with_scroll(
                                    window,
                                    &sel,
                                    None,
                                    Some(scroll.clone()),
                                )
                            },
                        )
                        .absolute()
                        .size(px(0.0)),
                    )
            }
        }

        let content = (0..16)
            .map(|i| format!("paragraph number {i}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut view = MarkdownView::new();
        view.set_text(&content, false);
        let selection = TranscriptSelection::default();
        let scroll = gpui::ScrollHandle::new();
        let (_harness, cx) = cx.add_window_view(|_, _| ScrollDragHarness {
            markdown: view,
            selection: selection.clone(),
            scroll: scroll.clone(),
        });
        cx.run_until_parked();

        let start = {
            let reg = selection.registry.borrow();
            let rect = reg.entries()[0].geometry.range_rects(&(0..5), 0.0, 0.0)[0];
            point(rect.left() + px(1.0), rect.center().y)
        };
        let bottom_edge = point(px(200.0), px(118.0));
        cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
        cx.simulate_mouse_move(bottom_edge, MouseButton::Left, gpui::Modifiers::none());
        for _ in 0..80 {
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(bottom_edge, MouseButton::Left, gpui::Modifiers::none());

        assert!(
            f32::from(scroll.offset().y) < -10.0,
            "dragging into bottom edge zone must scroll viewport downward: {:?}",
            scroll.offset()
        );
        let selected = selection
            .selection
            .borrow()
            .selected_text()
            .expect("selection after autoscroll");
        assert!(selected.starts_with("paragraph number 0"));
        assert!(selected.contains("paragraph number 15"), "got: {selected}");
    }

    #[gpui::test]
    fn wide_table_scrolls_horizontally_and_clips_offscreen_columns_from_lookup(
        cx: &mut TestAppContext,
    ) {
        let narrow_header = vec![runs_of("ID"), runs_of("Name")];
        let wide_header = (0..7)
            .map(|i| runs_of(&format!("Column {i}")))
            .collect::<Vec<_>>();
        let narrow_min = table_min_width(&narrow_header, &[], 2, 13.5);
        let wide_min = table_min_width(&wide_header, &[], 7, 13.5);
        assert!(narrow_min < 240.0);
        assert!(wide_min > 360.0);

        struct WideTableHarness {
            wide: MarkdownView,
            narrow: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for WideTableHarness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let ctx_wide = Ctx::new(
                    "wide-table",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                let ctx_narrow = Ctx::new(
                    "narrow-table",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                div()
                    .w(px(260.0))
                    .flex()
                    .flex_col()
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.wide, &ctx_wide))
                    .children(markdown(&self.narrow, &ctx_narrow))
            }
        }

        let mut wide = MarkdownView::new();
        wide.set_text(
            "| ColA | ColB | ColC | ColD | ColE | ColF | ColG |\n| --- | --- | --- | --- | --- | --- | --- |\n| one | two | three | four | five | six | seven |",
            false,
        );
        let mut narrow = MarkdownView::new();
        narrow.set_text("| A | B |\n| --- | --- |\n| x | y |", false);
        let selection = TranscriptSelection::default();
        let (_harness, cx) = cx.add_window_view(|_, _| WideTableHarness {
            wide,
            narrow,
            selection: selection.clone(),
        });
        cx.run_until_parked();

        let reg = selection.registry.borrow();
        let last_wide_cell = reg
            .entries()
            .iter()
            .find(|e| e.text.as_ref() == "seven")
            .unwrap();
        assert!(
            last_wide_cell.geometry.bounds().right() > px(260.0),
            "wide table must overflow container instead of crushing columns: {:?}",
            last_wide_cell.geometry.bounds()
        );
        assert!(
            last_wide_cell.geometry.visible_text_bounds().is_none(),
            "offscreen column must be clipped out of visible_text_bounds"
        );
        drop(reg);
        assert!(look_up_at(&selection, point(px(300.0), px(40.0)),).is_none());

        let reg = selection.registry.borrow();
        let narrow_last = reg
            .entries()
            .iter()
            .find(|e| e.text.as_ref() == "y")
            .unwrap();
        assert!(
            narrow_last.geometry.bounds().right() <= px(260.5),
            "narrow table should fit container width without horizontal overflow: {:?}",
            narrow_last.geometry.bounds()
        );
    }

    #[gpui::test]
    fn quadruple_click_selects_entire_multiline_code_block_and_look_up_uses_mono_font(
        cx: &mut TestAppContext,
    ) {
        struct CodeHarness {
            markdown: MarkdownView,
            selection: TranscriptSelection,
        }

        impl gpui::Render for CodeHarness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = palette();
                let ctx = Ctx::new(
                    "code-select-test",
                    &palette,
                    Metrics::BODY,
                    self.selection.clone(),
                );
                let sel = self.selection.clone();
                div()
                    .w(px(400.0))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.markdown, &ctx))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |_, _, window, _| install_selection_input(window, &sel),
                        )
                        .absolute()
                        .size(px(0.0)),
                    )
            }
        }

        let code = "let alpha = 1;\nlet beta = 2;\nlet gamma = 3;";
        let mut view = MarkdownView::new();
        view.set_text(
            &format!("Prose with `inline_sym` here.\n\n```rust\n{code}\n```"),
            false,
        );
        let selection = TranscriptSelection::default();
        let (_harness, cx) = cx.add_window_view(|_, _| CodeHarness {
            markdown: view,
            selection: selection.clone(),
        });
        cx.run_until_parked();

        let (prose_pos, inline_code_pos, code_pos) = {
            let reg = selection.registry.borrow();
            let prose = &reg.entries()[0];
            let block = &reg.entries()[1];
            let inline_start = prose.text.find("inline_sym").unwrap();
            let prose_rect = prose.geometry.range_rects(&(0..5), 0.0, 0.0)[0];
            let inline_rect =
                prose
                    .geometry
                    .range_rects(&(inline_start..inline_start + 10), 0.0, 0.0)[0];
            let code_rect = block.geometry.range_rects(&(0..9), 0.0, 0.0)[0];
            (
                prose_rect.center(),
                inline_rect.center(),
                code_rect.center(),
            )
        };

        let (prose_req, _) = look_up_at(&selection, prose_pos).expect("prose lookup");
        assert_eq!(prose_req.font_family.as_deref(), Some(SANS_FAMILY));
        let (inline_req, _) = look_up_at(&selection, inline_code_pos).expect("inline code lookup");
        assert_eq!(inline_req.font_family.as_deref(), Some(MONO_FAMILY));
        let (code_req, _) = look_up_at(&selection, code_pos).expect("code block lookup");
        assert_eq!(code_req.font_family.as_deref(), Some(MONO_FAMILY));

        // 3-click selects only line 1.
        cx.simulate_event(MouseDownEvent {
            position: code_pos,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: code_pos,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 3,
        });
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some("let alpha = 1;")
        );

        // 4-click selects the entire code block.
        cx.simulate_event(MouseDownEvent {
            position: code_pos,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 4,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position: code_pos,
            modifiers: gpui::Modifiers::none(),
            button: MouseButton::Left,
            click_count: 4,
        });
        assert_eq!(
            selection.selection.borrow().selected_text().as_deref(),
            Some(code)
        );
    }
}
