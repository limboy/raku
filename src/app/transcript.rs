use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TranscriptLayoutSignature {
    pub(super) width_px: u32,
    pub(super) transcript_font_bits: u32,
    pub(super) code_font_bits: u32,
    pub(super) render_math: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum TranscriptRowHeightKey {
    Message {
        message_id: Uuid,
        content_len: usize,
        attachments_len: usize,
        has_reply: bool,
        has_speaker: bool,
        error_expanded: bool,
        inline_footer: bool,
        is_first: bool,
        is_last: bool,
        starts_followup: bool,
    },
    TurnBlock {
        block_id: Option<Uuid>,
        activities_len: usize,
        block_expanded: bool,
        expanded_items_hash: u64,
        is_first: bool,
        is_last: bool,
    },
    TurnFold {
        turn_id: Uuid,
        is_first: bool,
        is_last: bool,
    },
    ResponseFooter {
        turn_id: Uuid,
        message_index: usize,
        has_follow_up_card: bool,
        changed_files_key: usize,
        is_last: bool,
    },
    ChangedFiles {
        turn_id: Uuid,
        visible_files_key: usize,
        is_first: bool,
        is_last: bool,
    },
}

const TRANSCRIPT_ROW_HEIGHT_CACHE_LIMIT: usize = 4096;

#[derive(Debug, Default)]
pub(super) struct TranscriptRowHeightCache {
    signature: Option<TranscriptLayoutSignature>,
    heights: HashMap<(Uuid, TranscriptRowHeightKey), Pixels>,
}

impl TranscriptRowHeightCache {
    pub(super) fn clear(&mut self) {
        self.heights.clear();
        self.signature = None;
    }

    pub(super) fn get(
        &self,
        signature: TranscriptLayoutSignature,
        session_id: Uuid,
        key: &TranscriptRowHeightKey,
    ) -> Option<Pixels> {
        (self.signature == Some(signature))
            .then(|| self.heights.get(&(session_id, *key)).copied())
            .flatten()
    }

    pub(super) fn insert(
        &mut self,
        signature: TranscriptLayoutSignature,
        session_id: Uuid,
        key: TranscriptRowHeightKey,
        height: Pixels,
    ) {
        if self.signature != Some(signature) {
            self.heights.clear();
            self.signature = Some(signature);
        }
        let full_key = (session_id, key);
        if !self.heights.contains_key(&full_key)
            && self.heights.len() >= TRANSCRIPT_ROW_HEIGHT_CACHE_LIMIT
        {
            self.heights.retain(|(id, _), _| *id == session_id);
            if self.heights.len() >= TRANSCRIPT_ROW_HEIGHT_CACHE_LIMIT {
                self.heights.clear();
            }
        }
        self.heights.insert(full_key, height);
    }
}

#[derive(Clone, Default)]
pub(super) struct AssistantResponseFooter {
    pub copy_content: Option<SharedString>,
    pub time: Option<u64>,
    pub model_label: Option<SharedString>,
}

impl Raku {
    /// One list row per message plus each ordered non-message turn block.
    pub(super) fn transcript_row_count(&self) -> usize {
        self.refresh_transcript_row_kinds()
    }

    /// Refold the cached row kinds, but only when the transcript they were
    /// folded from actually changed. Returns the row count.
    ///
    /// `render` calls this on every frame and folding is O(turns × messages) —
    /// a long session pays tens of thousands of operations plus a handful of
    /// allocations to rebuild rows that are almost always identical to the ones
    /// already cached. The fingerprint is one allocation-free linear pass, so a
    /// settled transcript now costs a scan instead of a fold.
    pub(super) fn refresh_transcript_row_kinds(&self) -> usize {
        let fingerprint = self
            .selected_session()
            .map_or(EMPTY_TRANSCRIPT_FINGERPRINT, |session| {
                transcript_rows_fingerprint(session, &self.expanded_turns)
            });
        if self.transcript_row_kinds_fingerprint.get() != Some(fingerprint) {
            let next_kinds = self
                .selected_session()
                .map(|session| {
                    fold_transcript(
                        session,
                        &self.expanded_turns,
                        &mut self.code_reviews.borrow_mut(),
                    )
                    .0
                })
                .unwrap_or_default();
            *self.transcript_row_kinds.borrow_mut() = next_kinds;
            self.transcript_row_kinds_fingerprint.set(Some(fingerprint));
        }
        self.transcript_row_kinds.borrow().len()
    }

    /// The response footer's copy content, timestamp, and model for `message_index`,
    /// cached under the row-kinds fingerprint.
    ///
    /// The row builder asks for every visible row on every frame, and
    /// [`assistant_response_footer`] walks the whole session and joins the
    /// turn's answer into a fresh `String` — far too much to redo per frame
    /// for values that only move when the fingerprint does: footers exist
    /// only for settled turns ([`assistant_response_footer_index`] returns
    /// `None` while the message streams or its turn runs), settled parts are
    /// immutable, and settling flips a turn status the fingerprint hashes.
    pub(super) fn assistant_response_footer_cached(
        &self,
        message_index: usize,
    ) -> AssistantResponseFooter {
        if self.transcript_row_kinds_fingerprint.get().is_none() {
            self.refresh_transcript_row_kinds();
        }
        let fingerprint = self.transcript_row_kinds_fingerprint.get();
        if self.assistant_footer_fingerprint.get() != fingerprint {
            self.assistant_footer_cache.borrow_mut().clear();
            self.assistant_footer_fingerprint.set(fingerprint);
        }
        if let Some(cached) = self.assistant_footer_cache.borrow().get(&message_index) {
            return cached.clone();
        }
        let value = self
            .selected_session()
            .map(|session| {
                let model_label = self.turn_model_label(session, message_index);
                AssistantResponseFooter {
                    copy_content: assistant_response_footer(session, message_index)
                        .map(SharedString::from),
                    time: assistant_response_footer_time(session, message_index),
                    model_label,
                }
            })
            .unwrap_or_default();
        self.assistant_footer_cache
            .borrow_mut()
            .insert(message_index, value.clone());
        value
    }

    /// The navigation rail's turn list, rebuilt only when the row-kinds
    /// fingerprint moves.
    ///
    /// `render_transcript` needs this every frame, and extracting prompt and
    /// response snippets for every turn of a long session is far too much to
    /// redo per frame. Every input the extraction reads is settled under an
    /// unchanged [`transcript_rows_fingerprint`]: prompts are immutable once
    /// sent, a response snippet is read only after its turn stopped running,
    /// and completions, rewinds, and refolds all move the fingerprint.
    pub(super) fn navigation_turns(&self) -> Rc<Vec<TranscriptNavigationTurn>> {
        self.refresh_transcript_row_kinds();
        let fingerprint = self.transcript_row_kinds_fingerprint.get();
        if self.transcript_navigation_turns_fingerprint.get() != fingerprint {
            let turns = self
                .selected_session()
                .map(|session| {
                    transcript_navigation_turns(session, &self.transcript_row_kinds.borrow())
                })
                .unwrap_or_default();
            *self.transcript_navigation_turns.borrow_mut() = Rc::new(turns);
            self.transcript_navigation_turns_fingerprint
                .set(fingerprint);
        }
        self.transcript_navigation_turns.borrow().clone()
    }

    pub(super) fn active_transcript_rows(&self) -> &ListState {
        if self.transcript_anchor.get().is_some() {
            &self.anchored_transcript_rows
        } else {
            &self.transcript_rows
        }
    }

    /// Turn a tail-pinned list into an explicit scroll position before a
    /// disclosure changes the document height. Otherwise GPUI keeps the
    /// bottom edge fixed and makes the disclosure header jump upward while
    /// its newly visible content is inserted.
    pub(super) fn pin_transcript_for_disclosure(&self) {
        self.sync_transcript_rows();
        let transcript_rows = self.active_transcript_rows();
        let count = transcript_rows.item_count();
        let scroll_top = transcript_rows.logical_scroll_top();

        if scroll_top.item_ix >= count && count > 0 {
            let viewport_height = transcript_rows.viewport_bounds().size.height;
            let actual_max = transcript_rows.max_offset_for_scrollbar().y;
            if actual_max > px(0.5) {
                // GPUI represents the exact bottom as an implicit tail anchor.
                // Resolve the corresponding item just above the bottom, then
                // restore the final half pixel with scroll_to so the same
                // position remains explicit while rows below it grow.
                transcript_rows
                    .set_offset_from_scrollbar(point(Pixels::ZERO, -(actual_max - px(0.5))));
                let mut explicit_bottom = transcript_rows.logical_scroll_top();
                explicit_bottom.offset_in_item += px(0.5);
                transcript_rows.scroll_to(explicit_bottom);
            } else if viewport_height > Pixels::ZERO {
                // A short bottom-aligned transcript has leading empty space.
                // A negative item offset preserves that space so expanding a
                // row still grows downward from its current screen position.
                // `scroll_px_offset_for_scrollbar` is zero for a short list in
                // Zed's GPUI, so derive the actual content height from its
                // rendered row bounds instead of treating the list as empty.
                //
                // Only when those bounds actually exist. Rows that have not
                // been measured yet report `None`, and treating that as a
                // zero-height document asks for a leading space of the whole
                // viewport — which pushes every row off screen and leaves the
                // transcript blank until the reader scrolls it back.
                let measured_content_height = transcript_rows
                    .bounds_for_item(0)
                    .zip(transcript_rows.bounds_for_item(count - 1))
                    .map(|(first, last)| (last.bottom() - first.top()).max(Pixels::ZERO));
                if let Some(leading_space) =
                    disclosure_leading_space(viewport_height, measured_content_height)
                {
                    transcript_rows.scroll_to(ListOffset {
                        item_ix: 0,
                        offset_in_item: -leading_space,
                    });
                }
            }
        }

        self.transcript_anchor_following.set(false);
        self.transcript_is_scrolled.set(true);
        // The position above is deliberate, so a wheel scroll still waiting to
        // be classified must not re-engage following on top of it.
        self.transcript_tail_recheck.set(false);
    }

    /// Bulk-reset the transcript. Used for session/document replacement.
    pub(super) fn reset_transcript_rows(&self, count: usize) {
        self.transcript_rows_session_id
            .set(self.state.selected_session);
        self.transcript_is_scrolled.set(false);
        self.transcript_scrollbar.reset();
        self.transcript_rows.reset(count);
        self.anchored_transcript_rows.reset(count);
        self.seed_transcript_row_hints(&self.transcript_rows, 0..count);
        self.seed_transcript_row_hints(&self.anchored_transcript_rows, 0..count);
    }

    /// Apply a local disclosure change without replacing unchanged transcript
    /// rows.
    pub(super) fn splice_transcript_rows_after_visibility_change(
        &self,
        previous_kinds: &[TranscriptRowKind],
    ) {
        self.refresh_transcript_row_kinds();
        let splice = {
            let next_kinds = self.transcript_row_kinds.borrow();
            transcript_row_splice(previous_kinds, &next_kinds)
        };
        self.splice_transcript_rows(splice);
    }

    /// Snapshot the rows currently shown for `session_id` before a local state
    /// transition changes their visibility. Synchronizing first makes the
    /// snapshot describe the active list even when several provider events
    /// arrived in the same drain pass.
    pub(super) fn snapshot_selected_transcript_rows(
        &self,
        session_id: Uuid,
    ) -> Option<Vec<TranscriptRowKind>> {
        if self.state.selected_session != Some(session_id) {
            return None;
        }
        self.sync_transcript_rows();
        Some(self.transcript_row_kinds.borrow().clone())
    }

    /// Reconcile a visibility change against only the list on screen.
    ///
    /// Settling a turn folds its live work and removes the working indicator,
    /// so the visible row count usually shrinks. The generic count-based sync
    /// handles a shrink with `ListState::reset`, which clears the logical
    /// scroll position and exposes row zero for one frame before the sent-row
    /// anchor is restored. An exact splice retains the unchanged measurements
    /// and GPUI's logical scroll anchor throughout the fold.
    pub(super) fn splice_active_transcript_rows_after_visibility_change(
        &self,
        previous_kinds: &[TranscriptRowKind],
    ) {
        self.refresh_transcript_row_kinds();
        let splice = {
            let next_kinds = self.transcript_row_kinds.borrow();
            transcript_row_splice(previous_kinds, &next_kinds)
        };
        if let Some((range, new_count)) = splice {
            let active = self.active_transcript_rows();
            active.splice(range.clone(), new_count);
            self.seed_transcript_row_hints(active, range.start..range.start + new_count);
        }
    }

    pub(super) fn selected_transcript_anchor_row(&self) -> Option<usize> {
        let anchor = self.transcript_anchor.get()?;
        let session = self.selected_session()?;
        if session.id != anchor.session_id {
            return None;
        }
        let message_index = session.messages.iter().position(|message| {
            message.role == MessageRole::User && message.turn_id == Some(anchor.turn_id)
        })?;
        self.transcript_row_kinds
            .borrow()
            .iter()
            .position(|kind| *kind == TranscriptRowKind::Message(message_index))
    }

    pub(super) fn scroll_transcript_to_anchor(&self) {
        let Some(item_ix) = self.selected_transcript_anchor_row() else {
            return;
        };
        self.active_transcript_rows().scroll_to(ListOffset {
            item_ix,
            offset_in_item: Pixels::ZERO,
        });
        self.transcript_is_scrolled.set(true);
    }

    pub(super) fn update_transcript_anchor_end_space(&self, window: &Window) -> Pixels {
        let Some(anchor_row) = self.selected_transcript_anchor_row() else {
            self.transcript_anchor_end_space.set(Pixels::ZERO);
            self.transcript_anchor_following.set(false);
            return Pixels::ZERO;
        };

        let viewport_height = {
            let measured = self.active_transcript_rows().viewport_bounds().size.height;
            if measured > Pixels::ZERO {
                measured
            } else {
                // The first sent message replaces the empty state, so the list
                // has no prior bounds yet. The full window is a conservative
                // first-frame fallback that still guarantees a top anchor.
                window.viewport_size().height
            }
        };
        let transcript_rows = self.active_transcript_rows();
        let last_row = transcript_rows.item_count().checked_sub(1);
        let anchored_tail_height = last_row.and_then(|last_row| {
            let anchor = transcript_rows.bounds_for_item(anchor_row)?;
            let last = transcript_rows.bounds_for_item(last_row)?;
            Some((last.bottom() - anchor.top()).max(Pixels::ZERO))
        });
        // Tail rows report no bounds for a frame whenever they are remeasured —
        // which the stream pump does on every commit — and report none at all
        // before the anchored list's first paint. Missing bounds mean unknown,
        // not zero: a zero end space reads as "the reply filled the viewport",
        // so the render's follow branch pins the list to its end, the next
        // measured frame snaps back to the anchor, and the two alternate at
        // stream cadence for the whole turn. Let the previous end space stand
        // (the send path seeds a provisional full-viewport reservation) and
        // keep asserting the anchor straight through the unmeasured frame —
        // scroll_to is bounds-independent.
        let end_space = match anchored_tail_height {
            Some(height) => transcript_anchor_end_space(viewport_height, height),
            None => self.transcript_anchor_end_space.get(),
        };
        self.transcript_anchor_end_space.set(end_space);
        if maintain_transcript_anchor(
            transcript_rows,
            anchor_row,
            self.transcript_anchor_following.get(),
            end_space,
        ) {
            self.transcript_is_scrolled.set(true);
        }
        end_space
    }

    /// Invalidate the measurement of rows whose *content* changed, without
    /// touching the row structure.
    ///
    /// `splice` would also work, but it re-arms GPUI's whole-list measuring
    /// behaviour, so every disclosure toggle and every streamed batch would
    /// re-measure the entire transcript. `remeasure_items` invalidates just the
    /// range — and restores the reader's scroll position across the height
    /// change on its own. This is what Zed's own agent chat uses.
    pub(super) fn remeasure_transcript_rows(&self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        self.transcript_rows.remeasure_items(range.clone());
        if self.transcript_anchor.get().is_some() {
            self.anchored_transcript_rows.remeasure_items(range);
        }
    }

    /// Re-render rows whose content changed in place so GPUI re-measures them.
    pub(super) fn splice_transcript_rows(&self, splice: Option<(Range<usize>, usize)>) {
        let Some((range, new_count)) = splice else {
            return;
        };
        let new_end = range.start + new_count;
        self.transcript_rows.splice(range.clone(), new_count);
        self.seed_transcript_row_hints(&self.transcript_rows, range.start..new_end);
        if self.transcript_anchor.get().is_some() {
            self.anchored_transcript_rows
                .splice(range.clone(), new_count);
            self.seed_transcript_row_hints(&self.anchored_transcript_rows, range.start..new_end);
        }
    }

    pub(super) fn sync_transcript_layout_width(&self, window: &Window) -> bool {
        let (sidebar_width, right_panel_width) = self.effective_panel_widths(window);
        let sidebar_width = px(sidebar_width);
        let right_panel_width = px(right_panel_width);
        let content_width =
            (window.viewport_size().width - sidebar_width - right_panel_width - px(40.0))
                .clamp(px(1.0), px(CONTENT_MAX_WIDTH));
        let previous = self.transcript_layout_width.replace(content_width);
        if previous > Pixels::ZERO && (previous - content_width).abs() < px(1.0) {
            return false;
        }

        // Reflow every row at the new wrap width. The row set is unchanged, so
        // this is a re-measure, not a splice.
        let count = self.active_transcript_rows().item_count();
        self.remeasure_transcript_rows(0..count);
        if previous <= Pixels::ZERO {
            self.seed_transcript_row_hints(self.active_transcript_rows(), 0..count);
        }
        true
    }

    /// Keep the list's row count *and its row kinds* in sync with the
    /// transcript.
    ///
    /// The kinds cache is what tells `transcript_row` whether row `n` is a
    /// message, a reasoning block, a tool-activity cluster or a turn fold.
    /// Leaving it stale makes every row fall back to `Message(n)`, which
    /// silently drops all reasoning and activity from the transcript.
    ///
    /// Appends keep the reader's place (or the pinned tail); shrinking resets
    /// the view.
    /// "Model · effort" for the turn a message belongs to, as response
    /// footers show it.
    pub(super) fn turn_model_label(
        &self,
        session: &AgentSession,
        message_index: usize,
    ) -> Option<SharedString> {
        // A group's replies each name their own member and model.
        if session.is_group() {
            return None;
        }
        let turn_id = session.messages.get(message_index)?.turn_id?;
        let turn = session.turns.iter().find(|turn| turn.id == turn_id)?;
        let model = turn.model.as_deref()?;
        let name = self.model_display_name(session.provider, Some(model));
        let effort = turn.reasoning_effort.as_deref().map(|effort| {
            self.provider_probe(session.provider)
                .and_then(|probe| probe.model(model))
                .and_then(|model| {
                    model
                        .reasoning_efforts
                        .iter()
                        .find(|option| option.id == effort)
                })
                .map(|option| option.label.as_str())
                .unwrap_or(effort)
        });
        Some(SharedString::from(match effort {
            Some(effort) => format!("{name} · {effort}"),
            None => name,
        }))
    }

    pub(super) fn sync_transcript_rows(&self) {
        // The fold is cached; the list-state reconciliation below is not. It
        // has to run every time because `active_transcript_rows` can switch
        // lists under an unchanged transcript.
        let count = self.refresh_transcript_row_kinds();

        let transcript_rows = self.active_transcript_rows();
        let current = transcript_rows.item_count();
        if count > current {
            transcript_rows.splice(current..current, count - current);
            self.seed_transcript_row_hints(transcript_rows, current..count);
        } else if count < current {
            self.reset_transcript_rows(count);
        }
    }

    fn transcript_estimate_width(&self) -> f32 {
        let width = self.transcript_layout_width.get();
        if width > Pixels::ZERO {
            f32::from(width)
        } else {
            CONTENT_MAX_WIDTH
        }
    }

    pub(super) fn transcript_layout_signature(&self) -> TranscriptLayoutSignature {
        TranscriptLayoutSignature {
            width_px: self.transcript_estimate_width().round().max(1.0) as u32,
            transcript_font_bits: self.state.transcript_font_size.px().to_bits(),
            code_font_bits: self.state.code_font_size.to_bits(),
            render_math: self.state.render_math,
        }
    }

    fn changed_files_visible_counts(
        &self,
        session: &AgentSession,
        turn_id: Uuid,
    ) -> Option<(usize, bool)> {
        changed_files_visible_counts_with(session, turn_id, &self.expanded_changed_files)
    }

    pub(super) fn transcript_row_height_key(
        &self,
        session: &AgentSession,
        kinds: &[TranscriptRowKind],
        index: usize,
    ) -> Option<TranscriptRowHeightKey> {
        let kind = *kinds.get(index)?;
        let is_first = index == 0;
        let is_last = index + 1 == kinds.len();
        match kind {
            TranscriptRowKind::Message(message_index) => {
                let message = session.messages.get(message_index)?;
                if message.streaming
                    || self.message_edit.as_ref().is_some_and(|edit| {
                        edit.session_id == session.id && edit.message_id == message.id
                    })
                {
                    return None;
                }
                let inline_footer = message.role == MessageRole::Assistant
                    && message.turn_id.is_none()
                    && assistant_response_footer_index(session, message_index)
                        == Some(message_index);
                Some(TranscriptRowHeightKey::Message {
                    message_id: message.id,
                    content_len: message.content.len(),
                    attachments_len: message.attachments.len(),
                    has_reply: message.reply_to.is_some(),
                    has_speaker: message.speaker.is_some(),
                    error_expanded: self.expanded_error_details.contains(&message.id),
                    inline_footer,
                    is_first,
                    is_last,
                    starts_followup: message_starts_followup_turn(
                        &session.messages,
                        &session.turns,
                        message_index,
                    ),
                })
            }
            TranscriptRowKind::TurnBlock(block_index) => {
                if live_activity_block(session) == Some(block_index) {
                    return None;
                }
                let block = session.transcript_blocks.get(block_index)?;
                if block
                    .activities
                    .first()
                    .is_some_and(ActivityItem::is_review_report)
                    || block.activities.iter().any(|activity| !activity.complete)
                {
                    return None;
                }
                let block_expanded = self
                    .activities_expanded
                    .get(&block_index)
                    .copied()
                    .unwrap_or(false);
                let expanded_items_hash = if block_expanded || block.activities.len() == 1 {
                    block
                        .activities
                        .iter()
                        .filter(|activity| {
                            self.expanded_activity_items
                                .get(&activity.id)
                                .copied()
                                .unwrap_or(false)
                        })
                        .fold(0u64, |acc, activity| {
                            acc.wrapping_add(mix_uuid(EMPTY_TRANSCRIPT_FINGERPRINT, activity.id))
                        })
                } else {
                    0
                };
                Some(TranscriptRowHeightKey::TurnBlock {
                    block_id: block.activities.first().map(|activity| activity.id),
                    activities_len: block.activities.len(),
                    block_expanded,
                    expanded_items_hash,
                    is_first,
                    is_last,
                })
            }
            TranscriptRowKind::TurnFold(turn_id) => Some(TranscriptRowHeightKey::TurnFold {
                turn_id,
                is_first,
                is_last,
            }),
            TranscriptRowKind::ResponseFooter(turn_id, message_index) => {
                let changed_files_key = self
                    .changed_files_visible_counts(session, turn_id)
                    .map_or(0, |(count, can_expand)| {
                        1 + count * 2 + usize::from(can_expand)
                    });
                Some(TranscriptRowHeightKey::ResponseFooter {
                    turn_id,
                    message_index,
                    has_follow_up_card: self.pending_follow_up(message_index).is_some(),
                    changed_files_key,
                    is_last,
                })
            }
            TranscriptRowKind::ChangedFiles(turn_id) => {
                let visible_files_key = self
                    .changed_files_visible_counts(session, turn_id)
                    .map_or(0, |(count, can_expand)| {
                        1 + count * 2 + usize::from(can_expand)
                    });
                (visible_files_key > 0).then_some(TranscriptRowHeightKey::ChangedFiles {
                    turn_id,
                    visible_files_key,
                    is_first,
                    is_last,
                })
            }
            TranscriptRowKind::WorkingIndicator => None,
        }
    }

    pub(super) fn estimate_transcript_row_height(
        &self,
        session: &AgentSession,
        kinds: &[TranscriptRowKind],
        index: usize,
        content_width: f32,
    ) -> Pixels {
        let has_pending_follow_up = matches!(
            kinds.get(index),
            Some(TranscriptRowKind::ResponseFooter(_, message_index))
                if self.pending_follow_up(*message_index).is_some()
        );
        estimate_row_height_with(TranscriptRowEstimateInputs {
            session,
            kinds,
            index,
            content_width,
            body_metrics: self.transcript_markdown_metrics(MarkdownMetrics::BODY),
            user_metrics: self.transcript_markdown_metrics(MarkdownMetrics::USER_MESSAGE),
            compact_metrics: self.transcript_markdown_metrics(MarkdownMetrics::COMPACT),
            expanded_error_details: &self.expanded_error_details,
            activities_expanded: &self.activities_expanded,
            expanded_activity_items: &self.expanded_activity_items,
            expanded_changed_files: &self.expanded_changed_files,
            has_pending_follow_up,
        })
    }

    pub(super) fn harvest_transcript_row_heights(&self) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        if self.transcript_rows_session_id.get() != Some(session_id) {
            return;
        }
        let Some(session) = self.selected_session() else {
            return;
        };
        let list = self.active_transcript_rows();
        let kinds = self.transcript_row_kinds.borrow();
        if list.item_count() != kinds.len() || kinds.is_empty() {
            return;
        }
        let heights = list.measured_heights(0..kinds.len());
        let signature = self.transcript_layout_signature();
        let mut cache = self.transcript_row_heights.borrow_mut();
        for (index, height) in heights.into_iter().enumerate() {
            let Some(height) = height else {
                continue;
            };
            let Some(key) = self.transcript_row_height_key(session, &kinds, index) else {
                continue;
            };
            cache.insert(signature, session_id, key, height);
        }
    }

    pub(super) fn seed_transcript_row_hints(&self, list: &ListState, range: Range<usize>) {
        let count = list.item_count();
        let range = range.start.min(count)..range.end.min(count);
        if range.is_empty() {
            return;
        }
        let kinds = self.transcript_row_kinds.borrow();
        if kinds.len() != count {
            return;
        }
        let Some(session) = self.selected_session() else {
            return;
        };
        let session_id = session.id;
        let signature = self.transcript_layout_signature();
        let content_width = self.transcript_estimate_width();
        let cache = self.transcript_row_heights.borrow();
        let hints = range.clone().map(|index| {
            let cached = self
                .transcript_row_height_key(session, &kinds, index)
                .and_then(|key| cache.get(signature, session_id, &key));
            Some(cached.unwrap_or_else(|| {
                self.estimate_transcript_row_height(session, &kinds, index, content_width)
            }))
        });
        list.set_size_hints(range, hints);
    }

    pub(super) fn remeasure_transcript_tail(&self) {
        self.sync_transcript_rows();
        let count = self.active_transcript_rows().item_count();
        let from = count.saturating_sub(STREAM_REMEASURE_TAIL_ROWS);
        self.remeasure_transcript_rows(from..count);
    }

    pub(super) fn remeasure_transcript_block(&self, block_index: usize) {
        self.remeasure_transcript_row(TranscriptRowKind::TurnBlock(block_index));
        // The live group draws inside the working row, so its disclosures
        // resize that row instead.
        if self.selected_session().and_then(live_activity_block) == Some(block_index) {
            self.remeasure_transcript_row(TranscriptRowKind::WorkingIndicator);
        }
    }

    pub(super) fn remeasure_transcript_message(&self, message_index: usize) {
        self.remeasure_transcript_row(TranscriptRowKind::Message(message_index));
    }

    pub(super) fn remeasure_changed_files(&self, turn_id: Uuid) {
        let target = self
            .selected_session()
            .and_then(|session| response_footer_message_index(session, turn_id))
            .map(|message_index| TranscriptRowKind::ResponseFooter(turn_id, message_index))
            .unwrap_or(TranscriptRowKind::ChangedFiles(turn_id));
        self.remeasure_transcript_row(target);
    }

    pub(super) fn remeasure_transcript_row(&self, target: TranscriptRowKind) {
        self.sync_transcript_rows();
        let row = self
            .transcript_row_kinds
            .borrow()
            .iter()
            .position(|kind| *kind == target);
        if let Some(row) = row {
            self.remeasure_transcript_rows(row..row + 1);
        }
    }
}

// ── Shared pieces ──────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum TranscriptRowKind {
    Message(usize),
    TurnBlock(usize),
    TurnFold(Uuid),
    /// Actions and completion time for one settled response. This is a turn
    /// row rather than part of an assistant message so tool activity that
    /// follows the last text segment can never strand the footer mid-response.
    ResponseFooter(Uuid, usize),
    /// Immutable file stats captured between this turn's pre- and post-turn
    /// checkpoints. Responses with a footer render this inside that row; the
    /// standalone row remains for tool-only turns with nothing to copy.
    ChangedFiles(Uuid),
    /// The live turn's footer — a shimmering "Working" plus the elapsed time. Present
    /// from the moment the prompt lands until the turn settles, so a provider
    /// that has not produced a chunk yet still shows visible progress, and a
    /// streaming one shows it below whatever content has arrived.
    WorkingIndicator,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TranscriptNavigationTurn {
    pub message_id: Uuid,
    pub message_index: usize,
    pub row_index: usize,
    pub prompt: String,
    pub response: String,
}

/// Reports embedded in an ongoing turn are work, even though providers
/// receive them as user input. A standalone /agent report opens its own turn;
/// a turn the provider started on its own has no opening message, so a report
/// there is embedded even as its first message.
pub(super) fn is_embedded_report(
    messages: &[Message],
    turns: &[crate::model::AgentTurn],
    index: usize,
) -> bool {
    let message = &messages[index];
    let Some(turn_id) = message.turn_id else {
        return false;
    };
    message.role == MessageRole::User
        && message.display_content.is_some()
        && message.content.starts_with("<subagent ")
        && message.content.ends_with("</subagent>")
        && ((index > 0 && messages[index - 1].turn_id == Some(turn_id))
            || turns
                .iter()
                .rev()
                .any(|turn| turn.id == turn_id && turn.provider_initiated))
}

pub(super) fn transcript_navigation_turns(
    session: &AgentSession,
    row_kinds: &[TranscriptRowKind],
) -> Vec<TranscriptNavigationTurn> {
    let user_message_indexes = session
        .messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            (message.role == MessageRole::User
                && !is_embedded_report(&session.messages, &session.turns, index))
            .then_some(index)
        })
        .collect::<Vec<_>>();

    // Message rows keep ascending message order through folding, so one cursor
    // walk resolves every prompt's row. A `position` scan from the top per
    // turn made this quadratic over a long session.
    let mut row_cursor = 0;
    let mut turns = Vec::with_capacity(user_message_indexes.len());
    for (turn_index, message_index) in user_message_indexes.iter().copied().enumerate() {
        let Some(message) = session.messages.get(message_index) else {
            continue;
        };
        let row_index = loop {
            match row_kinds.get(row_cursor) {
                None => break None,
                Some(TranscriptRowKind::Message(row_message)) if *row_message >= message_index => {
                    break (*row_message == message_index).then_some(row_cursor);
                }
                Some(_) => row_cursor += 1,
            }
        };
        let Some(row_index) = row_index else {
            continue;
        };
        let next_user_index = user_message_indexes
            .get(turn_index + 1)
            .copied()
            .unwrap_or(session.messages.len());
        let turn_running = message.turn_id.is_some_and(|turn_id| {
            session
                .turns
                .iter()
                .any(|turn| turn.id == turn_id && turn.status == TurnStatus::Running)
        });
        let response = (!turn_running)
            .then(|| {
                session.messages[message_index + 1..next_user_index]
                    .iter()
                    .rev()
                    .find(|candidate| {
                        candidate.role == MessageRole::Assistant
                            && !candidate.content.trim().is_empty()
                    })
                    .map(|candidate| navigation_preview_snippet(&candidate.content, 240))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        turns.push(TranscriptNavigationTurn {
            message_id: message.id,
            message_index,
            row_index,
            prompt: if message.visible_content().trim().is_empty() {
                message
                    .attachments
                    .iter()
                    .map(|attachment| attachment.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            } else {
                navigation_preview_snippet(message.visible_content(), 100)
            },
            response,
        });
    }
    turns
}

pub(super) fn navigation_preview_snippet(content: &str, max_graphemes: usize) -> String {
    let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut graphemes = normalized.graphemes(true);
    let snippet = graphemes.by_ref().take(max_graphemes).collect::<String>();
    if graphemes.next().is_some() {
        format!("{snippet}…")
    } else {
        snippet
    }
}

pub(super) fn active_navigation_turn_index(
    turn_rows: &[usize],
    scroll_top_row: usize,
    at_transcript_end: bool,
) -> Option<usize> {
    if turn_rows.is_empty() {
        return None;
    }
    if at_transcript_end {
        return Some(turn_rows.len() - 1);
    }
    Some(
        turn_rows
            .partition_point(|row| *row <= scroll_top_row)
            .saturating_sub(1),
    )
}

pub(super) fn navigation_rail_scale(
    turn_index: usize,
    emphasized_turn_index: Option<usize>,
) -> f32 {
    emphasized_turn_index.map_or(0.25, |emphasized| match turn_index.abs_diff(emphasized) {
        0 => 1.0,
        1 => 0.68,
        2 => 0.44,
        _ => 0.25,
    })
}

pub(super) fn navigation_rail_height(turn_count: usize, viewport_height: f32) -> f32 {
    (turn_count as f32 * NAVIGATION_RAIL_TURN_HEIGHT)
        .min(viewport_height * NAVIGATION_RAIL_VIEWPORT_HEIGHT_RATIO)
}

pub(super) fn navigation_rail_fade_visibility(
    offset_y: Pixels,
    max_offset: Pixels,
) -> (bool, bool) {
    let scrolled = -offset_y;
    let threshold = px(0.5);
    (scrolled > threshold, max_offset - scrolled > threshold)
}

pub(super) fn should_show_navigation_rail(
    transcript_scrollable: bool,
    turn_count: usize,
    chat_viewport_width: f32,
) -> bool {
    let content_left = ((chat_viewport_width - CONTENT_MAX_WIDTH) / 2.0).max(20.0);
    let rail_right = NAVIGATION_RAIL_LEFT + NAVIGATION_RAIL_WIDTH;
    transcript_scrollable
        && turn_count >= 2
        && content_left >= rail_right + NAVIGATION_RAIL_CONTENT_GAP
}

/// A provider can split one assistant response into several ordered text
/// messages around reasoning and tool activity. The response footer belongs
/// only to the terminal text part, once the turn has settled.
pub(super) fn assistant_response_footer_index(
    session: &AgentSession,
    message_index: usize,
) -> Option<usize> {
    let message = session.messages.get(message_index)?;
    if message.role != MessageRole::Assistant || message.streaming {
        return None;
    }
    let Some(turn_id) = message.turn_id else {
        return Some(message_index);
    };
    if session
        .turns
        .iter()
        .find(|turn| turn.id == turn_id)
        .is_some_and(|turn| turn.status == TurnStatus::Running)
    {
        return None;
    }
    session.messages.iter().rposition(|candidate| {
        candidate.role == MessageRole::Assistant && candidate.turn_id == Some(turn_id)
    })
}

/// The copy content for the response footer: the turn's *visible* answer.
///
/// Everything before the trailing run of text parts hides behind the turn's
/// "Worked for X" fold, and copying must match what the transcript presents
/// as the message — interim commentary the fold hides stays out, even while
/// the fold is expanded for inspection.
pub(super) fn assistant_response_footer(
    session: &AgentSession,
    message_index: usize,
) -> Option<String> {
    if assistant_response_footer_index(session, message_index) != Some(message_index) {
        return None;
    }
    let message = &session.messages[message_index];
    let Some(turn_id) = message.turn_id else {
        return Some(
            super::follow_up::split_follow_up(&message.content)
                .0
                .to_owned(),
        );
    };
    let rows = turn_rows(session, turn_id);
    Some(
        rows[turn_answer_start(session, &rows)..]
            .iter()
            .filter_map(|row| match *row {
                TranscriptRowKind::Message(index) => session.messages.get(index),
                TranscriptRowKind::TurnBlock(_)
                | TranscriptRowKind::TurnFold(_)
                | TranscriptRowKind::ResponseFooter(_, _)
                | TranscriptRowKind::ChangedFiles(_)
                | TranscriptRowKind::WorkingIndicator => None,
            })
            .filter(|part| part.role == MessageRole::Assistant)
            .map(|part| super::follow_up::split_follow_up(&part.content).0)
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
    )
}

pub(super) fn assistant_response_footer_time(
    session: &AgentSession,
    message_index: usize,
) -> Option<u64> {
    if assistant_response_footer_index(session, message_index) != Some(message_index) {
        return None;
    }
    let message = &session.messages[message_index];
    let completed_at = message.turn_id.and_then(|turn_id| {
        session
            .turns
            .iter()
            .find(|turn| turn.id == turn_id)
            .and_then(|turn| turn.completed_at)
    });
    Some(completed_at.unwrap_or(message.created_at))
}

/// The assistant message whose content and identity back a settled turn's
/// footer row. Blank/tool-only turns have no copy action and therefore no
/// footer row.
pub(super) fn response_footer_message_index(
    session: &AgentSession,
    turn_id: Uuid,
) -> Option<usize> {
    let rows = turn_rows(session, turn_id);
    response_footer_message_index_from_rows(session, &rows)
}

pub(super) fn transcript_row_splice(
    previous: &[TranscriptRowKind],
    next: &[TranscriptRowKind],
) -> Option<(Range<usize>, usize)> {
    let prefix = previous
        .iter()
        .zip(next)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = previous[prefix..]
        .iter()
        .rev()
        .zip(next[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_end = previous.len() - suffix;
    let new_count = next.len() - prefix - suffix;

    (prefix != old_end || new_count != 0).then_some((prefix..old_end, new_count))
}

/// Leading space above a short, bottom-aligned transcript, or `None` when the
/// content height is unknown.
///
/// `None` matters more than the arithmetic: rows that have not been measured
/// yet report no bounds, and treating that as a zero-height document asks for a
/// leading space of the entire viewport — which pushes every row off screen and
/// leaves the transcript blank until the reader scrolls it back.
pub(super) fn disclosure_leading_space(
    viewport_height: Pixels,
    content_height: Option<Pixels>,
) -> Option<Pixels> {
    content_height.map(|height| (viewport_height - height).max(Pixels::ZERO))
}

pub(super) fn transcript_anchor_end_space(
    viewport_height: Pixels,
    anchored_tail_height: Pixels,
) -> Pixels {
    (viewport_height - anchored_tail_height).max(Pixels::ZERO)
}

/// Whether the transcript needs an explicit affordance for returning to its
/// tail, or `None` when the tail's position is unknowable this frame. A
/// measured scroll range is required because disclosure pinning can leave
/// `is_scrolled` set after a collapse removes all overflow. The final row's
/// bounds then distinguish the tail position for both list alignments:
/// `ListScrollEvent::is_scrolled` alone stays true at the bottom of the
/// top-aligned list used while a turn is anchored.
///
/// The caller holds the previous answer through `None` rather than resolving
/// it. Every stream commit remeasures the tail rows, so the frame after each
/// one has no bounds to read, and answering "show" into that silence blinks the
/// button against the measured frames in between — at commit cadence, for as
/// long as the reader sits at the tail without following it.
pub(super) fn should_show_scroll_to_bottom(
    is_scrolled: bool,
    anchor_following: bool,
    transcript_scrollable: bool,
    viewport_bottom: Pixels,
    tail_bottom: Option<Pixels>,
    end_space: Pixels,
) -> Option<bool> {
    if !is_scrolled || anchor_following || !transcript_scrollable {
        return Some(false);
    }

    Some(!transcript_rests_at_tail(
        viewport_bottom,
        tail_bottom,
        end_space,
    )?)
}

/// Whether the transcript currently sits at the end of its content, or `None`
/// while the last row is unmeasured and its position is unknowable.
///
/// `None` is not `false`. The stream remeasures the tail on every commit, so a
/// wheel scroll can easily settle on a frame that cannot answer; a caller
/// waiting to re-engage tail following has to ask again rather than conclude
/// the reader stopped short of the tail.
pub(super) fn transcript_rests_at_tail(
    viewport_bottom: Pixels,
    tail_bottom: Option<Pixels>,
    end_space: Pixels,
) -> Option<bool> {
    Some(tail_bottom? + end_space <= viewport_bottom + px(0.5))
}

pub(super) fn maintain_transcript_anchor(
    transcript_rows: &ListState,
    anchor_row: usize,
    anchor_following: bool,
    end_space: Pixels,
) -> bool {
    if !anchor_following || end_space <= Pixels::ZERO {
        return false;
    }

    // A bottom-aligned GPUI list represents its pinned tail as no logical
    // scroll offset. While a response row is being remeasured, the retained
    // end spacer and the newly expanded content briefly overflow together;
    // without an explicit item offset that overflow is taken from the top of
    // the user row. Reassert the turn anchor in the same layout pass.
    transcript_rows.scroll_to(ListOffset {
        item_ix: anchor_row,
        offset_in_item: Pixels::ZERO,
    });
    true
}

pub(super) const ACTIVITY_IMAGE_WIDTH: f32 = 300.0;
pub(super) const ACTIVITY_IMAGE_HEIGHT: f32 = 200.0;

/// Interleave live turn blocks at the exact message boundary where their
/// provider events arrived. `anchors[n] == 2` means block `n` renders after
/// messages 0 and 1, before message 2.
pub(super) fn transcript_row_kinds(
    message_count: usize,
    anchors: &[usize],
) -> Vec<TranscriptRowKind> {
    let mut blocks_after = vec![Vec::new(); message_count + 1];
    for (block_index, anchor) in anchors.iter().copied().enumerate() {
        blocks_after[anchor.min(message_count)].push(block_index);
    }
    let mut rows = Vec::with_capacity(message_count + anchors.len());
    rows.extend(
        blocks_after[0]
            .iter()
            .copied()
            .map(TranscriptRowKind::TurnBlock),
    );
    for message_index in 0..message_count {
        rows.push(TranscriptRowKind::Message(message_index));
        rows.extend(
            blocks_after[message_index + 1]
                .iter()
                .copied()
                .map(TranscriptRowKind::TurnBlock),
        );
    }
    rows
}

/// Fingerprint of every field [`fold_transcript`] reads, so a frame
/// can tell a settled transcript from a changed one without refolding it.
///
/// Keep this in step with that function and with [`row_turn_id`]. A field they
/// consult but this one misses leaves the cached rows stale, and stale rows
/// fall back to `Message(n)` — silently dropping every reasoning block and tool
/// activity from the transcript. Cheap mixing, not a real hash: this runs on
/// the frame path, and the values it folds in are already well distributed.
pub(super) fn transcript_rows_fingerprint(
    session: &AgentSession,
    expanded_turns: &HashSet<Uuid>,
) -> u64 {
    let mut hash = mix_uuid(EMPTY_TRANSCRIPT_FINGERPRINT, session.id);

    // The working indicator row exists only while the session is busy, and a
    // driver error can drop the busy status without touching any turn — the
    // turn statuses below would hold still while the rows moved.
    hash = mix(hash, session.status.is_busy() as u64);
    hash = mix(hash, (session.provider == ProviderKind::Claude) as u64);

    hash = mix(hash, session.messages.len() as u64);
    for (index, message) in session.messages.iter().enumerate() {
        hash = mix(hash, message.role as u64);
        if message.role == MessageRole::User {
            hash = mix(
                hash,
                is_embedded_report(&session.messages, &session.turns, index) as u64,
            );
        }
        hash = mix_turn_id(hash, message.turn_id);
        // The fold counts a blank text part as work, so a part crossing that
        // line moves rows. `trim` stops at the first non-space character, so
        // this stays a per-message constant on the frame path.
        hash = mix(hash, message.content.trim().is_empty() as u64);
    }

    hash = mix(hash, session.transcript_blocks.len() as u64);
    for block in &session.transcript_blocks {
        // An in-flight activity block re-anchors itself, so the anchor has to
        // be folded in rather than assumed fixed at insertion.
        hash = mix(hash, block.after_message as u64);
        hash = mix_turn_id(hash, block.turn_id);
        hash = mix(
            hash,
            block
                .activities
                .first()
                .is_some_and(ActivityItem::is_standalone) as u64,
        );
        // Review results are immutable once complete. Completion can replace
        // a forked sheet with the native one before the turn itself settles.
        if let Some(activity) = block.activities.first().filter(|a| a.is_review_report()) {
            hash = mix_uuid(hash, activity.id);
            hash = mix(hash, activity.is_review_skill() as u64);
            hash = mix(hash, activity.complete as u64);
            hash = mix(hash, activity.failed as u64);
            hash = mix(hash, activity.output.as_ref().map_or(0, String::len) as u64);
            hash = mix(
                hash,
                activity.arguments.as_ref().map_or(0, String::len) as u64,
            );
        }
        // Generated-image identity decides whether its standalone preview is
        // already present in the settled answer. The daemon externalizes image
        // bytes, so these are small paths/blob references, never image decoding.
        if let Some(activity) = block.activities.first()
            && activity.kind == ActivityKind::ImageGeneration
        {
            hash = mix(hash, activity.complete as u64);
            hash = mix(hash, activity.failed as u64);
            hash = mix(hash, activity.image_urls.len() as u64);
            for reference in activity.output.iter().chain(activity.image_urls.iter()) {
                hash = mix(hash, reference.len() as u64);
                hash = reference
                    .bytes()
                    .fold(hash, |hash, byte| mix(hash, byte as u64));
            }
        }
    }

    hash = mix(hash, session.turns.len() as u64);
    for turn in &session.turns {
        hash = mix_uuid(hash, turn.id);
        hash = mix(hash, turn.status as u64);
        hash = mix(
            hash,
            turn.checkpoint.as_ref().is_some_and(|checkpoint| {
                checkpoint.status == CheckpointStatus::Ready && !checkpoint.files.is_empty()
            }) as u64,
        );
    }

    // A set has no stable iteration order, so combine its members with an
    // order-independent sum instead of folding them in sequence.
    let expanded = expanded_turns.iter().fold(0u64, |combined, turn_id| {
        combined.wrapping_add(mix_uuid(EMPTY_TRANSCRIPT_FINGERPRINT, *turn_id))
    });
    mix(mix(hash, expanded_turns.len() as u64), expanded)
}

/// The fingerprint of "no session selected", and the seed everything else
/// mixes its session id into.
pub(super) const EMPTY_TRANSCRIPT_FINGERPRINT: u64 = 0xcbf2_9ce4_8422_2325;

const FINGERPRINT_PRIME: u64 = 0x0000_0100_0000_01b3;

pub(super) fn mix(hash: u64, value: u64) -> u64 {
    (hash ^ value).wrapping_mul(FINGERPRINT_PRIME)
}

pub(super) fn mix_uuid(hash: u64, id: Uuid) -> u64 {
    let bits = id.as_u128();
    mix(mix(hash, bits as u64), (bits >> 64) as u64)
}

fn mix_turn_id(hash: u64, turn_id: Option<Uuid>) -> u64 {
    match turn_id {
        Some(turn_id) => mix_uuid(hash, turn_id),
        None => mix(hash, u64::MAX),
    }
}

/// A settled turn presents its answer — the trailing run of assistant text —
/// under a single work summary row standing in for everything that came
/// before it: reasoning, tool activity and interim commentary alike.
///
/// That summary belongs at the *top* of the turn, where the work began. It
/// used to be anchored at the first row it hid, which left it stranded mid-turn
/// whenever the agent thought before it spoke — a divider reading "Worked for
/// 19 seconds" with more work listed below it, as if the response had been cut
/// in half. Expanding it restores the turn's full order in place.
///
/// Return the visible row kinds and the revealed work rows together so paint
/// can distinguish process from answer without repeating the turn walk.
///
/// Every field this reads is fingerprinted by [`transcript_rows_fingerprint`]
/// so frames can skip the fold; consult a new one and that must learn it too.
fn fold_transcript(
    session: &AgentSession,
    expanded_turns: &HashSet<Uuid>,
    reviews: &mut HashMap<Uuid, code_review::CachedReview>,
) -> (Vec<TranscriptRowKind>, HashSet<TranscriptRowKind>) {
    let mut superseded = HashSet::new();
    let reports = code_review::review_rows(session, reviews, &mut superseded);
    let anchors = session
        .transcript_blocks
        .iter()
        .map(|block| block.after_message)
        .collect::<Vec<_>>();
    let raw_rows = transcript_row_kinds(session.messages.len(), &anchors);
    let mut hidden_rows = HashSet::new();
    let mut work_rows = HashSet::new();
    let mut fold_anchors = HashMap::new();
    let mut response_footers = HashMap::new();

    for turn in &session.turns {
        if turn.status == TurnStatus::Running {
            continue;
        }
        let turn_rows = turn_rows(session, turn.id);
        let answer_start = turn_answer_start(session, &turn_rows);
        // Like response footers, this reads immutable settled answer text.
        // A turn's status change invalidates the row cache once at settlement;
        // no Markdown parsing is added to the per-frame fingerprint or rows.
        let answer_images = if turn_rows[..answer_start].iter().any(|row| {
            matches!(row, TranscriptRowKind::TurnBlock(index)
                if session.transcript_blocks[*index].activities.iter().any(|activity|
                    activity.kind == ActivityKind::ImageGeneration
                        && activity.complete && !activity.failed && !activity.image_urls.is_empty()))
        }) {
            answer_image_references(session, &turn_rows[answer_start..])
        } else {
            HashSet::new()
        };
        if let Some(message_index) = response_footer_message_index_from_rows(session, &turn_rows) {
            response_footers.insert(turn.id, message_index);
        }
        let mut hidden = turn_rows[..answer_start]
            .iter()
            .copied()
            .filter(|row| match row {
                TranscriptRowKind::TurnBlock(index) => {
                    let activities = &session.transcript_blocks[*index].activities;
                    !activities.first().is_some_and(ActivityItem::is_standalone)
                        || activities.iter().all(|activity| {
                            generated_image_repeated_in_answer(activity, &answer_images)
                        })
                }
                _ => true,
            })
            .collect::<Vec<_>>();
        // Keep Claude's original list available through the work disclosure,
        // copy and search. Short recaps and separate messages stay visible.
        if turn.status == TurnStatus::Completed
            && let Some(sheets) = reports.get(&turn.id)
        {
            hidden.extend(turn_rows[answer_start..].iter().copied().filter(|row| {
                matches!(*row, TranscriptRowKind::Message(index)
                    if sheets.iter().any(|sheet| sheet.repeats_findings(&session.messages[index])))
            }));
        }
        let Some(anchor) = hidden.first().copied() else {
            continue;
        };
        // When the repeated list is the only folded row, keep the work
        // disclosure above the sheet, where it sits for ordinary tool work.
        let anchor = if reports.contains_key(&turn.id) {
            turn_rows[0]
        } else {
            anchor
        };
        fold_anchors.insert(anchor, turn.id);
        hidden_rows.extend(hidden.iter().copied());
        if expanded_turns.contains(&turn.id) {
            work_rows.extend(hidden.iter().copied());
        }
    }

    let mut rows = Vec::with_capacity(raw_rows.len() + fold_anchors.len() + 1);
    for row in raw_rows {
        if let Some(turn_id) = fold_anchors.get(&row).copied() {
            rows.push(TranscriptRowKind::TurnFold(turn_id));
        }
        if superseded.contains(&row) {
            continue;
        }
        let expanded =
            row_turn_id(session, row).is_some_and(|turn_id| expanded_turns.contains(&turn_id));
        if expanded || !hidden_rows.contains(&row) {
            rows.push(row);
        }
    }
    // A busy session with a live turn closes with the working indicator. The
    // busy check matters on its own: a driver error can fail the session while
    // its turn is still marked running, and "Working" over a failure misleads.
    if session.status.is_busy() && session.active_turn_id().is_some() {
        rows.push(TranscriptRowKind::WorkingIndicator);
    }

    // A response with copyable assistant text renders its file summary inside
    // the footer row. Only turns without a footer need a standalone row;
    // derive its insertion point from the already-folded rows so it lands
    // after the visible `Worked for …` disclosure and before the next prompt.
    let settled_without_footer = |turn: &&crate::model::AgentTurn| {
        turn.status != TurnStatus::Running && !response_footers.contains_key(&turn.id)
    };
    let changed_turns = session
        .turns
        .iter()
        .filter(settled_without_footer)
        .filter(|turn| {
            turn.checkpoint.as_ref().is_some_and(|checkpoint| {
                checkpoint.status == CheckpointStatus::Ready && !checkpoint.files.is_empty()
            })
        })
        .map(|turn| turn.id)
        .collect::<HashSet<_>>();
    if !changed_turns.is_empty() {
        let mut last_row_by_turn = HashMap::new();
        for (index, row) in rows.iter().copied().enumerate() {
            if let Some(turn_id) = row_turn_id(session, row)
                && changed_turns.contains(&turn_id)
            {
                last_row_by_turn.insert(turn_id, index);
            }
        }
        let summary_after_row = last_row_by_turn
            .into_iter()
            .map(|(turn_id, index)| (index, turn_id))
            .collect::<HashMap<_, _>>();
        let mut with_summaries = Vec::with_capacity(rows.len() + 2 * summary_after_row.len());
        for (index, row) in rows.into_iter().enumerate() {
            with_summaries.push(row);
            if let Some(turn_id) = summary_after_row.get(&index).copied() {
                if changed_turns.contains(&turn_id) {
                    with_summaries.push(TranscriptRowKind::ChangedFiles(turn_id));
                }
            }
        }
        rows = with_summaries;
    }

    // Footer actions belong to the response as a whole, not to whichever text
    // message happened to arrive last. Insert one after the turn's final
    // visible row, which may be answer text, tool activity, or a collapsed work
    // disclosure. The message index supplies stable copy/fork identity without
    // deciding the footer's position.
    if response_footers.is_empty() {
        return (rows, work_rows);
    }

    let mut last_row_by_turn = HashMap::new();
    for (index, row) in rows.iter().copied().enumerate() {
        if let Some(turn_id) = row_turn_id(session, row)
            && response_footers.contains_key(&turn_id)
        {
            last_row_by_turn.insert(turn_id, index);
        }
    }
    let footer_after_row = last_row_by_turn
        .into_iter()
        .filter_map(|(turn_id, index)| {
            response_footers
                .get(&turn_id)
                .copied()
                .map(|message_index| (index, (turn_id, message_index)))
        })
        .collect::<HashMap<_, _>>();
    let mut with_footers = Vec::with_capacity(rows.len() + footer_after_row.len());
    for (index, row) in rows.into_iter().enumerate() {
        with_footers.push(row);
        if let Some((turn_id, message_index)) = footer_after_row.get(&index).copied() {
            with_footers.push(TranscriptRowKind::ResponseFooter(turn_id, message_index));
        }
    }
    (with_footers, work_rows)
}

fn image_reference_identity(reference: &str) -> String {
    url::Url::parse(reference)
        .ok()
        .and_then(|url| url.to_file_path().ok())
        .map_or_else(
            || reference.to_owned(),
            |path| path.to_string_lossy().into_owned(),
        )
}

fn answer_image_references(
    session: &AgentSession,
    answer_rows: &[TranscriptRowKind],
) -> HashSet<String> {
    use md::parser::Block;

    fn collect(block: &Block, references: &mut HashSet<String>) {
        match block {
            Block::Image { url, .. }
                if !url.starts_with(raku_protocol::attachments::ATTACHMENT_SCHEME) =>
            {
                references.insert(image_reference_identity(url));
            }
            Block::BlockQuote { children } => {
                for child in children {
                    collect(child, references);
                }
            }
            Block::List { items, .. } => {
                for item in items {
                    for child in &item.blocks {
                        collect(child, references);
                    }
                }
            }
            _ => {}
        }
    }

    let mut references = HashSet::new();
    for row in answer_rows {
        if let TranscriptRowKind::Message(index) = row
            && let Some(message) = session.messages.get(*index)
        {
            // Read the same blocks the renderer displays: images inside table
            // cells/headings become alt text, and math/code never becomes an image.
            for top in md::parser::parse(message.visible_content()).blocks {
                collect(&top.block, &mut references);
            }
        }
    }
    references
}

fn generated_image_repeated_in_answer(
    activity: &ActivityItem,
    answer_images: &HashSet<String>,
) -> bool {
    activity.kind == ActivityKind::ImageGeneration
        && activity.complete
        && !activity.failed
        && !activity.image_urls.is_empty()
        && (activity
            .image_urls
            .iter()
            .all(|reference| answer_images.contains(&image_reference_identity(reference)))
            || (activity.image_urls.len() == 1
                && activity.output.as_deref().is_some_and(|output| {
                    answer_images.contains(&image_reference_identity(output))
                })))
}

#[cfg(test)]
pub(super) fn folded_transcript_rows(
    session: &AgentSession,
    expanded_turns: &HashSet<Uuid>,
) -> (Vec<TranscriptRowKind>, HashSet<TranscriptRowKind>) {
    fold_transcript(session, expanded_turns, &mut HashMap::new())
}

#[cfg(test)]
pub(super) fn folded_transcript_row_kinds(
    session: &AgentSession,
    expanded_turns: &HashSet<Uuid>,
) -> Vec<TranscriptRowKind> {
    folded_transcript_rows(session, expanded_turns).0
}

/// The rows the turn *produced*, in transcript order: its assistant text parts
/// merged with its blocks at their anchors, exactly the turn's subsequence of
/// [`transcript_row_kinds`]. The user's prompt opens a turn and carries its id,
/// but it is the heading the fold sits under, never part of what folds away —
/// so it is not one of the turn's rows.
///
/// Both the fold and the response footer's copy content derive from this, so
/// what gets copied is by construction what the fold leaves visible.
fn turn_rows(session: &AgentSession, turn_id: Uuid) -> Vec<TranscriptRowKind> {
    let message_count = session.messages.len();
    // A block with (clamped) anchor `n` renders before message `n`, and blocks
    // sharing an anchor keep their insertion order — the stable sort mirrors
    // the bucket traversal in `transcript_row_kinds`.
    let mut blocks = session
        .transcript_blocks
        .iter()
        .enumerate()
        .filter(|(_, block)| block.turn_id == Some(turn_id))
        .map(|(block_index, block)| (block.after_message.min(message_count), block_index))
        .collect::<Vec<_>>();
    blocks.sort_by_key(|(anchor, _)| *anchor);
    let mut blocks = blocks.into_iter().peekable();

    let mut rows = Vec::new();
    for (message_index, message) in session.messages.iter().enumerate() {
        while let Some((_, block_index)) = blocks.next_if(|(anchor, _)| *anchor <= message_index) {
            rows.push(TranscriptRowKind::TurnBlock(block_index));
        }
        if message.turn_id == Some(turn_id)
            && (message.role == MessageRole::Assistant
                || is_embedded_report(&session.messages, &session.turns, message_index))
        {
            rows.push(TranscriptRowKind::Message(message_index));
        }
    }
    rows.extend(blocks.map(|(_, block_index)| TranscriptRowKind::TurnBlock(block_index)));
    rows
}

fn response_footer_message_index_from_rows(
    session: &AgentSession,
    turn_rows: &[TranscriptRowKind],
) -> Option<usize> {
    let message_index = turn_rows.iter().rev().find_map(|row| match *row {
        TranscriptRowKind::Message(index) => {
            (session.messages[index].role == MessageRole::Assistant).then_some(index)
        }
        TranscriptRowKind::TurnBlock(_)
        | TranscriptRowKind::TurnFold(_)
        | TranscriptRowKind::ResponseFooter(_, _)
        | TranscriptRowKind::ChangedFiles(_)
        | TranscriptRowKind::WorkingIndicator => None,
    })?;
    let message = session.messages.get(message_index)?;
    if message.streaming {
        return None;
    }
    turn_rows
        .iter()
        .filter_map(|row| match *row {
            TranscriptRowKind::Message(message_index) => session.messages.get(message_index),
            TranscriptRowKind::TurnBlock(_)
            | TranscriptRowKind::TurnFold(_)
            | TranscriptRowKind::ResponseFooter(_, _)
            | TranscriptRowKind::ChangedFiles(_)
            | TranscriptRowKind::WorkingIndicator => None,
        })
        .any(|message| message.role == MessageRole::Assistant && !message.content.trim().is_empty())
        .then_some(message_index)
}

/// Where the turn's answer begins within its own rows: the trailing run of
/// assistant text parts. Everything before that is work and folds.
///
/// A blank part renders nothing, so it counts as work rather than extending the
/// run backwards over the reasoning and tool calls between it and the answer.
/// A turn that produced no text at all — interrupted, or pure tool output — has
/// no answer, and all of it folds.
fn turn_answer_start(session: &AgentSession, turn_rows: &[TranscriptRowKind]) -> usize {
    let is_answer_text = |row: &TranscriptRowKind| match *row {
        TranscriptRowKind::Message(message_index) => {
            session.messages.get(message_index).is_some_and(|message| {
                message.role == MessageRole::Assistant && !message.content.trim().is_empty()
            })
        }
        TranscriptRowKind::TurnBlock(_)
        | TranscriptRowKind::TurnFold(_)
        | TranscriptRowKind::ResponseFooter(_, _)
        | TranscriptRowKind::ChangedFiles(_)
        | TranscriptRowKind::WorkingIndicator => false,
    };
    let Some(last_text) = turn_rows.iter().rposition(is_answer_text) else {
        return turn_rows.len();
    };
    turn_rows[..last_text]
        .iter()
        .rposition(|row| !is_answer_text(row))
        .map_or(0, |index| index + 1)
}

fn row_turn_id(session: &AgentSession, row: TranscriptRowKind) -> Option<Uuid> {
    match row {
        TranscriptRowKind::Message(index) => session.messages.get(index)?.turn_id,
        TranscriptRowKind::TurnBlock(index) => session.transcript_blocks.get(index)?.turn_id,
        TranscriptRowKind::TurnFold(turn_id) => Some(turn_id),
        TranscriptRowKind::ResponseFooter(turn_id, _) => Some(turn_id),
        TranscriptRowKind::ChangedFiles(turn_id) => Some(turn_id),
        TranscriptRowKind::WorkingIndicator => None,
    }
}

/// The response owning a row for cross-row hover affordances. A user's prompt
/// opens the turn but is not part of the response, so hovering it must not
/// reveal the assistant footer.
pub(super) fn response_row_turn_id(session: &AgentSession, row: TranscriptRowKind) -> Option<Uuid> {
    match row {
        TranscriptRowKind::Message(index) => {
            session
                .messages
                .get(index)
                .filter(|message| message.role == MessageRole::Assistant)?
                .turn_id
        }
        TranscriptRowKind::WorkingIndicator => None,
        TranscriptRowKind::TurnBlock(_)
        | TranscriptRowKind::TurnFold(_)
        | TranscriptRowKind::ResponseFooter(_, _)
        | TranscriptRowKind::ChangedFiles(_) => row_turn_id(session, row),
    }
}

pub(super) fn turn_fold_label(session: &AgentSession, turn_id: Uuid) -> String {
    let Some(turn) = session.turns.iter().find(|turn| turn.id == turn_id) else {
        return tr!("transcript.worked");
    };
    let seconds = turn
        .completed_at
        .unwrap_or_else(unix_time)
        .saturating_sub(turn.started_at)
        .max(1);
    let duration = format_worked_duration(seconds);
    if turn.status == TurnStatus::Interrupted {
        tr!("transcript.you_stopped_after", duration = duration)
    } else {
        tr!("transcript.worked_for", duration = duration)
    }
}

pub(super) fn format_worked_duration(seconds: u64) -> String {
    fn unit(value: u64, singular_key: &str, plural_key: &str) -> String {
        if value == 1 {
            tr!(singular_key, count = value)
        } else {
            tr!(plural_key, count = value)
        }
    }

    match seconds {
        0..=59 => unit(seconds, "duration.second", "duration.seconds"),
        60..=3599 => {
            let minutes = seconds / 60;
            let seconds = seconds % 60;
            if seconds == 0 {
                unit(minutes, "duration.minute", "duration.minutes")
            } else {
                tr!(
                    "duration.two_units",
                    first = unit(minutes, "duration.minute", "duration.minutes"),
                    second = unit(seconds, "duration.second", "duration.seconds")
                )
            }
        }
        _ => {
            let hours = seconds / 3600;
            let minutes = (seconds % 3600) / 60;
            if minutes == 0 {
                unit(hours, "duration.hour", "duration.hours")
            } else {
                tr!(
                    "duration.two_units",
                    first = unit(hours, "duration.hour", "duration.hours"),
                    second = unit(minutes, "duration.minute", "duration.minutes")
                )
            }
        }
    }
}

/// The live indicator's elapsed label: "9s", "1m 5s", "1h 2m". Compact where
/// [`format_worked_duration`] is prose — the settled fold reads as a sentence,
/// while this one ticks every second beside the shimmering label.
pub(super) fn format_working_elapsed(seconds: u64) -> String {
    match seconds {
        0..=59 => tr!("duration.seconds_short", count = seconds),
        60..=3599 => {
            let minutes = seconds / 60;
            match seconds % 60 {
                0 => tr!("duration.minutes_short", count = minutes),
                seconds => tr!(
                    "duration.two_units",
                    first = tr!("duration.minutes_short", count = minutes),
                    second = tr!("duration.seconds_short", count = seconds)
                ),
            }
        }
        _ => {
            let hours = seconds / 3600;
            match (seconds % 3600) / 60 {
                0 => tr!("duration.hours_short", count = hours),
                minutes => tr!(
                    "duration.two_units",
                    first = tr!("duration.hours_short", count = hours),
                    second = tr!("duration.minutes_short", count = minutes)
                ),
            }
        }
    }
}

/// Whether this user message is the prompt that opened its turn.
///
/// A steer accepted mid-turn joins the running turn as another user message,
/// so a turn can hold several. Only the opening prompt is a rewind boundary —
/// checkpoints and provider rollback are per turn, not per message. Messages
/// of a turn are contiguous, so this walks back only while the turn id holds
/// rather than scanning the session, which a per-frame row builder must avoid.
pub(super) fn message_opens_turn(messages: &[Message], message_index: usize) -> bool {
    let Some(turn_id) = messages
        .get(message_index)
        .filter(|message| message.role == MessageRole::User)
        .and_then(|message| message.turn_id)
    else {
        return false;
    };
    !messages[..message_index]
        .iter()
        .rev()
        .take_while(|earlier| earlier.turn_id == Some(turn_id))
        .any(|earlier| earlier.role == MessageRole::User)
}

/// The opening prompt of `message_index`'s turn when that turn is the
/// session's latest and it failed: what a retry resubmits. An earlier failed
/// turn is not retryable — rewinding to it would discard every turn after it.
/// The latest turn's messages are the transcript's tail, so the walk is
/// bounded by that one turn.
pub(super) fn failed_latest_turn_opening(
    session: &AgentSession,
    message_index: usize,
) -> Option<usize> {
    let turn_id = session.messages.get(message_index)?.turn_id?;
    session
        .turns
        .last()
        .filter(|turn| turn.id == turn_id && turn.status == TurnStatus::Failed)?;
    session
        .messages
        .iter()
        .enumerate()
        .rev()
        .take_while(|(_, message)| message.turn_id == Some(turn_id))
        .filter(|(_, message)| message.role == MessageRole::User)
        .last()
        .map(|(index, _)| index)
}

pub(super) fn message_starts_followup_turn(
    messages: &[Message],
    turns: &[crate::model::AgentTurn],
    message_index: usize,
) -> bool {
    messages
        .get(message_index)
        .is_some_and(|message| message.role == MessageRole::User)
        && !is_embedded_report(messages, turns, message_index)
        && messages[..message_index]
            .iter()
            .any(|message| message.role == MessageRole::User)
}

fn wrapped_line_count(text: &str, max_width: f32, text_size: f32) -> usize {
    wrapped_line_count_with_advance(text, max_width, text_size * 0.52, text_size.max(1.0))
}

fn wrapped_line_count_with_advance(
    text: &str,
    max_width: f32,
    ascii_advance: f32,
    wide_advance: f32,
) -> usize {
    if text.is_empty() {
        return 1;
    }
    let available = max_width.max(wide_advance.max(1.0));
    let total_advance: f32 = text
        .chars()
        .map(|ch| {
            if (ch as u32) >= 0x1100 {
                wide_advance
            } else {
                ascii_advance
            }
        })
        .sum();
    (total_advance / available).ceil().max(1.0) as usize
}

fn parse_fence_opener(trimmed_start: &str) -> Option<(char, usize)> {
    let marker = trimmed_start.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let len = trimmed_start
        .bytes()
        .take_while(|&b| b as char == marker)
        .count();
    if len < 3 {
        return None;
    }
    let info = &trimmed_start[len..];
    (marker != '`' || !info.contains('`')).then_some((marker, len))
}

fn is_fence_closer(trimmed_start: &str, marker: char, open_len: usize) -> bool {
    let len = trimmed_start
        .bytes()
        .take_while(|&b| b as char == marker)
        .count();
    len >= open_len && trimmed_start[len..].trim().is_empty()
}

fn parse_heading_line(trimmed: &str) -> Option<(u8, &str)> {
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &trimmed[level..];
    if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
        Some((level as u8, rest.trim()))
    } else {
        None
    }
}

fn is_thematic_break(trimmed: &str) -> bool {
    let Some(marker) = trimmed.chars().find(|ch| !ch.is_whitespace()) else {
        return false;
    };
    if !matches!(marker, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == marker {
            count += 1;
        } else if !ch.is_whitespace() {
            return false;
        }
    }
    count >= 3
}

fn is_table_separator_row(trimmed: &str) -> bool {
    let mut has_dash = false;
    trimmed.bytes().all(|b| {
        if b == b'-' {
            has_dash = true;
        }
        matches!(b, b'|' | b'-' | b':' | b' ' | b'\t')
    }) && has_dash
}

fn strip_list_prefix(trimmed_start: &str) -> Option<&str> {
    if let Some(rest) = trimmed_start
        .strip_prefix("- ")
        .or_else(|| trimmed_start.strip_prefix("* "))
        .or_else(|| trimmed_start.strip_prefix("+ "))
    {
        return Some(rest);
    }
    let digits = trimmed_start
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits == 0 || digits > 9 {
        return None;
    }
    trimmed_start[digits..]
        .strip_prefix(". ")
        .or_else(|| trimmed_start[digits..].strip_prefix(") "))
}

/// Fast single-pass height estimate for unmeasured Markdown rows so long
/// virtualized lists have accurate scrollbar geometry before scrolling.
pub(super) fn estimate_markdown_height(text: &str, width: f32, metrics: MarkdownMetrics) -> f32 {
    if text.trim().is_empty() {
        return 0.0;
    }

    enum ScanState {
        Normal,
        Code {
            marker: char,
            len: usize,
            lines: usize,
        },
        Math,
    }

    let width = width.max(80.0);
    let code_width = (width - 22.0).max(80.0);
    let mut state = ScanState::Normal;
    let mut total = 0.0f32;
    let mut has_block = false;
    let mut in_paragraph = false;
    let mut in_list = false;
    let mut in_table = false;

    for line in text.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let trimmed_start = &line[indent..];
        let trimmed = trimmed_start.trim();

        match &mut state {
            ScanState::Code { marker, len, lines } => {
                if indent <= 3 && is_fence_closer(trimmed_start, *marker, *len) {
                    total += 47.0 + (*lines).max(1) as f32 * metrics.code_line_height;
                    state = ScanState::Normal;
                } else {
                    *lines += wrapped_line_count_with_advance(
                        line,
                        code_width,
                        metrics.code_text_size * 0.60,
                        metrics.code_text_size * 1.15,
                    );
                }
                continue;
            }
            ScanState::Math => {
                if trimmed == "$$" {
                    total += 48.0;
                    state = ScanState::Normal;
                }
                continue;
            }
            ScanState::Normal => {}
        }

        if trimmed.is_empty() {
            in_paragraph = false;
            in_list = false;
            in_table = false;
            continue;
        }

        if indent <= 3
            && let Some((marker, len)) = parse_fence_opener(trimmed_start)
        {
            if has_block {
                total += metrics.block_gap;
            }
            has_block = true;
            in_paragraph = false;
            in_list = false;
            in_table = false;
            state = ScanState::Code {
                marker,
                len,
                lines: 0,
            };
            continue;
        }

        if trimmed == "$$"
            || (trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() > 4)
        {
            if has_block {
                total += metrics.block_gap;
            }
            has_block = true;
            in_paragraph = false;
            in_list = false;
            in_table = false;
            if trimmed == "$$" {
                state = ScanState::Math;
            } else {
                total += 48.0;
            }
            continue;
        }

        if trimmed.starts_with('|') {
            if !in_table {
                if has_block {
                    total += metrics.block_gap;
                }
                has_block = true;
                in_paragraph = false;
                in_list = false;
                in_table = true;
                total += 8.0;
            }
            if !is_table_separator_row(trimmed) {
                total += 30.0;
            }
            continue;
        }
        in_table = false;

        if indent <= 3
            && let Some((level, heading)) = parse_heading_line(trimmed)
        {
            if has_block {
                total += metrics.block_gap;
            }
            has_block = true;
            in_paragraph = false;
            in_list = false;
            let scale = match level {
                1 => 1.45,
                2 => 1.28,
                3 => 1.14,
                4 => 1.05,
                _ => 1.0,
            };
            let size = (metrics.text_size * scale).round();
            let line_height = (size * 1.42).round();
            let top_pad = if level <= 2 { 4.0 } else { 0.0 };
            total += top_pad + wrapped_line_count(heading, width, size) as f32 * line_height;
            continue;
        }

        if indent <= 3 && is_thematic_break(trimmed) {
            if has_block {
                total += metrics.block_gap;
            }
            has_block = true;
            in_paragraph = false;
            in_list = false;
            total += 9.0;
            continue;
        }

        if let Some(item_body) = strip_list_prefix(trimmed_start) {
            if in_list {
                total += metrics.block_gap * 0.5;
            } else if has_block {
                total += metrics.block_gap;
            }
            has_block = true;
            in_paragraph = false;
            in_list = true;
            let list_indent = (24.0 + (indent / 2) as f32 * 16.0).min(width * 0.5);
            let lines = wrapped_line_count(
                item_body.trim(),
                (width - list_indent).max(80.0),
                metrics.text_size,
            );
            total += lines as f32 * metrics.line_height;
            continue;
        }

        if trimmed_start.starts_with('>') {
            if !in_paragraph {
                if has_block {
                    total += metrics.block_gap;
                }
                has_block = true;
                in_paragraph = true;
            }
            in_list = false;
            let quote_body = trimmed_start.trim_start_matches(['>', ' ']);
            let lines = wrapped_line_count(quote_body, (width - 24.0).max(80.0), metrics.text_size);
            total += lines as f32 * metrics.line_height;
            continue;
        }

        if !in_paragraph {
            if has_block {
                total += metrics.block_gap;
            }
            has_block = true;
            in_paragraph = true;
        }
        in_list = false;
        total += wrapped_line_count(trimmed_start, width, metrics.text_size) as f32
            * metrics.line_height;
    }

    match state {
        ScanState::Code { lines, .. } => {
            total += 47.0 + lines.max(1) as f32 * metrics.code_line_height;
        }
        ScanState::Math => {
            total += 48.0;
        }
        ScanState::Normal => {}
    }

    total
}

fn changed_files_visible_counts_with(
    session: &AgentSession,
    turn_id: Uuid,
    expanded_changed_files: &HashSet<Uuid>,
) -> Option<(usize, bool)> {
    let checkpoint = session
        .turns
        .iter()
        .find(|turn| turn.id == turn_id)
        .and_then(|turn| turn.checkpoint.as_ref())
        .filter(|checkpoint| checkpoint.status == CheckpointStatus::Ready)
        .filter(|checkpoint| !checkpoint.files.is_empty())?;
    let expanded = expanded_changed_files.contains(&turn_id);
    let limit = if expanded {
        super::transcript_view::CHANGED_FILES_EXPANDED_LIMIT
    } else {
        super::transcript_view::CHANGED_FILES_PREVIEW_LIMIT
    };
    let visible_count = checkpoint.files.len().min(limit);
    let can_expand = checkpoint.files.len() > super::transcript_view::CHANGED_FILES_PREVIEW_LIMIT;
    Some((visible_count, can_expand))
}

fn estimate_changed_files_height_with(
    session: &AgentSession,
    turn_id: Uuid,
    expanded_changed_files: &HashSet<Uuid>,
) -> f32 {
    let Some((visible_count, can_expand)) =
        changed_files_visible_counts_with(session, turn_id, expanded_changed_files)
    else {
        return 0.0;
    };
    60.0 + (visible_count + usize::from(can_expand)) as f32 * 31.0
}

pub(super) struct TranscriptRowEstimateInputs<'a> {
    pub(super) session: &'a AgentSession,
    pub(super) kinds: &'a [TranscriptRowKind],
    pub(super) index: usize,
    pub(super) content_width: f32,
    pub(super) body_metrics: MarkdownMetrics,
    pub(super) user_metrics: MarkdownMetrics,
    pub(super) compact_metrics: MarkdownMetrics,
    pub(super) expanded_error_details: &'a HashSet<Uuid>,
    pub(super) activities_expanded: &'a HashMap<usize, bool>,
    pub(super) expanded_activity_items: &'a HashMap<Uuid, bool>,
    pub(super) expanded_changed_files: &'a HashSet<Uuid>,
    pub(super) has_pending_follow_up: bool,
}

pub(super) fn estimate_row_height_with(inputs: TranscriptRowEstimateInputs<'_>) -> Pixels {
    let TranscriptRowEstimateInputs {
        session,
        kinds,
        index,
        content_width,
        body_metrics,
        user_metrics,
        compact_metrics,
        expanded_error_details,
        activities_expanded,
        expanded_activity_items,
        expanded_changed_files,
        has_pending_follow_up,
    } = inputs;

    let Some(&kind) = kinds.get(index) else {
        return px(40.0);
    };
    if let TranscriptRowKind::TurnBlock(block_index) = kind
        && live_activity_block(session) == Some(block_index)
    {
        return Pixels::ZERO;
    }
    if let TranscriptRowKind::Message(message_index) = kind
        && session.messages.get(message_index).is_some_and(|message| {
            message.role == MessageRole::Assistant
                && message.visible_content().trim().is_empty()
                && message.attachments.is_empty()
        })
    {
        return Pixels::ZERO;
    }

    let is_first = index == 0;
    let is_last = index + 1 == kinds.len();
    let starts_followup = matches!(
        kind,
        TranscriptRowKind::Message(message_index)
            if message_starts_followup_turn(&session.messages, &session.turns, message_index)
    );
    let pt = if matches!(kind, TranscriptRowKind::ResponseFooter(_, _)) {
        0.0
    } else if starts_followup {
        FOLLOWUP_TURN_TOP_GAP
    } else if is_first {
        22.0
    } else {
        8.0
    };
    let pb = if is_last { 22.0 } else { 8.0 };

    let inner = match kind {
        TranscriptRowKind::Message(message_index) => {
            let Some(message) = session.messages.get(message_index) else {
                return px(pt + pb);
            };
            if message.role == MessageRole::User
                && message.content.starts_with("<subagent")
                && crate::model::parse_subagent_result(&message.content).is_some()
            {
                40.0
            } else {
                match message.role {
                    MessageRole::System => {
                        let lines = wrapped_line_count(
                            message.visible_content(),
                            (content_width - 20.0).max(80.0),
                            12.0,
                        );
                        24.0 + lines as f32 * 16.0
                    }
                    MessageRole::User => {
                        let visible = message.visible_content();
                        let content_non_empty = !visible.trim().is_empty();
                        let bubble_h = if content_non_empty {
                            let bubble_width =
                                (content_width.min(USER_MESSAGE_MAX_WIDTH) - 24.0).max(80.0);
                            (estimate_markdown_height(visible, bubble_width, user_metrics) + 16.0)
                                .min(super::components::USER_MESSAGE_MAX_HEIGHT)
                        } else {
                            0.0
                        };
                        let reply_h = if message.reply_to.is_some() {
                            31.0
                        } else {
                            0.0
                        };
                        let image_count = message.attachments.iter().filter(|a| a.is_image).count();
                        let attachments_h = if image_count > 0 {
                            let stride = SENT_ATTACHMENT_TILE_WIDTH + SENT_ATTACHMENT_GAP;
                            let width = content_width.min(USER_MESSAGE_MAX_WIDTH);
                            let columns = ((width + SENT_ATTACHMENT_GAP) / stride) as usize;
                            let rows = image_count.div_ceil(columns.max(1));
                            rows as f32 * stride - SENT_ATTACHMENT_GAP + 3.0
                        } else if message.attachments.is_empty() {
                            0.0
                        } else {
                            35.0
                        };
                        let footer_h = 27.0 + if content_non_empty { 3.0 } else { 0.0 };
                        bubble_h + reply_h + attachments_h + footer_h
                    }
                    MessageRole::Assistant => {
                        let speaker_h = if message.speaker.is_some() {
                            body_metrics.line_height + 4.0
                        } else {
                            0.0
                        };
                        let body_h = if message.error.is_some() {
                            56.0 + if expanded_error_details.contains(&message.id) {
                                96.0
                            } else {
                                0.0
                            }
                        } else {
                            let (text, _) =
                                super::follow_up::split_follow_up(message.visible_content());
                            estimate_markdown_height(text, content_width, body_metrics)
                        };
                        let inline_footer_h = if message.turn_id.is_none()
                            && assistant_response_footer_index(session, message_index)
                                == Some(message_index)
                        {
                            30.0
                        } else {
                            0.0
                        };
                        8.0 + speaker_h + body_h + inline_footer_h
                    }
                }
            }
        }
        TranscriptRowKind::TurnBlock(block_index) => {
            let Some(block) = session.transcript_blocks.get(block_index) else {
                return px(pt + pb + 28.0);
            };
            match block.activities.as_slice() {
                [activity]
                    if activity.kind == ActivityKind::ImageGeneration
                        && (!activity.image_urls.is_empty()
                            || activity.tool_name.as_deref() == Some("image_generation")) =>
                {
                    ACTIVITY_IMAGE_HEIGHT + 24.0
                }
                [activity] if let Some(item) = activity.compaction.as_ref() => {
                    let expanded = expanded_activity_items
                        .get(&activity.id)
                        .copied()
                        .unwrap_or(false);
                    let detail_h = if expanded {
                        let summary = item.summary_for_display();
                        let text = item
                            .error
                            .as_deref()
                            .or(item.notice.as_deref())
                            .or(summary.as_deref())
                            .unwrap_or_default();
                        estimate_markdown_height(
                            text,
                            (content_width - 16.0).max(80.0),
                            compact_metrics,
                        ) + 18.0
                    } else {
                        0.0
                    };
                    34.0 + detail_h
                }
                [activity] if activity.kind == ActivityKind::Notice => 32.0,
                activities => {
                    let expanded = activities_expanded
                        .get(&block_index)
                        .copied()
                        .unwrap_or(false);
                    if !expanded {
                        28.0
                    } else {
                        let items_h: f32 = activities
                            .iter()
                            .map(|activity| {
                                let item_expanded = expanded_activity_items
                                    .get(&activity.id)
                                    .copied()
                                    .unwrap_or(false);
                                if !item_expanded {
                                    return 32.0;
                                }
                                let detail_h = if let Some(reasoning) = &activity.reasoning {
                                    (estimate_markdown_height(
                                        &reasoning.content,
                                        (content_width - 52.0).max(80.0),
                                        compact_metrics,
                                    ) + 28.0)
                                        .min(416.0)
                                } else {
                                    160.0
                                };
                                32.0 + detail_h
                            })
                            .sum();
                        32.0 + items_h
                    }
                }
            }
        }
        TranscriptRowKind::TurnFold(_) => body_metrics.line_height.max(24.0),
        TranscriptRowKind::ChangedFiles(turn_id) => {
            estimate_changed_files_height_with(session, turn_id, expanded_changed_files)
        }
        TranscriptRowKind::ResponseFooter(turn_id, _) => {
            let card_h =
                estimate_changed_files_height_with(session, turn_id, expanded_changed_files);
            let files_h = if card_h > 0.0 { 6.0 + card_h } else { 0.0 };
            let follow_up_h = if has_pending_follow_up { 87.0 } else { 0.0 };
            27.0 + files_h + follow_up_h
        }
        TranscriptRowKind::WorkingIndicator => body_metrics.line_height.max(28.0) + 4.0,
    };

    px(pt + inner + pb)
}
