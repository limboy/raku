//! Settings → Subagents: the list of agents a task may delegate to, and the
//! inline editor for one of them.

use super::super::*;
use super::description_draft::DescriptionDraft;
use crate::model::SubagentDefinition;

pub(in crate::app) struct SubagentSettingsState {
    pub(in crate::app) name: Entity<TextInput>,
    pub(in crate::app) description: Entity<TextInput>,
    pub(in crate::app) instructions: Entity<TextInput>,
    pub(super) draft: DescriptionDraft,
    /// Index into the stored list of the agent whose editor is open.
    pub(super) editing: Option<usize>,
    /// Name the edited agent had when loaded (or last synced), so renaming an
    /// agent can auto-update active group members that still carry the old name.
    editing_original_name: Option<String>,
    /// Text edits are applied in memory as they are typed and written once
    /// the editor closes; a save per keystroke would be a daemon round trip.
    dirty: bool,
    /// The agent being dragged by its grip and the slot it would take if
    /// dropped now. The list renders in that order until the drag ends.
    drag: Option<SubagentDrag>,
    /// Row geometry reported by the last drag move, keyed by agent name: the
    /// height lays out the preview order without waiting for a frame, and
    /// the top is where the row is drawn now, mid-slide included.
    row_bounds: HashMap<String, Bounds<Pixels>>,
    /// How far each row is displaced from its new place when a reorder
    /// starts; it slides from there to zero over [`ROW_SHIFT_DURATION`]
    /// from `shift_started`. Evaluated in render rather than wrapped in
    /// `with_animation`, whose id would remount the row and reset the state
    /// of everything inside it; a finished slide is simply offset zero.
    row_shift: HashMap<String, f32>,
    shift_started: Option<Instant>,
}

/// An agent being dragged and the position it would be dropped at.
struct SubagentDrag {
    name: String,
    target: usize,
}

/// How long a row takes to slide into its new place while dragging.
const ROW_SHIFT_DURATION: std::time::Duration = std::time::Duration::from_millis(180);

impl SubagentSettingsState {
    pub(in crate::app) fn new(cx: &mut App) -> Self {
        Self {
            name: cx.new(|cx| {
                TextInput::new_detached(cx).placeholder(tr!("subagent.name_placeholder"))
            }),
            // Wraps so a whole description can be read, but stays one
            // paragraph: Enter adds no line, and breaks are folded on save.
            description: cx.new(|cx| {
                let mut input = TextInput::new_detached(cx)
                    .multi_line()
                    .submit_on_enter()
                    .auto_height_within(px(22.0), px(132.0))
                    .placeholder(tr!("subagent.description_placeholder"));
                input.set_auto_height_text_size(px(SMALL_UI_FONT_SIZE), cx);
                input
            }),
            // Five lines when empty, growing to twelve before the text
            // scrolls inside the box; a fixed box let long instructions
            // paint over the actions below it.
            instructions: cx.new(|cx| {
                let mut input = TextInput::new_detached(cx)
                    .multi_line()
                    .auto_height_within(px(105.0), px(252.0))
                    .placeholder(tr!("subagent.instructions_placeholder"));
                input.set_padding_x(px(10.0));
                input.set_auto_height_text_size(px(SMALL_UI_FONT_SIZE), cx);
                input
            }),
            draft: DescriptionDraft::default(),
            editing: None,
            editing_original_name: None,
            dirty: false,
            drag: None,
            row_bounds: HashMap::new(),
            row_shift: HashMap::new(),
            shift_started: None,
        }
    }

    pub(in crate::app) fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub(in crate::app) fn look_up_at(
        &self,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        if !self.is_editing() {
            return None;
        }
        crate::app::components::look_up_text_inputs_at(
            &[&self.name, &self.description, &self.instructions],
            position,
            cx,
        )
    }

    pub(in crate::app) fn look_up_selection(
        &self,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        if !self.is_editing() {
            return None;
        }
        crate::app::components::look_up_text_inputs_selection(
            &[&self.name, &self.description, &self.instructions],
            window,
            cx,
        )
    }
}

/// A name no other agent uses: `agent`, then `agent-2`, `agent-3`, …
fn unused_agent_name(agents: &[SubagentDefinition]) -> String {
    let taken = |name: &str| agents.iter().any(|agent| agent.name == name);
    if !taken("agent") {
        return "agent".to_owned();
    }
    (2..)
        .map(|suffix| format!("agent-{suffix}"))
        .find(|name| !taken(name))
        .unwrap_or_else(|| "agent".to_owned())
}

/// How many agents lead the list and never move: the built-ins, which
/// normalization keeps first.
fn first_movable(agents: &[SubagentDefinition]) -> usize {
    agents.iter().take_while(|agent| agent.builtin).count()
}

/// Where the item at `index` ends up after the item at `from` moves to `to`.
fn index_after_move(index: usize, from: usize, to: usize) -> usize {
    if index == from {
        to
    } else if from < to && (from + 1..=to).contains(&index) {
        index - 1
    } else if to < from && (to..from).contains(&index) {
        index + 1
    } else {
        index
    }
}

/// Stored indices in the order they show while the agent at `from` is held
/// over position `to`.
fn preview_order(len: usize, from: usize, to: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).filter(|&index| index != from).collect();
    if from < len {
        order.insert(to.min(order.len()), from);
    }
    order
}

/// The position a dragged row should take for a pointer at `y`, given the
/// heights of the rows in their current display order starting at `top`.
///
/// A row trades places with the dragged one only once the pointer crosses
/// its middle, measured where the row sits at rest rather than mid-slide.
/// After the trade the pointer is on the near half of that row, so a tall
/// row passing a short one does not flip back on the next move.
fn drag_target(heights: &[f32], top: f32, y: f32, current: usize, first_movable: usize) -> usize {
    let mut row_top = top;
    for (position, &height) in heights.iter().enumerate() {
        let row_bottom = row_top + height;
        if (row_top..row_bottom).contains(&y) {
            if position == current || position < first_movable {
                return current;
            }
            let middle = row_top + height / 2.0;
            return if (position < current && y < middle) || (position > current && y > middle) {
                position
            } else {
                current
            };
        }
        row_top = row_bottom;
    }
    current
}

/// An agent being dragged by its grip. It is also the view drawn under the
/// pointer while the drag lasts.
#[derive(Clone)]
struct DraggedSubagent {
    name: SharedString,
}

impl Render for DraggedSubagent {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current(cx);
        div()
            .h(px(34.0))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.raised)
            .shadow_lg()
            .cursor_grabbing()
            .text_size(sp(13.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text)
            .child(icon(
                "icons/grip-vertical-filled.svg",
                14.0,
                theme.text_tertiary,
            ))
            .child(icon("icons/bot.svg", 14.0, theme.text_secondary))
            .child(format!("@{}", self.name))
    }
}

/// Whether the name field's text may replace agent `index`'s name.
fn name_is_usable(agents: &[SubagentDefinition], index: usize, name: &str) -> bool {
    SubagentDefinition::is_valid_name(name)
        && !agents
            .iter()
            .enumerate()
            .any(|(other, agent)| other != index && agent.name == name)
}

impl Raku {
    /// Apply the editor's text fields to the agent being edited. An invalid
    /// or duplicate name stays in the field, flagged, and leaves the stored
    /// name alone.
    pub(in crate::app) fn sync_subagent_editor(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.subagents.settings.editing else {
            return;
        };
        let name = self
            .subagents
            .settings
            .name
            .read(cx)
            .content()
            .trim()
            .to_owned();
        let description = self
            .subagents
            .settings
            .description
            .read(cx)
            .content()
            .trim()
            .replace(['\r', '\n'], " ");
        let instructions = self
            .subagents
            .settings
            .instructions
            .read(cx)
            .content()
            .to_owned();
        let rename = name_is_usable(&self.state.subagents, index, &name);
        let Some(agent) = self.state.subagents.get_mut(index) else {
            return;
        };
        let mut changed = false;
        if !agent.builtin && rename && agent.name != name {
            agent.name = name;
            changed = true;
        }
        if agent.description != description {
            agent.description = description;
            self.subagents.settings.draft.description_edited();
            changed = true;
        }
        if agent.instructions != instructions {
            agent.instructions = instructions;
            changed = true;
        }
        if changed {
            self.subagents.settings.dirty = true;
            self.invalidate_agent_completions();
            self.composer_sources_stale = true;
            cx.notify();
        }
    }

    /// Sync active group members with any agent edits, including a rename in
    /// the currently open editor.
    fn sync_group_members_after_settings_change(&mut self, cx: &mut Context<Self>) {
        let renamed = self
            .subagents
            .settings
            .editing
            .and_then(|index| self.state.subagents.get(index))
            .zip(self.subagents.settings.editing_original_name.clone())
            .and_then(|(agent, old_name)| {
                (old_name != agent.name).then(|| (old_name, agent.name.clone()))
            });
        self.sync_group_members_for_agent_settings(
            renamed
                .as_ref()
                .map(|(old_name, new_name)| (old_name.as_str(), new_name.as_str())),
            cx,
        );
        if let Some(index) = self.subagents.settings.editing {
            self.subagents.settings.editing_original_name = self
                .state
                .subagents
                .get(index)
                .map(|agent| agent.name.clone());
        }
    }

    /// Write pending agent edits. Called wherever the editor is left.
    pub(in crate::app) fn commit_subagent_settings(&mut self, cx: &mut Context<Self>) {
        self.sync_subagent_editor(cx);
        if std::mem::take(&mut self.subagents.settings.dirty) {
            self.sync_group_members_after_settings_change(cx);
            self.release_runtimes_for_agent_change();
            self.save();
        }
    }

    fn load_subagent_editor(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(agent) = self.state.subagents.get(index).cloned() else {
            self.subagents.settings.editing = None;
            self.subagents.settings.editing_original_name = None;
            return;
        };
        self.subagents.settings.editing = Some(index);
        self.subagents.settings.editing_original_name = Some(agent.name.clone());
        self.subagents.settings.draft.reset();
        let settings = &self.subagents.settings;
        settings
            .name
            .update(cx, |input, cx| input.set_content(agent.name, cx));
        settings
            .description
            .update(cx, |input, cx| input.set_content(agent.description, cx));
        settings
            .instructions
            .update(cx, |input, cx| input.set_content(agent.instructions, cx));
    }

    /// Open the agent a transcript mention names. A mention outlives the agent it
    /// was chosen for, so a name with no definition now has nothing to show.
    pub(in crate::app) fn open_agent_settings(
        &mut self,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .state
            .subagents
            .iter()
            .position(|agent| agent.name == name)
        else {
            return;
        };
        self.open_settings_action(&OpenSettings, window, cx);
        self.open_settings_page(SettingsPage::Subagents, cx);
        self.load_subagent_editor(index, cx);
        cx.notify();
    }

    fn toggle_subagent_editor(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_subagent_settings(cx);
        if self.subagents.settings.editing == Some(index) {
            self.subagents.settings.editing = None;
            self.subagents.settings.editing_original_name = None;
        } else {
            self.load_subagent_editor(index, cx);
            let field = if self
                .state
                .subagents
                .get(index)
                .is_some_and(|agent| agent.builtin)
            {
                &self.subagents.settings.description
            } else {
                &self.subagents.settings.name
            };
            let focus = field.read(cx).focus();
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    fn add_subagent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_subagent_settings(cx);
        self.state.subagents.push(SubagentDefinition {
            name: unused_agent_name(&self.state.subagents),
            description: String::new(),
            provider: Some(self.state.default_subagent_provider()),
            model: None,
            reasoning_effort: None,
            read_only: false,
            instructions: String::new(),
            enabled: true,
            builtin: false,
        });
        let index = self.state.subagents.len() - 1;
        self.load_subagent_editor(index, cx);
        let focus = self.subagents.settings.name.read(cx).focus();
        window.focus(&focus, cx);
        self.subagent_settings_changed(cx);
    }

    fn delete_subagent(&mut self, index: usize, cx: &mut Context<Self>) {
        if self
            .state
            .subagents
            .get(index)
            .is_none_or(|agent| agent.builtin)
        {
            return;
        }
        self.state.subagents.remove(index);
        self.subagents.settings.editing = None;
        self.subagents.settings.editing_original_name = None;
        self.subagent_settings_changed(cx);
    }

    /// Move agent `from` to position `to`. The built-ins lead the list and
    /// stay put: they cannot move, and nothing moves above them.
    fn move_subagent(&mut self, from: usize, to: usize, cx: &mut Context<Self>) {
        let count = self.state.subagents.len();
        let first = first_movable(&self.state.subagents);
        if from < first || from >= count {
            return;
        }
        let to = to.clamp(first, count - 1);
        if to == from {
            return;
        }
        self.sync_subagent_editor(cx);
        let agent = self.state.subagents.remove(from);
        self.state.subagents.insert(to, agent);
        self.subagents.settings.editing = self
            .subagents
            .settings
            .editing
            .map(|editing| index_after_move(editing, from, to));
        self.subagent_settings_changed(cx);
    }

    /// A grip drag began: reorder previews start from the agent's own slot.
    fn begin_subagent_drag(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(from) = self
            .state
            .subagents
            .iter()
            .position(|agent| agent.name == name)
        else {
            return;
        };
        let settings = &mut self.subagents.settings;
        settings.drag = Some(SubagentDrag {
            name: name.to_owned(),
            target: from,
        });
        settings.row_shift.clear();
        cx.notify();
    }

    /// The pointer moved during a grip drag. `card` is the list's bounds;
    /// rows have already reported theirs through [`Self::record_subagent_row`]
    /// on earlier moves.
    fn drag_subagent_over(&mut self, card: Bounds<Pixels>, y: Pixels, cx: &mut Context<Self>) {
        let agents = &self.state.subagents;
        let settings = &mut self.subagents.settings;
        let Some(drag) = settings.drag.as_mut() else {
            return;
        };
        let Some(from) = agents.iter().position(|agent| agent.name == drag.name) else {
            return;
        };
        let order = preview_order(agents.len(), from, drag.target);
        let Some(heights) = order
            .iter()
            .map(|&index| {
                settings
                    .row_bounds
                    .get(&agents[index].name)
                    .map(|bounds| f32::from(bounds.size.height))
            })
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let top = f32::from(card.top());
        let target = drag_target(
            &heights,
            top,
            f32::from(y),
            drag.target,
            first_movable(agents),
        );
        if target == drag.target {
            return;
        }
        drag.target = target;

        // Each row slides from where it is drawn now to its new place.
        let order = preview_order(agents.len(), from, target);
        let mut row_top = top;
        settings.row_shift.clear();
        for index in order {
            let name = &agents[index].name;
            let Some(bounds) = settings.row_bounds.get(name) else {
                break;
            };
            let shift = f32::from(bounds.top()) - row_top;
            if shift.abs() >= 0.5 {
                settings.row_shift.insert(name.clone(), shift);
            }
            row_top += f32::from(bounds.size.height);
        }
        settings.shift_started = Some(Instant::now());
        cx.notify();
    }

    /// Where a row is drawn this frame, for laying out the next reorder.
    fn record_subagent_row(&mut self, name: &str, bounds: Bounds<Pixels>) {
        let rows = &mut self.subagents.settings.row_bounds;
        match rows.get_mut(name) {
            Some(stored) => *stored = bounds,
            None => {
                rows.insert(name.to_owned(), bounds);
            }
        }
    }

    /// The button came up: the agent stays where the preview put it, wherever
    /// the pointer is.
    fn finish_subagent_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.subagents.settings.drag.take() else {
            return;
        };
        self.subagents.settings.row_bounds.clear();
        match self
            .state
            .subagents
            .iter()
            .position(|agent| agent.name == drag.name)
        {
            Some(from) if from != drag.target => self.move_subagent(from, drag.target, cx),
            _ => cx.notify(),
        }
    }

    fn update_subagent(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut SubagentDefinition),
    ) {
        if let Some(agent) = self.state.subagents.get_mut(index) {
            let model = (agent.provider, agent.model.clone());
            update(agent);
            if model != (agent.provider, agent.model.clone()) {
                let described = !agent.description.is_empty();
                self.subagents.settings.draft.model_changed(described);
            }
            self.subagent_settings_changed(cx);
        }
    }

    /// A structural change: saved at once, and visible to the composer's
    /// `@` list on its next refresh.
    fn subagent_settings_changed(&mut self, cx: &mut Context<Self>) {
        self.subagents.settings.dirty = false;
        self.sync_group_members_after_settings_change(cx);
        self.release_runtimes_for_agent_change();
        self.invalidate_agent_completions();
        self.composer_sources_stale = true;
        self.save();
        cx.notify();
    }

    pub(in crate::app) fn render_subagent_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let editing = self.subagents.settings.editing;
        let count = self.state.subagents.len();
        // An agent on a fixed provider needs that provider; one that runs on
        // the task's provider needs any.
        let any_provider_available = ProviderKind::ALL
            .into_iter()
            .filter(|provider| provider.capabilities().subagent_target)
            .any(|provider| self.provider_is_available(provider));

        let first_movable = first_movable(&self.state.subagents);
        let settings = &self.subagents.settings;
        // While a grip drag lasts the list shows the order a drop would
        // leave, with the held agent already in its slot. A drag that ended
        // out of sight of the card's mouse-up handlers is not shown.
        let dragged = settings
            .drag
            .as_ref()
            .filter(|_| cx.has_active_drag())
            .and_then(|drag| {
                self.state
                    .subagents
                    .iter()
                    .position(|agent| agent.name == drag.name)
                    .map(|from| (from, drag.target))
            });
        let order = match dragged {
            Some((from, target)) => preview_order(count, from, target),
            None => (0..count).collect(),
        };
        // The eased share of each row's shift still left to travel; none once
        // the slide is over or the system asks for reduced motion.
        let shift_left = settings
            .shift_started
            .filter(|_| !cx.reduce_motion())
            .map(|started| started.elapsed().as_secs_f32() / ROW_SHIFT_DURATION.as_secs_f32())
            .filter(|progress| *progress < 1.0)
            .map(|progress| 1.0 - ease_out_quint()(progress.max(0.0)));
        let weak = cx.entity().downgrade();

        let mut card = div()
            .w_full()
            .flex()
            .flex_col()
            .rounded(px(13.0))
            .overflow_hidden()
            .bg(theme.settings_card())
            .on_drag_move::<DraggedSubagent>(cx.listener(
                |this, event: &gpui::DragMoveEvent<DraggedSubagent>, _, cx| {
                    this.drag_subagent_over(event.bounds, event.event.position.y, cx);
                },
            ))
            // A drop lands wherever the preview put the agent, inside the
            // card or not. Both run in the capture phase, so a field under
            // the pointer that consumes its mouse-up cannot swallow the drop.
            .capture_any_mouse_up(cx.listener(|this, _, _, cx| this.finish_subagent_drag(cx)))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_subagent_drag(cx)),
            );
        for (position, &index) in order.iter().enumerate() {
            let agent = &self.state.subagents[index];
            let expanded = editing == Some(index);
            let movable = index >= first_movable;
            let held = dragged.is_some_and(|(from, _)| from == index);
            // The built-ins keep a blank slot the grip's width, so every
            // row's icon and name line up.
            let grip = if movable {
                let dragged = DraggedSubagent {
                    name: agent.name.clone().into(),
                };
                let weak = weak.clone();
                div()
                    // Keyed by name, so keyboard focus follows the agent
                    // as it moves rather than staying at its old position.
                    .id(SharedString::from(format!("subagent-grip-{}", agent.name)))
                    .tab_index(0)
                    .focus_ring(theme)
                    .size(px(22.0))
                    .flex_none()
                    .rounded(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .hover(|style| style.bg(theme.overlay))
                    .child(icon(
                        "icons/grip-vertical-filled.svg",
                        14.0,
                        theme.text_ghost,
                    ))
                    .cursor_grab()
                    .on_drag(dragged, move |dragged, _, _, cx| {
                        let name = dragged.name.clone();
                        let _ = weak.update(cx, |this, cx| this.begin_subagent_drag(&name, cx));
                        cx.new(|_| dragged.clone())
                    })
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        let target = match event.keystroke.key.as_str() {
                            "up" => index.saturating_sub(1),
                            "down" => index + 1,
                            _ => return,
                        };
                        this.move_subagent(index, target, cx);
                        cx.stop_propagation();
                    }))
                    .into_any_element()
            } else {
                div().size(px(22.0)).flex_none().into_any_element()
            };
            let available = agent.provider.map_or(any_provider_available, |provider| {
                self.provider_is_available(provider)
            });
            let enabled = agent.enabled;
            let toggle = toggle_switch(
                SharedString::from(format!("subagent-enabled-{index}")),
                enabled,
                false,
                theme,
                cx,
                move |this, _, cx| {
                    this.update_subagent(index, cx, |agent| agent.enabled = !enabled);
                },
            );
            let expand = icon_button(
                SharedString::from(format!("subagent-expand-{index}")),
                if expanded {
                    "icons/chevron-down.svg"
                } else {
                    "icons/chevron-right.svg"
                },
                theme,
            )
            .tab_index(0)
            .focus_ring(theme)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_subagent_editor(index, window, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle_subagent_editor(index, window, cx);
                    cx.stop_propagation();
                }
            }));
            let header = div()
                .w_full()
                .min_h(px(52.0))
                .pl(px(10.0))
                .pr(px(20.0))
                .py(px(10.0))
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(grip)
                .child(
                    div()
                        .size(px(30.0))
                        .flex_none()
                        .rounded(px(7.0))
                        .bg(theme.overlay)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(
                            "icons/bot.svg",
                            16.0,
                            if enabled && available {
                                theme.text_secondary
                            } else {
                                theme.text_ghost
                            },
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(sp(13.5))
                                        .line_height(sp(17.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(format!("@{}", agent.name)),
                                )
                                .when(agent.builtin, |row| {
                                    row.child(
                                        div()
                                            .flex_none()
                                            .px(px(6.0))
                                            .rounded(px(5.0))
                                            .bg(theme.overlay)
                                            .text_size(sp(11.0))
                                            .line_height(sp(15.0))
                                            .text_color(theme.text_tertiary)
                                            .child(tr!("subagent.builtin")),
                                    )
                                })
                                .when(!available, |row| {
                                    // The warning is an icon and words, not
                                    // a tint alone.
                                    row.child(
                                        div()
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .gap(px(4.0))
                                            .text_size(sp(11.5))
                                            .line_height(sp(15.0))
                                            .text_color(theme.danger)
                                            .child(icon("icons/alert.svg", 11.0, theme.danger))
                                            .child(tr!("subagent.unavailable")),
                                    )
                                }),
                        )
                        .when(!agent.description.is_empty(), |column| {
                            column.child(
                                div()
                                    .truncate()
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(16.0))
                                    .text_color(theme.text_tertiary)
                                    .child(single_line_label(&agent.description)),
                            )
                        })
                        .when(agent.description.is_empty() && enabled, |column| {
                            column.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(sp(SMALL_UI_FONT_SIZE))
                                    .line_height(sp(16.0))
                                    .text_color(theme.text_tertiary)
                                    .child(icon("icons/alert.svg", 11.0, theme.text_tertiary))
                                    .child(tr!("subagent.description_missing")),
                            )
                        }),
                )
                .child(toggle)
                .child(expand);
            let name = agent.name.clone();
            let row = div()
                .relative()
                .w_full()
                .flex()
                .flex_col()
                .on_drag_move::<DraggedSubagent>(cx.listener(
                    move |this, event: &gpui::DragMoveEvent<DraggedSubagent>, _, _| {
                        this.record_subagent_row(&name, event.bounds);
                    },
                ))
                // The separator travels with its row, so rows sliding past
                // each other carry their own rule.
                .when(position > 0, |row| {
                    row.child(div().mx(px(20.0)).h(px(1.0)).bg(theme.border))
                })
                .child(header)
                .when(expanded, |row| {
                    row.child(self.render_subagent_editor(index, agent, count, cx))
                })
                // The held agent waits in its slot, faded, while its chip
                // follows the pointer.
                .when(held, |row| row.opacity(0.35));
            let shift = shift_left
                .and_then(|left| Some(settings.row_shift.get(&agent.name)? * left))
                .unwrap_or(0.0);
            card = card.child(row.top(px(shift)));
        }
        if shift_left.is_some() {
            // Keep frames coming until the slide settles.
            card = card.child(
                canvas(
                    |_, _, _| {},
                    |_, _, window, _| window.request_animation_frame(),
                )
                .absolute()
                .size_0(),
            );
        }

        let add = div()
            .id("subagent-add")
            .tab_index(0)
            .focus_ring(theme)
            .h(px(29.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .border_1()
            .border_color(theme.border_strong)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.0))
            .cursor_default()
            .text_size(sp(SMALL_UI_FONT_SIZE))
            .text_color(theme.text_secondary)
            .hover(|element| element.bg(theme.overlay))
            .child(icon("icons/plus.svg", 12.0, theme.text_secondary))
            .child(tr!("subagent.add"))
            .on_click(cx.listener(|this, _, window, cx| this.add_subagent(window, cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.add_subagent(window, cx);
                    cx.stop_propagation();
                }
            }));

        div()
            .mt(px(15.0))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(card)
            .child(div().flex().child(add))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(4.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(18.0))
                    .text_color(theme.text_secondary)
                    .whitespace_normal()
                    .child(tr!("subagent.settings_description")),
            )
            .into_any_element()
    }

    fn render_subagent_editor(
        &self,
        index: usize,
        agent: &SubagentDefinition,
        count: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let settings = &self.subagents.settings;
        let first_movable = first_movable(&self.state.subagents);
        let field_row = |title: String, control: AnyElement| {
            div()
                .w_full()
                .min_h(px(44.0))
                .flex()
                .items_center()
                .gap(px(24.0))
                .child(
                    div()
                        .w(px(110.0))
                        .flex_none()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(title),
                )
                .child(div().flex_1().min_w_0().flex().justify_end().child(control))
        };

        // Name: fixed for the built-ins, which the tool and docs refer to.
        let typed_name = settings.name.read(cx).content().trim().to_owned();
        let name_invalid = !agent.builtin && typed_name != agent.name;
        let name_control = if agent.builtin {
            div()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_secondary)
                .child(agent.name.clone())
                .into_any_element()
        } else {
            TextField::new("subagent-name-field", settings.name.clone())
                .w(px(220.0))
                .into_any_element()
        };
        let name_hint = (!agent.builtin).then(|| {
            div()
                .w_full()
                .flex()
                .justify_end()
                .items_center()
                .gap(px(4.0))
                .text_size(sp(11.5))
                .text_color(if name_invalid {
                    theme.danger
                } else {
                    theme.text_ghost
                })
                .when(name_invalid, |hint| {
                    hint.child(icon("icons/alert.svg", 11.0, theme.danger))
                })
                .child(if name_invalid {
                    tr!("subagent.name_invalid")
                } else {
                    tr!("subagent.name_hint")
                })
        });

        // Provider: the task's own, or a fixed one.
        let providers = ProviderKind::ALL
            .into_iter()
            .filter(|provider| provider.capabilities().subagent_target)
            .filter(|provider| !self.state.disabled_providers.contains(provider))
            .filter(|provider| {
                self.provider_probe(*provider)
                    .is_some_and(|probe| probe.path.is_some())
            })
            .collect::<Vec<_>>();
        let selected_provider = agent.provider;
        let provider_handle = self.settings_menu_handle("subagent-provider-selector", cx);
        let weak = cx.entity().downgrade();
        let provider_selector = dropdown_menu(
            MenuChip::new("subagent-provider-selector")
                .label(
                    selected_provider
                        .map(|provider| provider.display_name().to_owned())
                        .unwrap_or_default(),
                )
                .outlined()
                .selected(provider_handle.is_open())
                .w(px(220.0))
                .justify_between(),
            "subagent-provider-selector-menu",
            &provider_handle,
            MenuAlign::BelowRight,
            move |_| {
                providers
                    .iter()
                    .map(|&provider| {
                        let weak = weak.clone();
                        MenuItem::new(provider.display_name(), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.update_subagent(index, cx, |agent| {
                                    if agent.provider != Some(provider) {
                                        agent.provider = Some(provider);
                                        agent.model = None;
                                        agent.reasoning_effort = None;
                                    }
                                });
                            });
                        })
                        .selected(selected_provider == Some(provider))
                    })
                    .collect()
            },
        );

        // Model: from the selected provider's catalog.
        let model_probe = selected_provider.and_then(|provider| self.provider_probe(provider));
        let models = model_probe
            .map(|probe| {
                probe
                    .models
                    .iter()
                    .map(|model| {
                        let label = match &model.sub_provider {
                            Some(sub) => format!("{sub} · {}", model.name),
                            None => model.name.clone(),
                        };
                        (model.id.clone(), label)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let selected_model = agent.model.clone();
        let model_label = match (&selected_model, selected_provider) {
            (Some(model), Some(provider)) => self.model_display_name(provider, Some(model)),
            _ => tr!("subagent.default_model"),
        };
        let model_handle = self.settings_menu_handle("subagent-model-selector", cx);
        let weak = cx.entity().downgrade();
        let model_selector = crate::ui::menu::scrollable_dropdown_menu(
            MenuChip::new("subagent-model-selector")
                .label(model_label)
                .outlined()
                .disabled(models.is_empty())
                .selected(model_handle.is_open())
                .w(px(220.0))
                .justify_between(),
            "subagent-model-selector-menu",
            &model_handle,
            MenuAlign::BelowRight,
            move |_| {
                let choose = |label: String, model: Option<String>| {
                    let weak = weak.clone();
                    let selected = selected_model == model;
                    MenuItem::new(label, move |_, cx| {
                        let model = model.clone();
                        let _ = weak.update(cx, |this, cx| {
                            this.update_subagent(index, cx, |agent| {
                                if agent.model != model {
                                    agent.model = model;
                                    agent.reasoning_effort = None;
                                }
                            });
                        });
                    })
                    .selected(selected)
                };
                std::iter::once(choose(tr!("subagent.default_model"), None))
                    .chain(
                        models
                            .iter()
                            .map(|(id, label)| choose(label.clone(), Some(id.clone()))),
                    )
                    .collect()
            },
        );

        // Reasoning: offered once a model with effort options is chosen.
        let effort_selector = model_probe
            .zip(agent.model.as_deref())
            .and_then(|(probe, model)| probe.model(model))
            .filter(|model| !model.reasoning_efforts.is_empty())
            .map(|model| {
                let efforts = model.reasoning_efforts.clone();
                let selected_effort = agent.reasoning_effort.clone();
                let label = selected_effort
                    .as_deref()
                    .and_then(|effort| efforts.iter().find(|option| option.id == effort))
                    .map(|option| option.label.clone())
                    .unwrap_or_else(|| tr!("subagent.default_model"));
                let handle = self.settings_menu_handle("subagent-effort-selector", cx);
                let weak = cx.entity().downgrade();
                dropdown_menu(
                    MenuChip::new("subagent-effort-selector")
                        .label(label)
                        .outlined()
                        .selected(handle.is_open())
                        .w(px(220.0))
                        .justify_between(),
                    "subagent-effort-selector-menu",
                    &handle,
                    MenuAlign::BelowRight,
                    move |_| {
                        let choose = |label: String, effort: Option<String>| {
                            let weak = weak.clone();
                            let selected = selected_effort == effort;
                            MenuItem::new(label, move |_, cx| {
                                let effort = effort.clone();
                                let _ = weak.update(cx, |this, cx| {
                                    this.update_subagent(index, cx, |agent| {
                                        agent.reasoning_effort = effort;
                                    });
                                });
                            })
                            .selected(selected)
                        };
                        std::iter::once(choose(tr!("subagent.default_model"), None))
                            .chain(efforts.iter().map(|option| {
                                choose(option.label.clone(), Some(option.id.clone()))
                            }))
                            .collect()
                    },
                )
                .into_any_element()
            });

        let read_only = agent.read_only;
        let access_handle = self.settings_menu_handle("subagent-access-selector", cx);
        let weak = cx.entity().downgrade();
        let access_selector = dropdown_menu(
            MenuChip::new("subagent-access-selector")
                .label(if read_only {
                    tr!("subagent.access_read_only")
                } else {
                    tr!("subagent.access_read_write")
                })
                .outlined()
                .selected(access_handle.is_open())
                .w(px(220.0))
                .justify_between(),
            "subagent-access-selector-menu",
            &access_handle,
            MenuAlign::BelowRight,
            move |_| {
                [
                    (tr!("subagent.access_read_only"), true),
                    (tr!("subagent.access_read_write"), false),
                ]
                .into_iter()
                .map(|(label, value)| {
                    let weak = weak.clone();
                    MenuItem::new(label, move |_, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.update_subagent(index, cx, |agent| agent.read_only = value);
                        });
                    })
                    .selected(read_only == value)
                })
                .collect()
            },
        );

        let action = |id: &'static str,
                      path: &'static str,
                      label: String,
                      disabled: bool,
                      run: fn(&mut Self, usize, &mut Context<Self>)| {
            div()
                .id(id)
                .tab_index(0)
                .focus_ring(theme)
                .h(px(27.0))
                .px(px(9.0))
                .rounded(px(7.0))
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .cursor_default()
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .text_color(theme.text_secondary)
                .when(disabled, |button| button.opacity(0.45))
                .when(!disabled, |button| {
                    button
                        .hover(|element| element.bg(theme.overlay))
                        .on_click(cx.listener(move |this, _, _, cx| run(this, index, cx)))
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                run(this, index, cx);
                                cx.stop_propagation();
                            }
                        }))
                })
                .child(icon(path, 11.0, theme.text_secondary))
                .child(label)
        };
        let actions = div()
            .w_full()
            .pt(px(6.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(!agent.builtin, |row| {
                row.child(action(
                    "subagent-move-up",
                    "icons/chevron-up.svg",
                    tr!("subagent.move_up"),
                    index <= first_movable,
                    |this, index, cx| this.move_subagent(index, index.saturating_sub(1), cx),
                ))
                .child(action(
                    "subagent-move-down",
                    "icons/chevron-down.svg",
                    tr!("subagent.move_down"),
                    index + 1 >= count,
                    |this, index, cx| this.move_subagent(index, index + 1, cx),
                ))
                .child(div().flex_1())
                .child(action(
                    "subagent-delete",
                    "icons/trash.svg",
                    tr!("subagent.delete"),
                    false,
                    |this, index, cx| this.delete_subagent(index, cx),
                ))
            });

        div()
            .w_full()
            .px(px(20.0))
            .pb(px(16.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(field_row(tr!("subagent.name"), name_control))
            .children(name_hint)
            .child(self.render_description_row(cx))
            .child(field_row(
                tr!("side_chat.provider"),
                provider_selector.into_any_element(),
            ))
            .child(field_row(
                tr!("side_chat.model"),
                model_selector.into_any_element(),
            ))
            .when_some(effort_selector, |form, selector| {
                form.child(field_row(tr!("models.reasoning"), selector))
            })
            .child(field_row(
                tr!("subagent.access"),
                access_selector.into_any_element(),
            ))
            .child(
                div()
                    .pt(px(8.0))
                    .pb(px(6.0))
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(tr!("subagent.instructions")),
            )
            .child(
                div()
                    .id("subagent-instructions-field")
                    // A press on the box's padding still edits rather than
                    // reading as an outside click.
                    .on_mouse_down(MouseButton::Left, {
                        let focus = settings.instructions.read(cx).focus();
                        move |_, window, cx| {
                            if !window.default_prevented() {
                                window.focus(&focus, cx);
                                window.prevent_default();
                            }
                        }
                    })
                    .cursor_text()
                    .w_full()
                    .py(px(6.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.field)
                    .child(settings.instructions.clone()),
            )
            .when(!agent.builtin, |form| form.child(actions))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_agents_get_an_unused_valid_name() {
        let mut agents = SubagentDefinition::builtins();
        let first = unused_agent_name(&agents);
        assert_eq!(first, "agent");
        assert!(SubagentDefinition::is_valid_name(&first));
        agents.push(SubagentDefinition {
            name: first,
            ..agents[0].clone()
        });
        assert_eq!(unused_agent_name(&agents), "agent-2");
    }

    #[test]
    fn moving_an_agent_shifts_the_ones_it_passes() {
        // [g, a, b, c]: `a` moves from 1 to 3.
        assert_eq!(index_after_move(1, 1, 3), 3);
        assert_eq!(index_after_move(2, 1, 3), 1);
        assert_eq!(index_after_move(3, 1, 3), 2);
        assert_eq!(index_after_move(0, 1, 3), 0);
        // And back from 3 to 1.
        assert_eq!(index_after_move(3, 3, 1), 1);
        assert_eq!(index_after_move(1, 3, 1), 2);
        assert_eq!(index_after_move(2, 3, 1), 3);
        assert_eq!(index_after_move(0, 3, 1), 0);
    }

    #[test]
    fn the_preview_puts_the_held_agent_in_its_target_slot() {
        assert_eq!(preview_order(4, 1, 3), [0, 2, 3, 1]);
        assert_eq!(preview_order(4, 3, 1), [0, 3, 1, 2]);
        assert_eq!(preview_order(4, 2, 2), [0, 1, 2, 3]);
    }

    #[test]
    fn a_row_trades_places_once_the_pointer_crosses_its_middle() {
        // general, then three movable 50px rows; the second is held.
        let rows = [50.0, 50.0, 50.0, 50.0];
        // Over the lower half of the row above: not yet.
        assert_eq!(drag_target(&rows, 0.0, 80.0, 2, 1), 2);
        // Past its middle going up: take its slot.
        assert_eq!(drag_target(&rows, 0.0, 70.0, 2, 1), 1);
        // Past the middle of the row below going down.
        assert_eq!(drag_target(&rows, 0.0, 180.0, 2, 1), 3);
        assert_eq!(drag_target(&rows, 0.0, 160.0, 2, 1), 2);
        // The pinned row and the space outside the list change nothing.
        assert_eq!(drag_target(&rows, 0.0, 10.0, 1, 1), 1);
        assert_eq!(drag_target(&rows, 0.0, 400.0, 2, 1), 2);
        assert_eq!(drag_target(&rows, 100.0, 20.0, 2, 1), 2);
    }

    #[test]
    fn a_short_row_passing_a_tall_one_does_not_flip_back() {
        // general 50, held 50 at 1, an expanded 300px row at 2.
        let before = [50.0, 50.0, 300.0];
        assert_eq!(drag_target(&before, 0.0, 200.0, 1, 1), 1);
        assert_eq!(drag_target(&before, 0.0, 260.0, 1, 1), 2);
        // After the trade the tall row is above and the pointer sits in
        // its lower half, which keeps the held row below it.
        let after = [50.0, 300.0, 50.0];
        assert_eq!(drag_target(&after, 0.0, 260.0, 2, 1), 2);
    }

    #[test]
    fn only_agents_after_the_builtins_can_move() {
        let mut agents = SubagentDefinition::builtins();
        assert_eq!(first_movable(&agents), 1);
        agents.push(SubagentDefinition {
            name: "agent".into(),
            builtin: false,
            ..agents[0].clone()
        });
        assert_eq!(first_movable(&agents), 1);
    }

    #[test]
    fn a_name_must_be_valid_and_unique_to_replace_another() {
        let mut agents = SubagentDefinition::builtins();
        agents.push(SubagentDefinition {
            name: "agent".into(),
            builtin: false,
            ..agents[0].clone()
        });
        assert!(name_is_usable(&agents, 1, "agent"));
        assert!(name_is_usable(&agents, 1, "scout"));
        assert!(!name_is_usable(&agents, 1, "general"));
        assert!(!name_is_usable(&agents, 1, "Scout"));
        assert!(!name_is_usable(&agents, 1, "two words"));
        assert!(!name_is_usable(&agents, 1, ""));
    }
}
