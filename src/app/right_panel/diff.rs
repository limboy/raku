use std::collections::HashSet;

use super::files::file_icon_for_path;
use super::*;
use crate::ui::ActivationExt;

const REVIEW_DIFF_FILE_HEADER_HEIGHT: f32 = 36.0;
const REVIEW_DIFF_GAP_HEIGHT: f32 = 32.0;
const REVIEW_DIFF_CHROME_MIN_HEIGHT: f32 = 24.0;
const REVIEW_DIFF_CHROME_LINE_HEIGHT: f32 = 16.0;
const REVIEW_DIFF_CHROME_PAD_Y: f32 = 8.0;
const REVIEW_DIFF_FALLBACK_WIDTH: f32 = 480.0;
const DIFF_EDGE_WIDTH: f32 = 4.0;

fn estimate_mono_wrapped_lines(text: &str, max_width: f32, font_size: f32) -> usize {
    let ascii_advance = font_size * 0.60;
    let wide_advance = font_size * 1.15;
    let available = max_width.max(wide_advance.max(1.0));
    if text.is_empty() || (text.len() as f32 * wide_advance) <= available {
        return 1;
    }
    if text.is_ascii() {
        return ((text.len() as f32 * ascii_advance) / available)
            .ceil()
            .max(1.0) as usize;
    }
    let total: f32 = text
        .chars()
        .map(|ch| {
            if (ch as u32) >= 0x1100 {
                wide_advance
            } else {
                ascii_advance
            }
        })
        .sum();
    (total / available).ceil().max(1.0) as usize
}

pub(super) fn estimate_diff_line_height(
    line: &crate::review_diff::Line,
    diff_width: f32,
    code_font_size: f32,
) -> f32 {
    match &line.kind {
        crate::review_diff::LineKind::FileHeader => REVIEW_DIFF_FILE_HEADER_HEIGHT,
        crate::review_diff::LineKind::Gap(_) => REVIEW_DIFF_GAP_HEIGHT,
        crate::review_diff::LineKind::HunkHeader => {
            let style = DiffRowStyle::review(code_font_size);
            let text_width = (diff_width - DIFF_EDGE_WIDTH - style.gutter_width - 24.0).max(80.0);
            (REVIEW_DIFF_CHROME_PAD_Y
                + estimate_mono_wrapped_lines(&line.content, text_width, SMALL_UI_FONT_SIZE) as f32
                    * REVIEW_DIFF_CHROME_LINE_HEIGHT)
                .max(REVIEW_DIFF_CHROME_MIN_HEIGHT)
        }
        crate::review_diff::LineKind::Meta => {
            let style = DiffRowStyle::review(code_font_size);
            let text_width = (diff_width - DIFF_EDGE_WIDTH - style.gutter_width - 10.0).max(80.0);
            (REVIEW_DIFF_CHROME_PAD_Y
                + estimate_mono_wrapped_lines(&line.content, text_width, SMALL_UI_FONT_SIZE) as f32
                    * REVIEW_DIFF_CHROME_LINE_HEIGHT)
                .max(REVIEW_DIFF_CHROME_MIN_HEIGHT)
        }
        crate::review_diff::LineKind::Context
        | crate::review_diff::LineKind::Addition
        | crate::review_diff::LineKind::Deletion => {
            let style = DiffRowStyle::review(code_font_size);
            let text_width = (diff_width - DIFF_EDGE_WIDTH - style.gutter_width - 22.0).max(80.0);
            estimate_mono_wrapped_lines(&line.content, text_width, style.text_size) as f32
                * style.row_height
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::app) enum ReviewDiffTreeRow {
    Directory {
        path: String,
        name: String,
        depth: usize,
        expanded: bool,
    },
    File {
        file_index: usize,
        depth: usize,
    },
}

pub(super) fn review_diff_gap_icon_path(
    direction: crate::review_diff::ExpansionDirection,
) -> &'static str {
    match direction {
        // Pierre's direction attributes and rendered chevrons are inverted by
        // CSS. Raku names the data operation directly, so encode the resulting
        // visual here: reveal-from-start points down; reveal-from-end points up.
        crate::review_diff::ExpansionDirection::Start => "icons/chevron-down.svg",
        crate::review_diff::ExpansionDirection::End => "icons/chevron-up.svg",
        crate::review_diff::ExpansionDirection::Both
        | crate::review_diff::ExpansionDirection::All => "icons/chevrons-up-down.svg",
    }
}

fn review_diff_gap_tooltip(direction: crate::review_diff::ExpansionDirection) -> String {
    match direction {
        crate::review_diff::ExpansionDirection::Start => tr!("diff.expand_context_below"),
        crate::review_diff::ExpansionDirection::End => tr!("diff.expand_context_above"),
        crate::review_diff::ExpansionDirection::Both => tr!("diff.expand_context"),
        crate::review_diff::ExpansionDirection::All => tr!("diff.expand_all_context"),
    }
}

pub(super) fn review_diff_gap_directions(
    position: crate::review_diff::GapPosition,
    chunked: bool,
) -> &'static [crate::review_diff::ExpansionDirection] {
    use crate::review_diff::{ExpansionDirection, GapPosition};

    match (position, chunked) {
        (GapPosition::Leading, _) => &[ExpansionDirection::End],
        (GapPosition::Trailing, _) => &[ExpansionDirection::Start],
        (GapPosition::Between, false) => &[ExpansionDirection::Both],
        (GapPosition::Between, true) => &[ExpansionDirection::Start, ExpansionDirection::End],
    }
}

pub(super) fn review_diff_directory_paths(files: &[crate::review_diff::File]) -> HashSet<String> {
    let mut paths = HashSet::new();
    for file in files {
        let parts = file.path.split('/').collect::<Vec<_>>();
        let mut path = String::new();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(part);
            paths.insert(path.clone());
        }
    }
    paths
}

pub(super) fn review_diff_tree_rows(
    files: &[crate::review_diff::File],
    expanded_paths: &HashSet<String>,
    filter: &str,
) -> Vec<ReviewDiffTreeRow> {
    let filter = filter.trim().to_ascii_lowercase();
    let filtering = !filter.is_empty();
    let mut indexes = files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            filtering
                .then(|| file.path.to_ascii_lowercase().contains(&filter))
                .unwrap_or(true)
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    indexes.sort_by_key(|index| files[*index].path.to_ascii_lowercase());

    let mut rows = Vec::new();
    let mut emitted_directories = HashSet::new();
    for file_index in indexes {
        let parts = files[file_index].path.split('/').collect::<Vec<_>>();
        let mut directory = String::new();
        let mut visible = true;
        for (depth, part) in parts.iter().take(parts.len().saturating_sub(1)).enumerate() {
            if !directory.is_empty() {
                directory.push('/');
            }
            directory.push_str(part);
            let expanded = filtering || expanded_paths.contains(&directory);
            if emitted_directories.insert(directory.clone()) && visible {
                rows.push(ReviewDiffTreeRow::Directory {
                    path: directory.clone(),
                    name: (*part).to_owned(),
                    depth,
                    expanded,
                });
            }
            if !expanded {
                visible = false;
                break;
            }
        }
        if visible {
            rows.push(ReviewDiffTreeRow::File {
                file_index,
                depth: parts.len().saturating_sub(1),
            });
        }
    }
    rows
}

/// How wide and tall a diff row is drawn. The Review panel is a reading
/// surface; the copy embedded in a transcript activity is a summary and gives
/// its space back to the code.
#[derive(Clone, Copy)]
pub(in crate::app) struct DiffRowStyle {
    gutter_width: f32,
    row_height: f32,
    text_size: f32,
    /// What to put in the gutter of a row that has no line number. Git always
    /// reports positions, so this only comes up on a diff synthesized from a
    /// provider's before/after text: there the `+`/`-` marker stands in, which
    /// keeps the gutter from going blank and the meaning off color alone.
    marker_fallback: bool,
    finding: bool,
}

impl DiffRowStyle {
    /// Review-tab rows at the user's code font size. The gutter holds a
    /// right-aligned line number: ~0.6em per mono digit, five digits, plus
    /// its padding and border.
    pub(in crate::app) fn review(text_size: f32) -> Self {
        Self {
            gutter_width: (text_size * 3.0 + 14.0).round(),
            row_height: (text_size * 1.5).round(),
            text_size,
            marker_fallback: false,
            finding: false,
        }
    }

    /// The same rows the Review tab draws, so an edit reads the same wherever
    /// it is opened.
    pub(in crate::app) fn activity(text_size: f32) -> Self {
        Self {
            marker_fallback: true,
            ..Self::review(text_size)
        }
    }

    pub(in crate::app) fn gutter_width(&self) -> f32 {
        self.gutter_width
    }
}

/// Selection identity for one diff code row. Selection resolves a drag by
/// looking rows up by key, so every row must have its own.
///
/// Rows with line numbers key on them: they survive Review's gap expansion,
/// where a revealed gap shifts every later row's index. Rows without them — a
/// diff synthesized from a provider's before/after text — key on the row index
/// instead, which is stable there because an activity diff is only ever
/// rebuilt whole. Keying those on their (absent) numbers gave every added row
/// the same key, and a drag resolved against whichever duplicate registered
/// first: selections jumped rows, skipped wrapped lines, and collapsed when
/// the head crossed into context.
pub(super) fn diff_row_selection_key(
    key_prefix: &str,
    line: &crate::review_diff::Line,
    index: usize,
) -> String {
    let kind = match &line.kind {
        crate::review_diff::LineKind::Context => "context",
        crate::review_diff::LineKind::Addition => "addition",
        crate::review_diff::LineKind::Deletion => "deletion",
        _ => "other",
    };
    match (line.old_line, line.new_line) {
        (None, None) => format!("{key_prefix}-line-{}-{kind}-i{index}", line.file_index),
        (old, new) => format!(
            "{key_prefix}-line-{}-{kind}-{}-{}",
            line.file_index,
            old.unwrap_or(0),
            new.unwrap_or(0),
        ),
    }
}

/// One context, addition, or deletion row, shared by the Review panel and the
/// diff inside an expanded file-change activity so the two never drift.
pub(in crate::app) fn render_diff_code_row(
    line: &crate::review_diff::Line,
    index: usize,
    key_prefix: &str,
    selection: &TranscriptSelection,
    style: DiffRowStyle,
    code_family: &SharedString,
    theme: &Theme,
) -> AnyElement {
    let code = crate::md::code_theme::CodeTheme::from_theme(theme);
    let (marker, body_background, emphasis_color, edge, number_color, marker_color) =
        match &line.kind {
            crate::review_diff::LineKind::Addition => {
                let (line_bg, word_bg) = code.addition();
                (
                    "+",
                    Some(line_bg),
                    word_bg,
                    div()
                        .w(px(DIFF_EDGE_WIDTH))
                        .self_stretch()
                        .flex_none()
                        .bg(code.addition_bar())
                        .into_any_element(),
                    code.diff_line_number(),
                    code.token(crate::md::highlight::TokenClass::Added),
                )
            }
            crate::review_diff::LineKind::Deletion => {
                let (line_bg, word_bg) = code.deletion();
                (
                    "-",
                    Some(line_bg),
                    word_bg,
                    render_deletion_edge_bar(code.deletion_bar()),
                    code.diff_line_number(),
                    code.token(crate::md::highlight::TokenClass::Removed),
                )
            }
            _ => (
                " ",
                None,
                gpui::transparent_black(),
                div()
                    .w(px(DIFF_EDGE_WIDTH))
                    .self_stretch()
                    .flex_none()
                    .into_any_element(),
                code.line_number(),
                code.line_number(),
            ),
        };
    let shown_line = line.new_line.or(line.old_line);
    let flat = review_diff_flat_text(line, theme, code_family);
    let selectable = md::render::selectable_flat_text_with_highlights(
        &flat,
        crate::md::selection::TextKey::new(diff_row_selection_key(key_prefix, line, index), 0),
        selection.clone(),
        theme.code_wash,
        code.selection(),
        &line.emphasis,
        emphasis_color,
        false,
    );
    let gutter_text = shown_line
        .map(|line| (line.to_string(), number_color))
        .or_else(|| {
            style
                .marker_fallback
                .then(|| (marker.to_owned(), marker_color))
        });
    let gutter = div()
        .w(px(style.gutter_width))
        .min_h(px(style.row_height))
        .self_stretch()
        .flex_none()
        .pr(px(12.0))
        .flex()
        .items_start()
        .justify_end()
        .text_color(
            gutter_text
                .as_ref()
                .map_or(number_color, |(_, color)| *color),
        )
        .when(style.finding, |g| {
            g.bg(theme.inverse)
                .text_color(theme.on_inverse)
                .font_weight(FontWeight::BOLD)
        })
        .child(gutter_text.map(|(text, _)| text).unwrap_or_default());
    let body = div()
        .min_h(px(style.row_height))
        .self_stretch()
        .min_w_0()
        .flex_1()
        .pl(px(12.0))
        .flex()
        .items_start()
        .child(
            div()
                .id(SharedString::from(format!(
                    "{key_prefix}-line-content-{index}"
                )))
                .min_h(px(style.row_height))
                .min_w_0()
                .flex_1()
                .pr(px(10.0))
                .flex()
                .items_start()
                .overflow_hidden()
                .whitespace_normal()
                .child(selectable),
        );
    div()
        .id(SharedString::from(format!("{key_prefix}-row-{index}")))
        .w_full()
        .min_w_0()
        .min_h(px(style.row_height))
        // A wrapped line makes the row taller than one line. Stacked in a
        // scrolling column, a shrinkable row would be squeezed back to one
        // and paint its overflow over the row beneath it.
        .flex_none()
        .flex()
        .items_stretch()
        .font_family(code_family.clone())
        .text_size(px(style.text_size))
        .line_height(px(style.row_height))
        .when_some(body_background, |row, background| row.bg(background))
        .child(edge)
        .child(gutter)
        .child(body)
        .into_any_element()
}

fn review_diff_flat_text(
    line: &crate::review_diff::Line,
    theme: &Theme,
    code_family: &SharedString,
) -> md::render::FlatText {
    let text = line.content.clone();
    let palette = MarkdownPalette::from_theme(theme);
    let plain_color = palette.code.foreground();
    let code_font = default_font(code_family.clone());
    let mut runs = Vec::with_capacity(line.tokens.len() * 2 + 1);
    let mut offset = 0;
    let mut push = |len: usize, color: Hsla| {
        if len > 0 {
            runs.push(TextRun {
                len,
                font: code_font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            });
        }
    };
    for token in &line.tokens {
        if token.range.start > offset {
            push(token.range.start - offset, plain_color);
        }
        push(token.range.len(), palette.token(token.class));
        offset = token.range.end;
    }
    if offset < text.len() {
        push(text.len() - offset, plain_color);
    }
    md::render::FlatText {
        text: text.into(),
        runs,
        links: Rc::from([]),
        code_ranges: Rc::from([]),
        math: None,
        active_link: None,
    }
}

/// Paints 45° up-right diagonal stripes down a deletion row's left edge bar.
fn render_deletion_edge_bar(color: Hsla) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds: gpui::Bounds<Pixels>, _, window: &mut Window, _| {
            let clip = bounds.intersect(&window.content_mask().bounds);
            if clip.is_empty() {
                return;
            }
            const PITCH: f32 = 6.0;
            const STRIPE: f32 = 3.0;
            let x0 = f32::from(bounds.left());
            let x1 = f32::from(bounds.right());
            let w = x1 - x0;
            let top = f32::from(bounds.top()) - PITCH;
            let bottom = f32::from(bounds.bottom()) + w + PITCH;
            window.with_content_mask(Some(gpui::ContentMask { bounds: clip }), |window| {
                let mut builder = gpui::PathBuilder::fill();
                let mut y = top;
                while y < bottom {
                    builder.move_to(point(px(x0), px(y)));
                    builder.line_to(point(px(x1), px(y - w)));
                    builder.line_to(point(px(x1), px(y - w + STRIPE)));
                    builder.line_to(point(px(x0), px(y + STRIPE)));
                    builder.close();
                    y += PITCH;
                }
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            });
        },
    )
    .w(px(DIFF_EDGE_WIDTH))
    .self_stretch()
    .flex_none()
    .into_any_element()
}

impl RightPanel {
    pub(super) fn seed_diff_row_hints(&self, range: std::ops::Range<usize>, code_font_size: f32) {
        let Some(snapshot) = self.diff_snapshot.as_ref() else {
            return;
        };
        let count = snapshot.lines.len();
        let range = range.start.min(count)..range.end.min(count);
        if range.is_empty() {
            return;
        }
        let stored_width = self.diff_layout_width.get();
        let known_width = if stored_width > 0.0 {
            stored_width
        } else {
            f32::from(self.diff_list_state.viewport_bounds().size.width)
        };
        let width = if known_width > 0.0 {
            known_width
        } else {
            REVIEW_DIFF_FALLBACK_WIDTH
        };
        self.diff_list_state.set_size_hints(
            range.clone(),
            range.clone().map(|index| {
                Some(px(estimate_diff_line_height(
                    &snapshot.lines[index],
                    width,
                    code_font_size,
                )))
            }),
        );
        if range.start == 0 && range.end == count {
            self.diff_hints_known_width.set(known_width > 0.0);
        }
    }

    pub(super) fn reset_diff_list_for_snapshot(&self, code_font_size: f32) {
        let line_count = self
            .diff_snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.lines.len());
        self.diff_scrollbar.reset();
        self.diff_list_state.reset(line_count);
        self.diff_hints_known_width.set(false);
        self.seed_diff_row_hints(0..line_count, code_font_size);
    }

    pub(super) fn render_right_panel_diff(
        &mut self,
        panel_width: f32,
        host: &RightPanelHostContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let toolbar = self.render_right_panel_diff_toolbar(host, cx);
        let tree_width = fitted_file_tree_width(panel_width, self.file_tree_width.max(220.0));
        let diff_width = (panel_width - tree_width).max(120.0);
        self.diff_layout_width.set(diff_width);
        if let Some(snapshot) = self.diff_snapshot.as_ref()
            && !self.diff_hints_known_width.get()
        {
            self.seed_diff_row_hints(0..snapshot.lines.len(), host.code_font_size);
        }
        let content = match self.diff_snapshot.clone() {
            Some(snapshot) => div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .child(self.render_right_panel_unified_diff(
                    snapshot.clone(),
                    host.code_font_size,
                    cx,
                ))
                .child(
                    div()
                        .w(px(tree_width))
                        .min_w(px(FILE_TREE_MIN_WIDTH))
                        .h_full()
                        .flex_none()
                        .relative()
                        .border_l_1()
                        .border_color(theme.border_strong)
                        .child(self.render_right_panel_diff_tree(window, cx))
                        .child(self.render_resize_handle(
                            "right-panel-diff-tree-resize-handle",
                            PanelResizeTarget::FileTree,
                            cx,
                        )),
                )
                .into_any_element(),
            None if self.diff_loading => self
                .render_empty_message(tr!("diff.loading"), tr!("diff.loading_description"), cx)
                .into_any_element(),
            None if self.diff_error.is_some() => self
                .render_empty_message(
                    tr!("diff.unavailable"),
                    self.diff_error.clone().unwrap_or_default(),
                    cx,
                )
                .into_any_element(),
            None => self
                .render_empty_message(
                    tr!("diff.no_changes"),
                    tr!("diff.no_changes_description"),
                    cx,
                )
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .flex()
            .flex_col()
            .child(md::render::frame_reset(self.diff_selection.clone()))
            .child(toolbar)
            .children(self.render_review_walk(cx))
            .child(content)
            .child(self.right_panel_diff_selection_input())
    }

    fn render_right_panel_diff_toolbar(
        &self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let selected = self.diff_source;
        let latest_turn = host.latest_review_turn_source;
        let source_label = self.review_diff_source_label(selected, latest_turn);
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("right-panel-diff-source", cx);
        let source = dropdown_menu(
            MenuChip::new("right-panel-diff-source")
                .label(source_label)
                .height(px(28.0))
                .background(theme.surface)
                .selected(handle.is_open()),
            "right-panel-diff-source-menu",
            &handle,
            MenuAlign::BelowLeft,
            move |_| {
                let mut items = Vec::new();
                let last_turn_source = latest_turn.unwrap_or_default();
                let last_turn_weak = weak.clone();
                items.push(
                    MenuItem::new(tr!("diff.source_last_turn"), move |_, cx| {
                        let _ = last_turn_weak.update(cx, |this, cx| {
                            if let Some(host) = this.host_context(cx) {
                                let effects = this.set_diff_source(last_turn_source, &host, cx);
                                this.emit_effects(effects, cx);
                            }
                        });
                    })
                    .selected(latest_turn == Some(selected))
                    .disabled(latest_turn.is_none()),
                );
                items.push(MenuItem::Separator);
                for (choice, label) in [
                    (
                        ReviewDiffSource::Uncommitted,
                        tr!("diff.source_uncommitted"),
                    ),
                    (ReviewDiffSource::Unstaged, tr!("diff.source_unstaged")),
                    (ReviewDiffSource::Staged, tr!("diff.source_staged")),
                ] {
                    let choice_weak = weak.clone();
                    items.push(
                        MenuItem::new(label, move |_, cx| {
                            let _ = choice_weak.update(cx, |this, cx| {
                                if let Some(host) = this.host_context(cx) {
                                    let effects = this.set_diff_source(choice, &host, cx);
                                    this.emit_effects(effects, cx);
                                }
                            });
                        })
                        .selected(choice == selected),
                    );
                }
                items.push(MenuItem::Separator);
                for (choice, label) in [
                    (ReviewDiffSource::Committed, tr!("diff.source_committed")),
                    (ReviewDiffSource::Branch, tr!("diff.source_branch")),
                ] {
                    let choice_weak = weak.clone();
                    items.push(
                        MenuItem::new(label, move |_, cx| {
                            let _ = choice_weak.update(cx, |this, cx| {
                                if let Some(host) = this.host_context(cx) {
                                    let effects = this.set_diff_source(choice, &host, cx);
                                    this.emit_effects(effects, cx);
                                }
                            });
                        })
                        .selected(choice == selected),
                    );
                }
                items
            },
        );

        let (additions, deletions, truncated) = self
            .diff_snapshot
            .as_ref()
            .map_or((0, 0, false), |snapshot| {
                (snapshot.additions, snapshot.deletions, snapshot.truncated)
            });
        let refresh_focus = self.control_focus("right-panel-diff-refresh", cx);
        let refresh_icon: AnyElement = if self.diff_loading {
            motion::spin(icon("icons/loader-circle.svg", 12.0, theme.text_tertiary))
        } else {
            icon("icons/rotate-cw.svg", 12.0, theme.text_tertiary).into_any_element()
        };
        let refresh = div()
            .id("right-panel-diff-refresh")
            .track_focus(&refresh_focus)
            .tab_index(0)
            .size(px(28.0))
            .rounded(px(7.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay))
            .child(refresh_icon)
            .tooltip(|window, cx| Tooltip::new(tr!("diff.refresh")).build(window, cx))
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(host) = this.host_context(cx) {
                    this.refresh_right_panel_diff(&host, cx);
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    if let Some(host) = this.host_context(cx) {
                        this.refresh_right_panel_diff(&host, cx);
                    }
                    cx.stop_propagation();
                }
            }));

        div()
            .h(px(44.0))
            .flex_none()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .child(source)
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.success)
                    .child(format!("+{additions}")),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.danger)
                    .child(format!("-{deletions}")),
            )
            .when(truncated, |row| {
                row.child(
                    div()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.warning)
                        .child(tr!("diff.truncated")),
                )
            })
            .child(div().flex_1())
            .child(refresh)
            .into_any_element()
    }

    fn render_right_panel_unified_diff(
        &self,
        snapshot: Arc<ReviewDiffSnapshot>,
        code_font_size: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if snapshot.files.is_empty() {
            return self
                .render_empty_message(
                    tr!("diff.no_changes"),
                    tr!("diff.no_changes_description"),
                    cx,
                )
                .into_any_element();
        }
        let theme = Theme::current(cx);
        let code = crate::md::code_theme::CodeTheme::from_theme(&theme);
        let sticky_header = self.render_right_panel_diff_sticky_header(&snapshot, cx);
        let entity = cx.entity().downgrade();
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .overflow_hidden()
            .bg(code.background())
            .child(
                list(self.diff_list_state.clone(), move |index, _window, cx| {
                    entity
                        .upgrade()
                        .map(|entity| {
                            entity.update(cx, |this, cx| {
                                this.render_right_panel_diff_line(index, code_font_size, cx)
                            })
                        })
                        .unwrap_or_else(|| div().into_any_element())
                })
                .size_full(),
            )
            .when_some(sticky_header, |container, header| container.child(header))
            .child(scrollbar::vertical(
                &self.diff_list_state,
                &self.diff_scrollbar,
            ))
            .into_any_element()
    }

    fn render_right_panel_diff_sticky_header(
        &self,
        snapshot: &ReviewDiffSnapshot,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let scroll_top = self.diff_list_state.logical_scroll_top();
        let (header_index, next_header_index) = snapshot.file_headers_around(scroll_top.item_ix)?;
        let needs_sticky = header_index < scroll_top.item_ix
            || (header_index == scroll_top.item_ix && scroll_top.offset_in_item > px(0.));
        if !needs_sticky {
            return None;
        }

        let line = snapshot.lines.get(header_index)?;
        let file = snapshot.files.get(line.file_index)?;
        let top_offset = next_header_index
            .and_then(|next_header_index| {
                let bounds = self.diff_list_state.bounds_for_item(next_header_index)?;
                let viewport = self.diff_list_state.viewport_bounds();
                let y_in_viewport = bounds.origin.y - viewport.origin.y;
                (y_in_viewport < bounds.size.height).then_some(y_in_viewport - bounds.size.height)
            })
            .unwrap_or(px(0.));

        Some(
            div()
                .absolute()
                .top(top_offset)
                .left_0()
                .w_full()
                .child(self.render_right_panel_diff_file_header(header_index, file, true, cx))
                .into_any_element(),
        )
    }

    fn render_right_panel_diff_file_header(
        &self,
        index: usize,
        file: &crate::review_diff::File,
        sticky: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let code = crate::md::code_theme::CodeTheme::from_theme(&theme);
        let (parent_dirs, file_name) = super::files::split_breadcrumb_path(&file.path);
        let id_prefix = if sticky {
            "review-diff-sticky-file"
        } else {
            "review-diff-file"
        };
        let mut path_el = div()
            .id(SharedString::from(format!("{id_prefix}-path-{index}")))
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .overflow_hidden()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .font_weight(FontWeight::MEDIUM)
            .tooltip(Tooltip::text(file.path.clone()));
        if let Some(parent_dirs) = parent_dirs {
            path_el = path_el
                .child(
                    div()
                        .min_w_0()
                        .flex_shrink(1.0)
                        .truncate()
                        .text_color(theme.text_tertiary)
                        .child(parent_dirs),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(theme.text_tertiary)
                        .child(" / "),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(code.foreground())
                        .child(file_name),
                );
        } else {
            path_el = path_el.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(code.foreground())
                    .child(file_name),
            );
        }
        div()
            .id(SharedString::from(format!("{id_prefix}-{index}")))
            .w_full()
            .min_w_0()
            .h(px(REVIEW_DIFF_FILE_HEADER_HEIGHT))
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .border_b_1()
            .border_color(theme.border)
            .bg(code.active_line())
            .when(sticky, |header| header.block_mouse_except_scroll())
            .child(file_icon(file_icon_for_path(&file.path), 14.0))
            .child(path_el)
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.success)
                    .child(format!("+{}", file.additions)),
            )
            .child(
                div()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.danger)
                    .child(format!("-{}", file.deletions)),
            )
            .into_any_element()
    }

    fn render_right_panel_diff_line(
        &self,
        index: usize,
        code_font_size: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(snapshot) = self.diff_snapshot.as_ref() else {
            return div().into_any_element();
        };
        let Some(line) = snapshot.lines.get(index) else {
            return div().into_any_element();
        };
        let Some(file) = snapshot.files.get(line.file_index) else {
            return div().into_any_element();
        };
        let theme = Theme::current(cx);
        let code = crate::md::code_theme::CodeTheme::from_theme(&theme);
        let code_family = crate::theme::Fonts::code_family(cx);
        let mut style = DiffRowStyle::review(code_font_size);
        if let Some(walk) = &self.review_walk {
            let finding = &walk.review.findings[walk.current];
            style.finding = line.new_line == Some(finding.line) && file.path == finding.path;
        }
        // Chrome rows keep their gutters flush with the code rows'.
        let gutter_width = DIFF_EDGE_WIDTH + style.gutter_width();

        match &line.kind {
            crate::review_diff::LineKind::FileHeader => {
                self.render_right_panel_diff_file_header(index, file, false, cx)
            }
            crate::review_diff::LineKind::Gap(gap) => {
                let expandable = gap.is_expandable();
                let chunked = gap.count() > crate::review_diff::DEFAULT_EXPANSION_LINE_COUNT as u32;
                let directions = review_diff_gap_directions(gap.position, chunked);
                let two_directions = directions.len() > 1;
                let gutter = div()
                    .w(px(gutter_width))
                    .h_full()
                    .flex_none()
                    .flex()
                    .when(two_directions, |gutter| gutter.flex_col())
                    .border_r_1()
                    .border_color(theme.border)
                    .bg(code.active_line())
                    .when(expandable, |mut gutter| {
                        for (button_index, direction) in directions.iter().copied().enumerate() {
                            gutter = gutter.child(self.render_right_panel_diff_gap_action(
                                index,
                                gap.id,
                                direction,
                                review_diff_gap_icon_path(direction),
                                review_diff_gap_tooltip(direction),
                                two_directions,
                                two_directions && button_index == 0,
                                cx,
                            ));
                        }
                        gutter
                    });
                let label_focus =
                    self.control_focus(format!("right-panel-diff-gap-{}-label", gap.id), cx);
                let label = div()
                    .id(SharedString::from(format!(
                        "right-panel-diff-gap-{}-label",
                        gap.id
                    )))
                    .track_focus(&label_focus)
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .bg(code.active_line())
                    .child(tr!("diff.unmodified_lines", count = gap.count()))
                    .when(expandable, |label| {
                        label
                            .tab_index(0)
                            .cursor_default()
                            .focus_visible(|style| style.border_1().border_color(theme.accent))
                            .hover(|style| {
                                style
                                    .bg(theme.overlay_strong)
                                    .text_color(theme.text_secondary)
                            })
                            .active(|style| style.bg(code.active_line()))
                            .tooltip(Tooltip::text(tr!("diff.expand_context")))
                            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                                let direction = if event.modifiers().shift {
                                    crate::review_diff::ExpansionDirection::All
                                } else {
                                    crate::review_diff::ExpansionDirection::Both
                                };
                                this.expand_right_panel_diff_gap(index, direction, cx);
                                cx.stop_propagation();
                            }))
                            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    let direction = if event.keystroke.modifiers.shift {
                                        crate::review_diff::ExpansionDirection::All
                                    } else {
                                        crate::review_diff::ExpansionDirection::Both
                                    };
                                    this.expand_right_panel_diff_gap(index, direction, cx);
                                    cx.stop_propagation();
                                }
                            }))
                    });
                div()
                    .h(px(32.0))
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(code.line_number())
                    .child(gutter)
                    .child(label)
                    .into_any_element()
            }
            crate::review_diff::LineKind::HunkHeader => div()
                .min_h(px(24.0))
                .w_full()
                .min_w_0()
                .flex()
                .items_stretch()
                .font_family(code_family)
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(px(16.0))
                .text_color(code.line_number())
                .bg(code.active_line())
                .child(
                    div()
                        .w(px(gutter_width))
                        .min_h(px(24.0))
                        .self_stretch()
                        .flex_none(),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .min_w_0()
                        .flex_1()
                        .px(px(12.0))
                        .py(px(4.0))
                        .flex()
                        .items_start()
                        .overflow_hidden()
                        .whitespace_normal()
                        .child(line.content.clone()),
                )
                .into_any_element(),
            crate::review_diff::LineKind::Meta => div()
                .min_h(px(24.0))
                .w_full()
                .min_w_0()
                .flex()
                .items_stretch()
                .font_family(code_family)
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(px(16.0))
                .text_color(code.line_number())
                .child(
                    div()
                        .w(px(gutter_width))
                        .min_h(px(24.0))
                        .self_stretch()
                        .flex_none(),
                )
                .child(
                    div()
                        .min_h(px(24.0))
                        .min_w_0()
                        .flex_1()
                        .py(px(4.0))
                        .overflow_hidden()
                        .whitespace_normal()
                        .pr(px(10.0))
                        .child(line.content.clone()),
                )
                .into_any_element(),
            crate::review_diff::LineKind::Context
            | crate::review_diff::LineKind::Addition
            | crate::review_diff::LineKind::Deletion => render_diff_code_row(
                line,
                index,
                "review-diff",
                &self.diff_selection,
                style,
                &code_family,
                &theme,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_right_panel_diff_gap_action(
        &self,
        line_index: usize,
        gap_id: u64,
        direction: crate::review_diff::ExpansionDirection,
        icon_path: &'static str,
        tooltip: String,
        compact_half: bool,
        border_bottom: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let direction_name = match direction {
            crate::review_diff::ExpansionDirection::Start => "start",
            crate::review_diff::ExpansionDirection::End => "end",
            crate::review_diff::ExpansionDirection::Both => "both",
            crate::review_diff::ExpansionDirection::All => "all",
        };
        let focus = self.control_focus(
            format!("right-panel-diff-gap-{gap_id}-button-{direction_name}"),
            cx,
        );
        div()
            .id(SharedString::from(format!(
                "right-panel-diff-gap-{gap_id}-button-{direction_name}"
            )))
            .track_focus(&focus)
            .tab_index(0)
            .w_full()
            .h_full()
            .min_w_0()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .cursor_default()
            .when(compact_half, |button| button.h(px(16.0)).flex_none())
            .when(border_bottom, |button| {
                button.border_b_1().border_color(theme.border)
            })
            .focus_visible(|style| style.border_1().border_color(theme.accent))
            .hover(|style| style.bg(theme.overlay_strong))
            .active(|style| style.bg(theme.overlay))
            .tooltip(Tooltip::text(tooltip))
            .child(icon(icon_path, 11.0, theme.text_tertiary))
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                let direction = if event.modifiers().shift {
                    crate::review_diff::ExpansionDirection::All
                } else {
                    direction
                };
                this.expand_right_panel_diff_gap(line_index, direction, cx);
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    let direction = if event.keystroke.modifiers.shift {
                        crate::review_diff::ExpansionDirection::All
                    } else {
                        direction
                    };
                    this.expand_right_panel_diff_gap(line_index, direction, cx);
                    cx.stop_propagation();
                }
            }))
    }

    fn expand_right_panel_diff_gap(
        &mut self,
        line_index: usize,
        direction: crate::review_diff::ExpansionDirection,
        cx: &mut Context<Self>,
    ) {
        let expansion = self
            .diff_snapshot
            .as_mut()
            .and_then(|snapshot| Arc::make_mut(snapshot).expand_gap(line_index, direction));
        let Some(expansion) = expansion else {
            return;
        };
        self.diff_list_state
            .splice(line_index..line_index + 1, expansion.replacement_count);
        let code_font_size = self.diff_code_font_size(Some(cx));
        self.seed_diff_row_hints(
            line_index..line_index + expansion.replacement_count,
            code_font_size,
        );
        cx.notify();
    }

    /// One listener set covers every selectable code line registered while
    /// the virtualized Review list paints this frame.
    fn right_panel_diff_selection_input(&self) -> impl IntoElement {
        let selection = self.diff_selection.clone();
        let scroll = md::render::SelectionScroll::List(self.diff_list_state.clone());
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                md::render::install_selection_input_with_scroll(
                    window,
                    &selection,
                    None,
                    Some(scroll.clone()),
                )
            },
        )
        .absolute()
        .w(px(0.0))
        .h(px(0.0))
    }

    fn render_right_panel_diff_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let focus = self.control_focus("right-panel-diff-tree", cx);
        let tree_focused = focus.is_focused(window);
        let entity = cx.entity().downgrade();
        div()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(44.0))
                    .flex_none()
                    .px(px(8.0))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TextField::new("right-panel-diff-filter", self.diff_filter.clone())
                            .icon("icons/search.svg", 13.0)
                            .w_full(),
                    ),
            )
            .child(
                div()
                    .id("right-panel-diff-tree")
                    .track_focus(&focus)
                    .tab_index(0)
                    .key_context("ReviewDiffTree")
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .focus_visible(|style| style.border_1().border_color(theme.accent))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        this.right_panel_diff_tree_key_down(event, window, cx)
                    }))
                    .child(
                        list(
                            self.diff_tree_list_state.clone(),
                            move |index, _window, cx| {
                                entity
                                    .upgrade()
                                    .map(|entity| {
                                        entity.update(cx, |this, cx| {
                                            this.render_right_panel_diff_tree_row(
                                                index,
                                                tree_focused,
                                                cx,
                                            )
                                        })
                                    })
                                    .unwrap_or_else(|| div().into_any_element())
                            },
                        )
                        .size_full()
                        .py(px(4.0)),
                    )
                    .child(scrollbar::vertical(
                        &self.diff_tree_list_state,
                        &self.diff_tree_scrollbar,
                    )),
            )
    }

    fn render_right_panel_diff_tree_row(
        &self,
        index: usize,
        tree_focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.diff_tree_rows.borrow().get(index).cloned() else {
            return div().h(px(30.0)).into_any_element();
        };
        let theme = Theme::current(cx);
        let cursor = tree_focused && self.diff_tree_cursor == Some(index);
        match row {
            ReviewDiffTreeRow::Directory {
                path,
                name,
                depth,
                expanded,
            } => div()
                .w_full()
                .h(px(30.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .child(
                    div()
                        .id(SharedString::from(format!("review-diff-directory-{path}")))
                        .h(px(26.0))
                        .flex_1()
                        .min_w_0()
                        .pl(px(7.0 + depth as f32 * 14.0))
                        .pr(px(7.0))
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_default()
                        .when(cursor, |row| row.bg(theme.overlay_strong))
                        .when(!cursor, |row| row.hover(|row| row.bg(theme.overlay)))
                        .child(icon(
                            if expanded {
                                "icons/chevron-down.svg"
                            } else {
                                "icons/chevron-right.svg"
                            },
                            10.0,
                            theme.text_ghost,
                        ))
                        .child(icon("icons/folder.svg", 13.0, theme.text_tertiary))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_size(sp(SMALL_UI_FONT_SIZE))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(name),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let focus = this.control_focus("right-panel-diff-tree", cx);
                            focus.focus(window, cx);
                            this.diff_tree_cursor = Some(index);
                            this.toggle_diff_directory(path.clone(), cx);
                        })),
                )
                .into_any_element(),
            ReviewDiffTreeRow::File { file_index, depth } => {
                let Some(snapshot) = self.diff_snapshot.as_ref() else {
                    return div().h(px(30.0)).into_any_element();
                };
                let Some(file) = snapshot.files.get(file_index) else {
                    return div().h(px(30.0)).into_any_element();
                };
                let path = file.path.clone();
                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                let selected = self.diff_selected_file == Some(file_index);
                let (status, status_color) = match file.status {
                    crate::review_diff::FileStatus::Added => ("A", theme.success),
                    crate::review_diff::FileStatus::Deleted => ("D", theme.danger),
                    crate::review_diff::FileStatus::Binary => ("B", theme.warning),
                    crate::review_diff::FileStatus::Modified => ("M", theme.warning),
                };
                div()
                    .w_full()
                    .h(px(30.0))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("review-diff-tree-file-{path}")))
                            .h(px(26.0))
                            .flex_1()
                            .min_w_0()
                            .pl(px(23.0 + depth as f32 * 14.0))
                            .pr(px(7.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_default()
                            .when(selected && cursor, |row| row.bg(theme.overlay_strong))
                            .when(selected ^ cursor, |row| row.bg(theme.overlay))
                            .when(!selected && !cursor, |row| {
                                row.hover(|row| row.bg(theme.overlay))
                            })
                            .child(file_icon(file_icon_for_path(&path), 13.0))
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "review-diff-tree-file-path-{file_index}"
                                    )))
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .text_color(if selected {
                                        theme.text
                                    } else {
                                        theme.text_secondary
                                    })
                                    .tooltip(Tooltip::text(path.clone()))
                                    .child(name),
                            )
                            .child(
                                div()
                                    .w(px(18.0))
                                    .h(px(18.0))
                                    .flex_none()
                                    .rounded(px(4.0))
                                    .border_1()
                                    .border_color(status_color.opacity(0.65))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(status_color)
                                    .child(status),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let focus = this.control_focus("right-panel-diff-tree", cx);
                                focus.focus(window, cx);
                                this.diff_tree_cursor = Some(index);
                                this.select_diff_file(file_index, cx);
                            })),
                    )
                    .into_any_element()
            }
        }
    }

    fn review_diff_source_label(
        &self,
        source: ReviewDiffSource,
        latest_turn: Option<ReviewDiffSource>,
    ) -> String {
        match source {
            ReviewDiffSource::LastTurn { .. } if latest_turn == Some(source) => {
                tr!("diff.source_last_turn")
            }
            ReviewDiffSource::LastTurn { turn_count, .. } => {
                tr!("diff.source_turn", turn = turn_count)
            }
            ReviewDiffSource::Uncommitted => tr!("diff.source_uncommitted"),
            ReviewDiffSource::Unstaged => tr!("diff.source_unstaged"),
            ReviewDiffSource::Staged => tr!("diff.source_staged"),
            ReviewDiffSource::Committed => tr!("diff.source_committed"),
            ReviewDiffSource::Branch => tr!("diff.source_branch"),
        }
    }

    pub(super) fn set_diff_source(
        &mut self,
        source: ReviewDiffSource,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        self.open_diff(source, None, host, cx)
    }

    fn open_diff(
        &mut self,
        source: ReviewDiffSource,
        walk: Option<ReviewWalk>,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        self.review_walk = walk;
        self.diff_reveal_path = None;
        if self.diff_source != source {
            self.diff_selection.clear();
            self.diff_source = source;
            self.diff_snapshot = None;
            self.diff_error = None;
            self.diff_selected_file = None;
            self.diff_expanded_paths.clear();
            self.diff_tree_cursor = None;
            self.diff_tree_rows.borrow_mut().clear();
            self.diff_tree_scrollbar.reset();
            self.diff_tree_list_state.reset(0);
            self.reset_diff_list_for_snapshot(host.code_font_size);
        } else {
            self.reveal_finding();
        }
        self.open_surface(RightPanelSurface::Diff, host, cx)
    }

    pub(super) fn open_turn_diff(
        &mut self,
        session_id: Uuid,
        turn_id: Uuid,
        turn_count: usize,
        reveal_path: Option<String>,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        self.review_walk = None;
        self.diff_source = ReviewDiffSource::LastTurn {
            session_id,
            turn_id,
            turn_count,
        };
        self.diff_selection.clear();
        self.diff_snapshot = None;
        self.diff_selected_file = None;
        self.diff_reveal_path = reveal_path;
        self.open_surface(RightPanelSurface::Diff, host, cx)
    }

    /// Captures one stable Git range and turns it into render-ready rows. Git,
    /// patch parsing, and syntax tokenization all stay off the UI thread; the
    /// generation check prevents an old source or session from landing late.
    pub(super) fn refresh_right_panel_diff(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = host.selected_session else {
            self.diff_selection.clear();
            self.diff_snapshot = None;
            self.diff_loading = false;
            self.diff_error = Some(tr!("diff.unavailable"));
            return;
        };
        let Some(project_path) = host.workspace_path.clone() else {
            self.diff_selection.clear();
            self.diff_snapshot = None;
            self.diff_loading = false;
            self.diff_error = Some(tr!("diff.unavailable"));
            return;
        };

        self.diff_generation = self.diff_generation.wrapping_add(1);
        let generation = self.diff_generation;
        let source = self.diff_source;
        let had_snapshot = self.diff_snapshot.is_some();
        let previous_directories = self
            .diff_snapshot
            .as_ref()
            .map_or_else(HashSet::new, |snapshot| {
                review_diff_directory_paths(&snapshot.files)
            });
        let selected_path = self.diff_selected_file.and_then(|index| {
            self.diff_snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.files.get(index))
                .map(|file| file.path.clone())
        });
        self.diff_loading = true;
        self.diff_error = None;
        cx.notify();

        let findings = self.review_walk.as_ref().map_or_else(Vec::new, |walk| {
            walk.review
                .findings
                .iter()
                .map(|finding| (finding.path.clone(), finding.line))
                .collect::<Vec<_>>()
        });
        let workspace = raku_client::WorkspaceClient::new(self.daemon.client());
        cx.spawn(async move |panel, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let project_path = project_path.clone();
                    async move {
                        match workspace.request(
                            raku_client::WorkspaceOperation::CollectReviewDiff {
                                cwd: project_path,
                                source: crate::review_diff::wire_source(source),
                            },
                        )? {
                            raku_client::WorkspaceResult::ReviewDiff { data } => {
                                Ok(crate::review_diff::parse_with_findings(
                                    source,
                                    &data.numstat,
                                    &data.patch,
                                    data.complete_context,
                                    &findings,
                                ))
                            }
                            _ => anyhow::bail!("the daemon returned an invalid diff response"),
                        }
                    }
                })
                .await;
            panel
                .update(cx, |panel, cx| {
                    let Some(host) = panel.host_context(cx) else {
                        return;
                    };
                    let still_current = host.selected_session == Some(session_id)
                        && panel.diff_generation == generation
                        && panel.diff_source == source
                        && host
                            .workspace_path
                            .as_deref()
                            .is_some_and(|path| path == project_path);
                    if !still_current {
                        return;
                    }

                    panel.diff_loading = false;
                    match result {
                        Ok(snapshot) => {
                            panel.diff_selection.clear();
                            let directories = review_diff_directory_paths(&snapshot.files);
                            if had_snapshot {
                                panel
                                    .diff_expanded_paths
                                    .retain(|path| directories.contains(path));
                                panel
                                    .diff_expanded_paths
                                    .extend(directories.difference(&previous_directories).cloned());
                            } else {
                                panel.diff_expanded_paths = directories;
                            }
                            panel.diff_selected_file = selected_path
                                .as_deref()
                                .and_then(|path| {
                                    snapshot.files.iter().position(|file| file.path == path)
                                })
                                .or_else(|| (!snapshot.files.is_empty()).then_some(0));
                            let reveal = panel.diff_reveal_path.take().and_then(|path| {
                                snapshot.files.iter().position(|file| file.path == path)
                            });
                            panel.diff_snapshot = Some(Arc::new(snapshot));
                            panel.diff_error = None;
                            panel.reset_diff_list_for_snapshot(host.code_font_size);
                            if let Some(file_index) = reveal {
                                panel.select_diff_file(file_index, cx);
                            }
                            panel.reveal_finding();
                            panel.sync_diff_tree_rows(cx);
                        }
                        Err(error) => {
                            let message = error.to_string();
                            if panel.diff_snapshot.is_some() {
                                panel.reveal_finding();
                                panel.emit_effects(
                                    RightPanelEffects {
                                        toast: Some(tr!("diff.refresh_failed", error = message)),
                                        ..Default::default()
                                    },
                                    cx,
                                );
                            } else {
                                panel.diff_error = Some(message);
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    pub(super) fn sync_diff_tree_rows(&mut self, cx: &mut Context<Self>) {
        let filter = self.diff_filter.read(cx).content().to_owned();
        let previous_cursor_row = self
            .diff_tree_cursor
            .and_then(|index| self.diff_tree_rows.borrow().get(index).cloned());
        let rows = self
            .diff_snapshot
            .as_ref()
            .map_or_else(Vec::new, |snapshot| {
                review_diff_tree_rows(&snapshot.files, &self.diff_expanded_paths, &filter)
            });
        let cursor = previous_cursor_row
            .as_ref()
            .and_then(|previous| {
                rows.iter().position(|row| match (previous, row) {
                    (
                        ReviewDiffTreeRow::Directory { path: left, .. },
                        ReviewDiffTreeRow::Directory { path: right, .. },
                    ) => left == right,
                    (
                        ReviewDiffTreeRow::File {
                            file_index: left, ..
                        },
                        ReviewDiffTreeRow::File {
                            file_index: right, ..
                        },
                    ) => left == right,
                    _ => false,
                })
            })
            .or_else(|| {
                self.diff_selected_file.and_then(|selected| {
                    rows.iter().position(|row| {
                        matches!(
                            row,
                            ReviewDiffTreeRow::File { file_index, .. } if *file_index == selected
                        )
                    })
                })
            })
            .or_else(|| (!rows.is_empty()).then_some(0));
        let row_count = rows.len();
        *self.diff_tree_rows.borrow_mut() = rows;
        self.diff_tree_cursor = cursor;
        self.diff_tree_list_state
            .reset_with_uniform_height(row_count, px(30.0));
    }

    fn toggle_diff_directory(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.diff_expanded_paths.remove(&path) {
            self.diff_expanded_paths.insert(path);
        }
        self.sync_diff_tree_rows(cx);
        cx.notify();
    }

    fn select_diff_file(&mut self, file_index: usize, cx: &mut Context<Self>) {
        self.diff_selected_file = Some(file_index);
        if let Some(line) = self
            .diff_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.files.get(file_index))
            .and_then(|file| file.diff_line)
        {
            // `scroll_to_reveal_item` bottom-aligns targets below the viewport,
            // which can reveal only the file header and leave its diff body
            // off-screen. A tree selection is an explicit jump, so top-anchor
            // the header and expose the content immediately below it.
            self.diff_list_state.scroll_to(gpui::ListOffset {
                item_ix: line,
                offset_in_item: px(0.0),
            });
        }
        cx.notify();
    }

    fn right_panel_diff_tree_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rows = self.diff_tree_rows.borrow().clone();
        if rows.is_empty() {
            return;
        }
        let current = self
            .diff_tree_cursor
            .filter(|index| *index < rows.len())
            .unwrap_or(0);
        let key = event.keystroke.key.as_str();
        let target = match key {
            "up" => Some(current.saturating_sub(1)),
            "down" => Some((current + 1).min(rows.len() - 1)),
            "home" => Some(0),
            "end" => Some(rows.len() - 1),
            "left" => match &rows[current] {
                ReviewDiffTreeRow::Directory {
                    path,
                    expanded: true,
                    ..
                } => {
                    self.toggle_diff_directory(path.clone(), cx);
                    None
                }
                ReviewDiffTreeRow::Directory { depth, .. }
                | ReviewDiffTreeRow::File { depth, .. } => {
                    rows[..current].iter().rposition(|row| {
                        matches!(
                            row,
                            ReviewDiffTreeRow::Directory {
                                depth: parent_depth,
                                ..
                            } if *parent_depth < *depth
                        )
                    })
                }
            },
            "right" => match &rows[current] {
                ReviewDiffTreeRow::Directory {
                    path,
                    expanded: false,
                    ..
                } => {
                    self.toggle_diff_directory(path.clone(), cx);
                    None
                }
                ReviewDiffTreeRow::Directory { depth, .. }
                    if rows.get(current + 1).is_some_and(|row| match row {
                        ReviewDiffTreeRow::Directory {
                            depth: child_depth, ..
                        }
                        | ReviewDiffTreeRow::File {
                            depth: child_depth, ..
                        } => child_depth > depth,
                    }) =>
                {
                    Some(current + 1)
                }
                _ => None,
            },
            "enter" | "space" => {
                match &rows[current] {
                    ReviewDiffTreeRow::Directory { path, .. } => {
                        self.toggle_diff_directory(path.clone(), cx)
                    }
                    ReviewDiffTreeRow::File { file_index, .. } => {
                        self.select_diff_file(*file_index, cx)
                    }
                }
                None
            }
            _ => return,
        };
        if let Some(target) = target {
            self.diff_tree_cursor = Some(target);
            self.diff_tree_list_state.scroll_to_reveal_item(target);
            cx.notify();
        }
        cx.stop_propagation();
    }
}

pub(super) struct ReviewWalk {
    review: Rc<code_review::Review>,
    current: usize,
    line_visible: bool,
}

impl Raku {
    pub(in crate::app) fn open_review_findings(
        &mut self,
        review: Rc<code_review::Review>,
        current: usize,
        cx: &mut Context<Self>,
    ) {
        let host = self.right_panel_context();
        let effects = self.right_panel.update(cx, |panel, cx| {
            // A review turn often makes no edits. Use the full branch and
            // working tree instead of that turn's empty checkpoint.
            let walk = ReviewWalk {
                review,
                current,
                line_visible: false,
            };
            panel.open_diff(ReviewDiffSource::Branch, Some(walk), &host, cx)
        });
        self.apply_right_panel_effects(effects, cx);
    }
}

fn finding_position(
    snapshot: &ReviewDiffSnapshot,
    path: &str,
    line: u32,
) -> Option<(usize, Option<usize>)> {
    let file = snapshot.files.iter().position(|file| file.path == path)?;
    let header = snapshot.files[file].diff_line?;
    let target = snapshot
        .lines
        .iter()
        .enumerate()
        .skip(header)
        .take_while(|(_, row)| row.file_index == file)
        .find(|(_, row)| row.new_line == Some(line))
        .map(|(index, _)| index);
    Some((file, target))
}

impl RightPanel {
    fn reveal_finding(&mut self) {
        let (Some(walk), Some(snapshot)) = (&mut self.review_walk, &self.diff_snapshot) else {
            return;
        };
        let finding = &walk.review.findings[walk.current];
        let position = finding_position(snapshot, &finding.path, finding.line);
        walk.line_visible = matches!(position, Some((_, Some(_))));
        if let Some((file, line)) = position {
            // Leave context above the target without scrolling into a
            // preceding file. Fall back to the file when the line is gone.
            let header = snapshot.files[file].diff_line.unwrap_or_default();
            self.diff_selected_file = Some(file);
            self.diff_list_state.scroll_to(ListOffset {
                item_ix: line.map_or(header, |line| line.saturating_sub(3).max(header)),
                offset_in_item: px(0.),
            });
        }
    }

    fn render_review_walk(&self, cx: &mut Context<Self>) -> Option<Div> {
        let walk = self.review_walk.as_ref()?;
        let theme = Theme::current(cx);
        let finding = &walk.review.findings[walk.current];
        let count = walk.review.findings.len();
        let location = format!(
            "{}:{} · {}/{}",
            finding.path,
            finding.line,
            walk.current + 1,
            count
        );
        let mut row = div()
            .flex_none()
            .flex()
            .items_center()
            .px(px(12.))
            .py(px(8.))
            .gap(px(4.))
            .border_b_1()
            .border_color(theme.border)
            .text_color(theme.text)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_secondary)
                            .child(location),
                    )
                    .child(
                        div()
                            .whitespace_normal()
                            .text_size(sp(13.))
                            .child(finding.title.clone()),
                    )
                    .when(
                        !walk.line_visible && !self.diff_loading && self.diff_snapshot.is_some(),
                        |d| {
                            d.child(
                                div()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("review.missing")),
                            )
                        },
                    ),
            );
        for (id, icon, label, step) in [
            (
                "review-prev",
                "icons/chevron-up.svg",
                tr!("review.previous"),
                -1isize,
            ),
            (
                "review-next",
                "icons/chevron-down.svg",
                tr!("review.next"),
                1,
            ),
            ("review-close", "icons/x.svg", tr!("review.close"), 0),
        ] {
            if count == 1 && step != 0 {
                continue;
            }
            let focus = self.control_focus(id, cx);
            row = row.child(
                icon_button(id, icon, theme)
                    .size(px(28.))
                    .flex_none()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .track_focus(&focus)
                    .tab_index(0)
                    .focus_visible(|s| s.border_color(theme.accent))
                    .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                    .on_activation(cx, move |this, _, cx| this.step_review(step, cx))
                    .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.modifiers.modified() {
                            return;
                        }
                        let delta = match e.keystroke.key.as_str() {
                            "up" | "left" => -1,
                            "down" | "right" => 1,
                            "escape" => 0,
                            _ => return,
                        };
                        this.step_review(delta, cx);
                        cx.stop_propagation();
                    })),
            );
        }
        Some(row)
    }

    fn step_review(&mut self, step: isize, cx: &mut Context<Self>) {
        if step == 0 {
            self.review_walk = None;
        } else if let Some(walk) = &mut self.review_walk {
            walk.current = (walk.current as isize + step)
                .rem_euclid(walk.review.findings.len() as isize)
                as usize;
            self.reveal_finding();
        }
        cx.notify();
    }
}

#[test]
fn code_review_walk_matches_new_lines_in_the_exact_file() {
    let snapshot = crate::review_diff::parse_collected(
        ReviewDiffSource::Branch,
        "1\t1\ta/file.rs\n1\t1\tb/file.rs\n",
        "diff --git a/a/file.rs b/a/file.rs\n@@ -1 +1 @@\n-old\n+one\n\
         diff --git a/b/file.rs b/b/file.rs\n@@ -1 +1 @@\n-old\n+two\n",
        true,
    );
    let (file, row) = finding_position(&snapshot, "b/file.rs", 1).unwrap();
    assert_eq!(file, 1);
    assert_eq!(snapshot.lines[row.unwrap()].content, "two");
    assert_eq!(finding_position(&snapshot, "file.rs", 1), None);
    assert_eq!(
        finding_position(&snapshot, "a/file.rs", 23),
        Some((0, None))
    );
}
