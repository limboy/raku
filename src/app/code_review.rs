//! Claude's ReportFindings calls and forked review results share a sheet.
//! Keep the original activity in provider order.
use super::*;
use crate::ui::ActivationExt;
use std::cell::OnceCell;

/// Cache failed parses too so malformed tool payloads are not reparsed every
/// frame.
pub(super) struct CachedReview {
    source: String,
    sheet: Option<Rc<Review>>,
}

pub(super) struct Review {
    pub findings: Vec<Finding>,
    effort: Option<String>,
    expanded: Cell<Option<usize>>,
}

pub(super) struct Finding {
    pub title: SharedString,
    pub path: String,
    pub line: u32,
    security: bool,
    outcome: Option<Outcome>,
    details: [String; 3],
    markdown: OnceCell<[MarkdownView; 3]>,
}

#[derive(serde::Deserialize)]
struct ReportFindings {
    level: Option<String>,
    findings: Vec<ReportedFinding>,
}

#[derive(serde::Deserialize)]
struct ReportedFinding {
    file: String,
    line: u32,
    #[serde(default)]
    short_summary: Option<String>,
    summary: String,
    #[serde(default)]
    failure_scenario: Option<String>,
    category: Option<String>,
    outcome: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Fixed,
    Skipped,
    NoChange,
}

impl Outcome {
    fn label(self) -> String {
        match self {
            Self::Fixed => tr!("review.fixed"),
            Self::Skipped => tr!("review.skipped"),
            Self::NoChange => tr!("review.no_change"),
        }
    }
}

fn clean_report_path(raw: &str) -> Option<&str> {
    let mut path = raw.trim();
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    if path.is_empty() || path.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return None;
    }
    Some(path)
}

fn normalize_effort(effort: Option<String>) -> Option<String> {
    let mut effort = effort?.trim().to_owned();
    if effort.is_empty() {
        return None;
    }
    if let Some(first) = effort.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    Some(effort)
}

impl Finding {
    fn from_report(item: ReportedFinding) -> Option<Self> {
        let path = clean_report_path(&item.file)?;
        if item.line == 0 {
            return None;
        }
        // Claude embeds the proposed fix in summary. Keep the whole
        // explanation if it didn't supply a separate fix.
        let (problem, fix) = item
            .summary
            .rsplit_once("Fix: ")
            .filter(|(problem, fix)| !problem.trim().is_empty() && !fix.trim().is_empty())
            .unwrap_or((&item.summary, ""));
        // Forked reviews can omit short_summary. Keep the full summary in
        // the details even when its first sentence supplies the title.
        let short_summary = item.short_summary.unwrap_or_default();
        let title = if short_summary.trim().is_empty() {
            reasoning_headline(problem, false)?.replace('`', "")
        } else {
            short_summary.trim().to_owned()
        };
        let outcome = match item.outcome.as_deref() {
            Some("fixed") => Some(Outcome::Fixed),
            Some("skipped") => Some(Outcome::Skipped),
            Some("no_change_needed" | "no_change") => Some(Outcome::NoChange),
            _ => None,
        };
        Some(Self {
            title: title.into(),
            path: path.to_owned(),
            line: item.line,
            security: item.category.as_deref() == Some("security"),
            outcome,
            details: [
                problem.trim().into(),
                item.failure_scenario.unwrap_or_default().trim().into(),
                fix.trim().into(),
            ],
            markdown: OnceCell::new(),
        })
    }
}

impl Review {
    fn from_report(source: &str) -> Option<Self> {
        Self::from_findings(serde_json::from_str(source).ok()?)
    }

    fn from_skill_result(source: &str, level: Option<String>) -> Option<Self> {
        // The CLI may provide the fork's result directly or wrap it in
        // a tool_result containing a completion notice and a Result line.
        let text = source.trim();
        let body = text
            .strip_prefix("Result:")
            .or_else(|| text.split_once("\nResult:").map(|(_, body)| body))
            .map_or(text, str::trim);
        let json = match body.strip_prefix("```") {
            Some(fenced) => {
                let (tag, rest) = match fenced.split_once('\n') {
                    Some((header, rest)) => (header.trim(), rest),
                    None => ("", fenced),
                };
                if !tag.is_empty() && !tag.eq_ignore_ascii_case("json") {
                    return None;
                }
                rest.rsplit_once("```")?.0.trim()
            }
            None => body,
        };
        Self::from_findings(ReportFindings {
            level,
            findings: serde_json::from_str(json).ok()?,
        })
    }

    fn from_findings(report: ReportFindings) -> Option<Self> {
        // Claude's native tool accepts up to 32 findings per report.
        if report.findings.len() > 32 {
            return None;
        }
        Some(Self {
            findings: report
                .findings
                .into_iter()
                .map(Finding::from_report)
                .collect::<Option<_>>()?,
            effort: normalize_effort(report.level),
            expanded: Cell::new(None),
        })
    }

    fn fix_submission(&self, only: Option<usize>) -> ComposerSubmission {
        let mut submission = ComposerSubmission::plain(self.fix_prompt(only));
        if only.is_none() {
            submission.display_content = Some(tr!("review.fix_all_display"));
        }
        submission
    }

    fn fix_prompt(&self, only: Option<usize>) -> String {
        let mut request = if only.is_some() {
            tr!("review.request_one")
        } else {
            tr!("review.request_all")
        };
        for (index, finding) in self.findings.iter().enumerate() {
            if finding.outcome.is_none() && only.is_none_or(|selected| selected == index) {
                request.push_str(&format!(
                    "\n\n- `{}:{}` — {}",
                    finding.path, finding.line, finding.title
                ));
            }
        }
        request
    }
}

impl CachedReview {
    fn activity_source(activity: &ActivityItem) -> Option<&str> {
        if !activity.is_review_report() || !activity.complete || activity.failed {
            return None;
        }
        if activity.is_review_skill() {
            activity.output.as_deref()
        } else {
            activity.arguments.as_deref()
        }
    }

    fn from_activity(
        activity: &ActivityItem,
        source: &str,
        session: &AgentSession,
        block_index: usize,
    ) -> Self {
        let review = if activity.is_review_skill() {
            let level = session
                .transcript_blocks
                .get(block_index)
                .and_then(|block| block.turn_id)
                .and_then(|id| session.turns.iter().find(|turn| turn.id == id))
                .and_then(|turn| turn.reasoning_effort.clone());
            Review::from_skill_result(source, level)
        } else {
            Review::from_report(source)
        };
        Self {
            source: source.to_owned(),
            sheet: review.map(Rc::new),
        }
    }

    fn for_activity(
        cache: &mut HashMap<Uuid, Self>,
        session: &AgentSession,
        block_index: usize,
        activity: &ActivityItem,
    ) -> Option<Rc<Review>> {
        let source = Self::activity_source(activity)?;
        if cache
            .get(&activity.id)
            .is_none_or(|entry| entry.source != source)
        {
            cache.insert(
                activity.id,
                Self::from_activity(activity, source, session, block_index),
            );
        }
        cache.get(&activity.id)?.sheet.clone()
    }
}

fn strip_markdown_link_targets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(mid) = after_open.find("](") {
            let label = &after_open[..mid];
            let after_paren = &after_open[mid + 2..];
            if !label.contains('\n')
                && let Some(close) = after_paren.find(')')
                && !after_paren[..close].contains(['\n', '('])
            {
                let target = &after_paren[..close];
                out.push_str(label);
                let clean_label = label.trim_matches([' ', '*', '_', '`']);
                if !clean_label.contains(':')
                    && !clean_label.contains(' ')
                    && let Some((_, frag)) = target.rsplit_once("#L")
                {
                    let digits = frag.bytes().take_while(u8::is_ascii_digit).count();
                    if digits > 0 {
                        out.push(':');
                        out.push_str(&frag[..digits]);
                    }
                }
                rest = &after_paren[close + 1..];
                continue;
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn parse_leading_location(text: &str) -> Option<(&str, u32, u32)> {
    let trimmed = text.trim_start_matches([' ', '*', '_', '`']);
    let (raw_path, suffix) = trimmed.split_once(':')?;
    let trimmed_path = raw_path.trim_end_matches(['*', '_', '`']);
    let path = trimmed_path.strip_prefix("./").unwrap_or(trimmed_path);
    if path.is_empty() || path.contains(char::is_whitespace) {
        return None;
    }
    let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
    let start = suffix[..digits].parse::<u32>().ok()?;
    if start == 0 {
        return None;
    }
    let rest = &suffix[digits..];
    let end = rest
        .strip_prefix('-')
        .or_else(|| rest.strip_prefix('–'))
        .and_then(|after| {
            let after = after.strip_prefix('L').unwrap_or(after);
            let end_digits = after.bytes().take_while(u8::is_ascii_digit).count();
            after[..end_digits].parse::<u32>().ok()
        })
        .filter(|&end| end >= start)
        .unwrap_or(start);
    Some((path, start, end))
}

fn extract_bullet_location(body: &str) -> Option<(&str, u32, u32)> {
    if let Some(loc) = parse_leading_location(body) {
        return Some(loc);
    }
    // Also accept "**Title** (`path/to/file:42`): ..." where the location
    // appears parenthesized right after the finding title.
    let mut rest = body;
    while let Some(open) = rest.find('(') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(')') else {
            break;
        };
        if let Some(loc) = parse_leading_location(&after[..close]) {
            return Some(loc);
        }
        rest = &after[close + 1..];
    }
    None
}

impl Review {
    // Claude rewrites titles and summaries when it forwards a fork's findings
    // to ReportFindings. Compare the cited locations, including multiplicity.
    fn locations(&self) -> Vec<(&str, u32)> {
        let mut locations = self
            .findings
            .iter()
            .map(|f| (f.path.as_str(), f.line))
            .collect::<Vec<_>>();
        locations.sort_unstable();
        locations
    }

    fn contains_location(&self, path: &str, start: u32, end: u32) -> bool {
        self.findings.iter().any(|finding| {
            (start..=end).contains(&finding.line)
                && (finding.path == path
                    || (!path.contains('/') && finding.path.rsplit('/').next() == Some(path)))
        })
    }

    pub(super) fn repeats_findings(&self, message: &Message) -> bool {
        if self.findings.is_empty()
            || message.streaming
            || message.error.is_some()
            || message.speaker.is_some()
            || !message.attachments.is_empty()
        {
            return false;
        }
        let text = super::follow_up::split_follow_up(message.visible_content()).0;
        // Keep replies containing code blocks or runnable commands visible.
        if text.contains("```") || text.contains("~~~") {
            return false;
        }
        // Match a list of findings, not a passing mention of a reviewed file.
        // Every bullet location must already appear in the sheet; an unknown
        // location, unrelated list item, or substantial extra prose means the
        // answer contains something new.
        let mut matched_count = 0usize;
        let mut extra_prose_lines = 0usize;
        let mut extra_prose_chars = 0usize;
        let mut in_finding_item = false;
        for raw_line in text.lines() {
            let indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
            let plain = strip_markdown_link_targets(raw_line.trim());
            let line = plain.trim();
            if line.is_empty() {
                in_finding_item = false;
                continue;
            }
            let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
            let body = if rest.len() < line.len() {
                rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))
            } else {
                line.strip_prefix("- ").or_else(|| line.strip_prefix("* "))
            };
            if let Some(body) = body {
                if let Some((path, start, end)) = extract_bullet_location(body) {
                    if !self.contains_location(path, start, end) {
                        return false;
                    }
                    matched_count += 1;
                    in_finding_item = true;
                    continue;
                }
                if !indented || !in_finding_item {
                    return false;
                }
                continue;
            }
            if indented && in_finding_item {
                continue;
            }
            in_finding_item = false;
            let is_heading = line.starts_with('#')
                || (line.starts_with("**")
                    && (line.ends_with("**") || line.ends_with("**:") || line.ends_with(":**"))
                    && line.len() > 4);
            if !is_heading {
                extra_prose_lines += 1;
                extra_prose_chars += line.chars().count();
                if extra_prose_lines > 3 || extra_prose_chars > 320 {
                    return false;
                }
            }
        }
        matched_count > 0
    }
}

/// Returns indices of assistant messages in the same completed turn whose
/// findings are repeated by the Claude review activity at `block_index`.
pub(super) fn repeated_review_messages_for_block(
    session: &AgentSession,
    cache: &mut HashMap<Uuid, CachedReview>,
    block_index: usize,
) -> Vec<usize> {
    if session.provider != ProviderKind::Claude {
        return Vec::new();
    }
    let Some(block) = session.transcript_blocks.get(block_index) else {
        return Vec::new();
    };
    let (Some(turn_id), [activity]) = (block.turn_id, block.activities.as_slice()) else {
        return Vec::new();
    };
    if !session
        .turns
        .iter()
        .any(|turn| turn.id == turn_id && turn.status == TurnStatus::Completed)
    {
        return Vec::new();
    }
    let Some(review) = CachedReview::for_activity(cache, session, block_index, activity) else {
        return Vec::new();
    };
    session
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| {
            message.role == MessageRole::Assistant
                && message.turn_id == Some(turn_id)
                && review.repeats_findings(message)
        })
        .map(|(index, _)| index)
        .collect()
}

/// Choose the native sheet over a matching fork in the same turn, including
/// while the turn is live. Retain the fork if the native call fails to parse.
/// Only the presentation changes. Both tool events remain in the transcript.
pub(super) fn review_rows(
    session: &AgentSession,
    cache: &mut HashMap<Uuid, CachedReview>,
    superseded: &mut HashSet<TranscriptRowKind>,
) -> HashMap<Uuid, Vec<Rc<Review>>> {
    let mut reports: HashMap<Uuid, Vec<Rc<Review>>> = HashMap::new();
    if session.provider != ProviderKind::Claude {
        return reports;
    }
    let mut forks = Vec::new();
    for (index, block) in session.transcript_blocks.iter().enumerate() {
        let (Some(turn), [activity]) = (block.turn_id, block.activities.as_slice()) else {
            continue;
        };
        let Some(review) = CachedReview::for_activity(cache, session, index, activity) else {
            continue;
        };
        if activity.is_review_skill() {
            forks.push((index, turn, review));
        } else {
            reports.entry(turn).or_default().push(review);
        }
    }
    for (index, turn, review) in forks {
        let sheets = reports.entry(turn).or_default();
        if sheets
            .iter()
            .any(|report| report.locations() == review.locations())
        {
            superseded.insert(TranscriptRowKind::TurnBlock(index));
        } else {
            sheets.push(review);
        }
    }
    reports
}

impl Raku {
    pub(super) fn render_review_activity(
        &self,
        activity: &ActivityItem,
        block_index: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.selected_session()?;
        if session.provider != ProviderKind::Claude || !activity.is_review_report() {
            return None;
        }
        let review = CachedReview::for_activity(
            &mut self.code_reviews.borrow_mut(),
            session,
            block_index,
            activity,
        )?;
        self.render_review_sheet(
            review,
            activity.id,
            block_index,
            &MarkdownPalette::from_theme(theme),
            theme,
            cx,
        )
    }

    fn render_review_sheet(
        &self,
        review: Rc<Review>,
        id: Uuid,
        block_index: usize,
        palette: &MarkdownPalette,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let origin = TranscriptRowKind::TurnBlock(block_index);
        let count = review.findings.len();
        let mut subtitle = if count == 1 {
            tr!("review.one")
        } else {
            tr!("review.many", count = count)
        };
        if let Some(effort) = &review.effort {
            subtitle = tr!("review.summary", effort = effort, findings = subtitle);
        }
        let metrics = self.transcript_markdown_metrics(MarkdownMetrics::BODY);
        let compact = self.transcript_layout_width.get() < px(490.);
        let actions = |only, cx: &mut Context<Self>| {
            self.review_actions(&review, id, block_index, only, theme, cx)
        };
        let mut card = div()
            .id(SharedString::from(format!("review-{id}")))
            .tab_index(0)
            .tab_group()
            .tab_stop(false)
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .rounded(px(12.))
            .border_1()
            .border_color(theme.border_strong)
            .text_size(px(metrics.text_size))
            .line_height(px(metrics.line_height))
            .text_color(theme.text)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .px(px(16.))
                    .py(px(14.))
                    .when(count > 0, |header| {
                        header.border_b_1().border_color(theme.border)
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(tr!("review.title"))
                            .child(div().text_color(theme.text_secondary).child(subtitle)),
                    )
                    .when(count > 0, |header| header.child(actions(None, cx))),
            );
        for (n, finding) in review.findings.iter().enumerate() {
            let open = review.expanded.get() == Some(n);
            let key = format!("review-finding-{id}-{n}");
            let focus = self.transcript_control_focus(key.clone(), cx);
            let toggle = move |this: &mut Self, cx: &mut Context<Self>| {
                this.pin_transcript_for_disclosure();
                if let Some(review) = this
                    .code_reviews
                    .borrow()
                    .get(&id)
                    .and_then(|entry| entry.sheet.as_ref())
                {
                    review.expanded.set((!open).then_some(n));
                }
                this.remeasure_transcript_row(origin);
                cx.notify();
            };
            let mut row = div()
                .mx(px(16.))
                .flex()
                .flex_col()
                .min_w_0()
                .pt(px(13.))
                .when(!open, |r| r.pb(px(8.)))
                .when(n > 0, |r| r.border_t_1().border_color(theme.border))
                .child(
                    div()
                        .text_color(theme.text_secondary)
                        .text_size(sp(13.))
                        .truncate()
                        .child(finding.path.rsplit('/').next()?.to_owned()),
                )
                .child(
                    div()
                        .id(SharedString::from(key))
                        .track_focus(&focus)
                        .tab_index(0)
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .min_w_0()
                        .min_h(px(32.))
                        .mt(px(2.))
                        .mx(px(-6.))
                        .px(px(6.))
                        .py(px(5.))
                        .cursor_default()
                        .rounded(px(8.))
                        .focus_visible(|s| s.bg(theme.overlay_strong))
                        .hover(|s| s.bg(theme.overlay))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .when(open, |t| t.font_weight(FontWeight::MEDIUM))
                                .child(finding.title.clone()),
                        )
                        .when_some(finding.outcome, |r, outcome| {
                            r.child(
                                div()
                                    .flex_none()
                                    .text_color(theme.text_secondary)
                                    .text_size(sp(13.))
                                    .child(outcome.label()),
                            )
                        })
                        .when(finding.security, |r| {
                            r.child(
                                div()
                                    .flex_none()
                                    .text_color(theme.danger)
                                    .text_size(sp(13.))
                                    .child(tr!("review.security")),
                            )
                        })
                        .child(icon(
                            if open {
                                "icons/chevron-down.svg"
                            } else {
                                "icons/chevron-right.svg"
                            },
                            14.,
                            theme.text_secondary,
                        ))
                        .on_activation(cx, move |this, _, cx| toggle(this, cx))
                        .on_key_down(cx.listener(move |this, e: &KeyDownEvent, window, cx| {
                            if e.keystroke.modifiers.modified() {
                                return;
                            }
                            let key = e.keystroke.key.as_str();
                            if (open && matches!(key, "left" | "escape"))
                                || (!open && key == "right")
                            {
                                toggle(this, cx);
                            } else {
                                let next = match key {
                                    "home" => 0,
                                    "end" => count - 1,
                                    "up" => n.saturating_sub(1),
                                    "down" => (n + 1).min(count - 1),
                                    _ => return,
                                };
                                window.focus(
                                    &this.transcript_control_focus(
                                        format!("review-finding-{id}-{next}"),
                                        cx,
                                    ),
                                    cx,
                                );
                            }
                            cx.stop_propagation();
                        })),
                );
            if open {
                row = row.child(
                    div()
                        .mb(px(12.))
                        .text_size(sp(13.))
                        .child(tr!("review.line", line = finding.line)),
                );
                let views = finding.markdown.get_or_init(|| {
                    finding.details.each_ref().map(|detail| {
                        let mut view = MarkdownView::new();
                        view.set_text(detail, false);
                        view
                    })
                });
                let labels = [
                    tr!("review.problem"),
                    tr!("review.impact"),
                    tr!("review.fix"),
                ];
                for (i, label) in labels.into_iter().enumerate() {
                    if finding.details[i].trim().is_empty() {
                        continue;
                    }
                    let ctx =
                        self.markdown_ctx(format!("review-{id}-{n}-{i}"), palette, metrics, false);
                    row = row.child(
                        div()
                            .flex()
                            .min_w_0()
                            .mb(px(12.))
                            .when(compact, |r| r.flex_col().gap(px(4.)))
                            .child(
                                div()
                                    .flex_none()
                                    .when(!compact, |l| l.w(sp(106.)))
                                    .text_color(theme.text_secondary)
                                    .text_size(sp(13.))
                                    .child(label),
                            )
                            .child(div().min_w_0().when(!compact, |b| b.flex_1()).child(
                                render_markdown_message_body(
                                    &finding.details[i],
                                    Some(&views[i]),
                                    theme,
                                    &ctx,
                                ),
                            )),
                    );
                }
                row = row.child(actions(Some(n), cx).mb(px(14.)));
            }
            card = card.child(row);
        }
        Some(card.into_any_element())
    }

    fn review_actions(
        &self,
        review: &Rc<Review>,
        id: Uuid,
        block_index: usize,
        only: Option<usize>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap(px(6.));
        let can_fix = match only {
            Some(index) => review.findings[index].outcome.is_none(),
            None => review.findings.iter().any(|item| item.outcome.is_none()),
        };
        for fix in [false, true] {
            if fix && !can_fix {
                continue;
            }
            let label = match (only, fix) {
                (None, false) => tr!("review.walk"),
                (None, true) => tr!("review.apply"),
                (Some(_), false) => tr!("review.view"),
                (Some(_), true) => tr!("review.fix_one"),
            };
            let key = format!("review-action-{id}-{only:?}-{fix}");
            let focus = self.transcript_control_focus(key.clone(), cx);
            let review = review.clone();
            let run = move |this: &mut Self, _: &mut Window, cx: &mut Context<Self>| {
                let current = this.selected_session().and_then(|session| {
                    Some(
                        session
                            .transcript_blocks
                            .get(block_index)?
                            .activities
                            .first()?
                            .id,
                    )
                });
                if current != Some(id) {
                    return;
                }
                if fix {
                    this.submit_composer_submission(review.fix_submission(only), cx);
                } else {
                    this.open_review_findings(review.clone(), only.unwrap_or(0), cx);
                }
            };
            row = row.child(
                div()
                    .id(SharedString::from(key))
                    .track_focus(&focus)
                    .tab_index(0)
                    .min_h(px(28.))
                    .px(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .cursor_default()
                    .when(fix, |b| b.bg(theme.overlay))
                    .hover(|b| b.bg(theme.overlay_strong))
                    .active(|b| b.opacity(0.8))
                    .focus_visible(|b| b.border_color(theme.accent))
                    .child(label)
                    .on_activation(cx, run),
            );
        }
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NATIVE: &str = r#"{"level":"high","findings":[
        {"file":"src/cache.rs","line":19,"short_summary":"Stale cache","severity":"important",
         "category":"security","summary":"Read races reset. Fix: Invalidate reads.",
         "failure_scenario":"Old entries leak.","verdict":"CONFIRMED"},
        {"file":"src/other.rs","line":2,"short_summary":"Other","category":"correctness",
         "summary":"Already handled.","failure_scenario":"Cold loads.","outcome":"fixed"}
    ]}"#;

    fn report_activity(complete: bool) -> ActivityItem {
        ActivityItem::new(
            Some("report".into()),
            ActivityKind::Tool,
            "ReportFindings",
            None,
            complete,
        )
        .with_tool_name(Some("ReportFindings"))
        .with_arguments((!complete).then(|| NATIVE.to_owned()))
    }

    const FORK_RESULT: &str = r#"[{
        "file":"src/cache.rs","line":19,"severity":"important",
        "summary":"`read()` races reset. A pending request survives. Fix: Invalidate reads.",
        "failure_scenario":"Old entries leak."
    }]"#;

    fn session_with_both_review_tools() -> AgentSession {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        session.begin_turn("Review the changes");
        let fork = ActivityItem::new(
            Some("skill".into()),
            ActivityKind::Tool,
            "Skill",
            None,
            true,
        )
        .with_tool_name(Some("Skill"))
        .with_arguments(Some(r#"{"skill":"code-review"}"#.into()))
        .with_output(Some(FORK_RESULT.into()));
        let native =
            report_activity(true).with_arguments(Some(format!(r#"{{"findings":{FORK_RESULT}}}"#)));
        push_transcript_activity(&mut session, fork, false);
        push_transcript_activity(&mut session, native, true);
        session
    }

    #[test]
    fn matching_fork_native_report_and_markdown_show_one_sheet_with_copyable_source() {
        use TranscriptRowKind::*;
        let mut session = session_with_both_review_tools();
        let turn = session.turns[0].id;
        let answer = "I reviewed the changes.\n\n**Important**\n\n1. **`src/cache.rs:19`, stale cache.** An old request survives.";
        session.push_message(MessageRole::Assistant, answer);
        session.finish_active_turn(TurnStatus::Completed);
        let (rows, _) = folded_transcript_rows(&session, &HashSet::new());
        assert_eq!(
            rows,
            [
                Message(0),
                TurnFold(turn),
                TurnBlock(1),
                ResponseFooter(turn, 1)
            ]
        );
        let (expanded, _) = folded_transcript_rows(&session, &HashSet::from([turn]));
        assert_eq!(
            expanded,
            [
                Message(0),
                TurnFold(turn),
                TurnBlock(1),
                Message(1),
                ResponseFooter(turn, 1)
            ]
        );
        assert_eq!(
            assistant_response_footer(&session, 1).as_deref(),
            Some(answer)
        );
        session.messages[1]
            .content
            .push_str("\n2. **`src/cache.rs:190`** A separate issue.");
        assert!(folded_transcript_row_kinds(&session, &HashSet::new()).contains(&Message(1)));
    }

    #[test]
    fn live_fork_stays_until_a_valid_matching_report_completes() {
        use TranscriptRowKind::TurnBlock;
        let mut session = session_with_both_review_tools();
        let expanded = HashSet::new();
        let fork_visible = |session: &AgentSession| {
            folded_transcript_row_kinds(session, &expanded).contains(&TurnBlock(0))
        };
        session.transcript_blocks[1].activities[0].complete = false;
        let before = transcript_rows_fingerprint(&session, &expanded);
        assert!(fork_visible(&session));
        session.transcript_blocks[1].activities[0].complete = true;
        assert_ne!(before, transcript_rows_fingerprint(&session, &expanded));
        assert!(!fork_visible(&session));
        session.transcript_blocks[1].activities[0].failed = true;
        assert!(fork_visible(&session));
        session.transcript_blocks[1].activities[0].failed = false;
        for source in ["invalid", NATIVE] {
            session.transcript_blocks[1].activities[0].arguments = Some(source.into());
            assert!(fork_visible(&session));
        }
    }

    #[test]
    fn forked_review_in_saved_work_survives_folding_with_a_prose_recap() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let turn = session.begin_turn("Review the changes");
        session.turns[0].reasoning_effort = Some("high".into());
        push_transcript_activity(
            &mut session,
            ActivityItem::new(None, ActivityKind::Tool, "Read", None, true),
            false,
        );
        // Older transcripts only identify the skill in the tool arguments.
        let mut skill = ActivityItem::new(None, ActivityKind::Tool, "Skill", None, true)
            .with_tool_name(Some("Skill"));
        skill.arguments = Some(r#"{"skill":"code-review"}"#.into());
        skill.output = Some(format!(
            "<tools-used-before-summary>Read</tools-used-before-summary>\nSkill \"code-review\" completed (forked execution).\n\nResult:\n```json\n{FORK_RESULT}\n```"
        ));
        session.transcript_blocks[0].activities.push(skill);
        session.push_message(MessageRole::Assistant, "I found a race.");
        session.finish_active_turn(TurnStatus::Completed);
        session.migrate_legacy_state();
        let (rows, _) = folded_transcript_rows(&session, &HashSet::new());
        assert_eq!(
            rows,
            [
                TranscriptRowKind::Message(0),
                TranscriptRowKind::TurnFold(turn),
                TranscriptRowKind::TurnBlock(1),
                TranscriptRowKind::Message(1),
                TranscriptRowKind::ResponseFooter(turn, 1),
            ]
        );
        let activity = &session.transcript_blocks[1].activities[0];
        let source = CachedReview::activity_source(activity).unwrap();
        let review = CachedReview::from_activity(activity, source, &session, 1)
            .sheet
            .unwrap();
        assert_eq!(review.effort.as_deref(), Some("High"));
        assert_eq!(review.findings.len(), 1);
        let first = &review.findings[0];
        assert_eq!(first.title.as_ref(), "read() races reset");
        assert_eq!(
            first.details,
            [
                "`read()` races reset. A pending request survives.",
                "Old entries leak.",
                "Invalidate reads."
            ]
        );
        assert!(review.fix_prompt(Some(0)).contains("src/cache.rs:19"));
    }

    #[test]
    fn forked_reviews_accept_direct_results_and_ignore_unrelated_or_failed_tools() {
        for source in [
            FORK_RESULT.to_owned(),
            format!("```json\n{FORK_RESULT}\n```"),
        ] {
            assert_eq!(
                Review::from_skill_result(&source, None)
                    .unwrap()
                    .findings
                    .len(),
                1
            );
        }
        assert!(
            Review::from_skill_result("[]", None)
                .unwrap()
                .findings
                .is_empty()
        );
        for source in [
            "No issues found",
            "[{}]",
            "```json\n[]",
            "See this example:\n```json\n[]\n```",
        ] {
            assert!(Review::from_skill_result(source, None).is_none());
        }
        let skill = ActivityItem::new(None, ActivityKind::Tool, "Skill", None, true)
            .with_tool_name(Some("Skill"))
            .with_arguments(Some(r#"{"skill":"code-review"}"#.into()))
            .with_output(Some(FORK_RESULT.into()));
        assert_eq!(CachedReview::activity_source(&skill), Some(FORK_RESULT));
        assert!(CachedReview::activity_source(&skill.clone().with_failed(true)).is_none());
        assert!(
            CachedReview::activity_source(&skill.clone().with_mcp_server(Some("external")))
                .is_none()
        );
        let unrelated = skill.with_arguments(Some(r#"{"skill":"other"}"#.into()));
        assert!(CachedReview::activity_source(&unrelated).is_none());
    }

    #[test]
    fn native_report_maps_fields_and_preserves_missing_fixes() {
        let review = Review::from_report(NATIVE).unwrap();
        assert_eq!(review.effort.as_deref(), Some("High"));
        let first = &review.findings[0];
        assert_eq!(first.path, "src/cache.rs");
        assert!(first.security && first.outcome.is_none());
        assert_eq!(
            first.details,
            [
                "Read races reset.",
                "Old entries leak.",
                "Invalidate reads."
            ]
        );
        let second = &review.findings[1];
        assert_eq!(second.outcome, Some(Outcome::Fixed));
        assert_eq!(second.details[2], "");
        assert!(!review.fix_prompt(None).contains("src/other.rs"));
        assert!(
            Review::from_report(r#"{"findings":[]}"#)
                .unwrap()
                .findings
                .is_empty()
        );
        assert!(Review::from_report(r#"{"findings":[{"file":"broken"}]}"#).is_none());
        assert!(
            !report_activity(true)
                .with_mcp_server(Some("example"))
                .is_review_report()
        );
    }

    #[test]
    fn native_report_survives_tool_completion_folding_and_reload_without_answer_text() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let turn = session.begin_turn("/code-review high");
        let tool = ActivityItem::new(Some("read".into()), ActivityKind::Tool, "Read", None, true);
        push_transcript_activity(&mut session, tool, false);
        let (id, inserted) = update_session_activity(
            &mut session,
            Some(StreamPhase::Activity),
            report_activity(false),
        );
        assert!(inserted);
        assert_eq!(
            update_session_activity(
                &mut session,
                Some(StreamPhase::Activity),
                report_activity(true)
            ),
            (id, false)
        );
        assert_eq!(session.transcript_blocks.len(), 2);
        session.finish_active_turn(TurnStatus::Completed);
        // Simulate a saved session from before reviews had standalone rows.
        let report = session.transcript_blocks.pop().unwrap();
        session.transcript_blocks[0]
            .activities
            .extend(report.activities);
        let mut restored: AgentSession =
            serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
        restored.migrate_legacy_state();
        let (rows, _) = folded_transcript_rows(&restored, &HashSet::new());
        assert_eq!(
            rows,
            [
                TranscriptRowKind::Message(0),
                TranscriptRowKind::TurnFold(turn),
                TranscriptRowKind::TurnBlock(1)
            ]
        );
        let activity = &restored.transcript_blocks[1].activities[0];
        assert!(activity.complete && activity.is_review_report());
        assert_eq!(
            Review::from_report(activity.arguments.as_deref().unwrap())
                .unwrap()
                .findings
                .len(),
            2
        );
    }

    #[test]
    fn fix_submission_simplifies_bulk_display_and_scopes_single_finding() {
        let review = Review::from_report(NATIVE).unwrap();
        let all = review.fix_submission(None);
        assert_eq!(all.display_content.as_deref(), Some("Fix them"));
        assert!(all.prompt.contains("src/cache.rs:19"));
        assert!(!all.prompt.contains("src/other.rs"));
        let one = review.fix_submission(Some(0));
        assert_eq!(one.display_content, None);
        assert!(one.prompt.contains("src/cache.rs:19"));
    }

    #[test]
    fn repeats_findings_keeps_code_fences_extra_bullets_and_long_prose_visible() {
        let mut session = session_with_both_review_tools();
        let review = Review::from_skill_result(FORK_RESULT, None).unwrap();

        let with_run_block = "1. **`src/cache.rs:19`** Stale cache.\n\n```sh run\ncargo test\n```";
        let with_extra_bullet =
            "1. **`src/cache.rs:19`** Stale cache.\n- Also consider splitting the lock.";
        let with_long_prose = format!(
            "1. **`src/cache.rs:19`** Stale cache.\n\n{}",
            "Additional architectural context explaining broader implications. ".repeat(6)
        );
        let with_indented_detail_and_follow_up = "I reviewed the changes.\n\n1. **`src/cache.rs:19`** Stale cache.\n  - Invalidate pending reads.\n\n```follow-up\nFix it?\n- Yes\n- No\n```";

        for visible in [with_run_block, with_extra_bullet, &with_long_prose] {
            let mut msg = Message::new(MessageRole::Assistant, visible.to_owned());
            msg.turn_id = Some(session.turns[0].id);
            assert!(!review.repeats_findings(&msg), "{visible}");
        }
        let mut recap = Message::new(
            MessageRole::Assistant,
            with_indented_detail_and_follow_up.to_owned(),
        );
        recap.turn_id = Some(session.turns[0].id);
        assert!(review.repeats_findings(&recap));

        // Folded repeated review replies remain discoverable for Cmd+F search.
        session.push_message(MessageRole::Assistant, with_indented_detail_and_follow_up);
        session.finish_active_turn(TurnStatus::Completed);
        let mut cache = HashMap::new();
        assert_eq!(
            repeated_review_messages_for_block(&session, &mut cache, 1),
            vec![1]
        );
    }

    #[test]
    fn repeats_findings_folds_markdown_link_bullets_and_subsets_from_claude() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let turn = session.begin_turn("review the code change");
        let report_json = r#"{"level":"high","findings":[
            {"file":"src/main.ts","line":210,"short_summary":"Silent poll failure","summary":"Failed poll gives no sign."},
            {"file":"src/main.ts","line":257,"short_summary":"DOM rebuild on poll","summary":"replaceChildren rebuilds the whole detail DOM."},
            {"file":"detail.go","line":42,"short_summary":"Strict live state","summary":"Live is set only when state is in."}
        ]}"#;
        let native = report_activity(true).with_arguments(Some(report_json.into()));
        push_transcript_activity(&mut session, native, false);
        let linked_reply = "\
I reviewed the uncommitted changes in [detail.go](file:///Users/dev/project/detail.go) and [src/main.ts](file:///Users/dev/project/src/main.ts). I found no outright correctness bugs, and one issue stands out.

**Worth fixing**

- **[src/main.ts:257](file:///Users/dev/project/src/main.ts#L257)**: the 15s live poll rebuilds the whole detail view.

**Nits**

- [detail.go](file:///Users/dev/project/detail.go#L42): live is set only when state is in.";
        session.push_message(MessageRole::Assistant, linked_reply);
        session.finish_active_turn(TurnStatus::Completed);
        let (rows, _) = folded_transcript_rows(&session, &HashSet::new());
        assert_eq!(
            rows,
            [
                TranscriptRowKind::Message(0),
                TranscriptRowKind::TurnFold(turn),
                TranscriptRowKind::TurnBlock(0),
                TranscriptRowKind::ResponseFooter(turn, 1),
            ]
        );
    }

    #[test]
    fn report_and_skill_parsing_handle_optional_fields_paths_and_fences() {
        let minimal = r#"{"level":"  ","findings":[
            {"file":" ././src/cache.rs ","line":19,"summary":"Read races reset."}
        ]}"#;
        let review = Review::from_report(minimal).unwrap();
        assert_eq!(review.effort, None);
        assert_eq!(review.findings[0].path, "src/cache.rs");
        assert_eq!(review.findings[0].details[1], "");

        for bad_path in ["   ", "../secret.rs", "src/", "/abs/file.rs"] {
            let payload = format!(
                r#"{{"findings":[{{"file":"{bad_path}","line":1,"summary":"Bug."}}]}}"#
            );
            assert!(Review::from_report(&payload).is_none(), "{bad_path}");
        }

        for source in [
            format!("Result:\n```JSON\n{FORK_RESULT}\n```"),
            format!("```json\n{FORK_RESULT}\n```\nDone."),
        ] {
            assert_eq!(
                Review::from_skill_result(&source, Some("  ".into()))
                    .unwrap()
                    .findings
                    .len(),
                1
            );
        }
        assert!(Review::from_skill_result("```python\n[]\n```", None).is_none());
    }

    #[test]
    fn legacy_migration_merges_prefix_work_when_splitting_review_block() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let turn = session.begin_turn("/code-review");
        push_transcript_activity(
            &mut session,
            ActivityItem::new(None, ActivityKind::Tool, "Grep", None, true),
            false,
        );
        // Simulate a legacy second block at the same anchor containing ordinary
        // work followed by ReportFindings.
        session.transcript_blocks.push(TranscriptBlock {
            after_message: 1,
            turn_id: Some(turn),
            activities: vec![
                ActivityItem::new(None, ActivityKind::Tool, "Read", None, true),
                report_activity(true).with_arguments(Some(NATIVE.into())),
            ],
        });
        session.migrate_legacy_state();
        assert_eq!(session.transcript_blocks.len(), 2);
        assert_eq!(session.transcript_blocks[0].activities.len(), 2);
        assert_eq!(session.transcript_blocks[1].activities.len(), 1);
        assert!(session.transcript_blocks[1].activities[0].is_review_report());
    }
}
