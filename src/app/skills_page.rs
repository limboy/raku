//! A searchable, virtualized list of installed skills. Discovery and
//! mutations run through the daemon on the background executor.

use std::path::Path;

use gpui::KeyBinding;

use super::composer::next_picker_highlight;
use crate::skills::{SkillEntry, SkillSource, SkillsCatalog};

use super::*;

/// Key context around the skill search field.
const SKILLS_PANE_CONTEXT: &str = "SkillsPane";

/// The search field while focused inside the pane. The field holds real focus
/// while `up`/`down` walk the list selection, the same claim-from-under-it
/// arrangement the settings sidebar uses.
const SKILLS_SEARCH_CONTEXT: &str = "SkillsPane > TextInput";

const SKILL_ROW_HEIGHT: f32 = 46.0;

fn skill_source_icon(source: SkillSource) -> &'static str {
    match source {
        SkillSource::Shared => "icons/package.svg",
        SkillSource::Provider(provider) => crate::ui::provider_icon(provider),
    }
}

fn skill_icon(skill: &SkillEntry) -> &'static str {
    if skill.installs.len() > 1 {
        "icons/package.svg"
    } else {
        skill_source_icon(skill.primary().source)
    }
}

/// A landed catalog older than this is rescanned when the page opens.
const SKILLS_RESCAN_AFTER: Duration = Duration::from_secs(60);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", ConfirmEntry, Some(SKILLS_SEARCH_CONTEXT)),
        KeyBinding::new("down", SelectNextEntry, Some(SKILLS_SEARCH_CONTEXT)),
        KeyBinding::new("up", SelectPreviousEntry, Some(SKILLS_SEARCH_CONTEXT)),
    ]);
}

/// One row of the virtualized skills list. Equality drives the prefix splice
/// in [`Raku::sync_skills_rows`]: a changed row — catalog identity, enabled
/// state, or selection — re-measures from that point on.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum SkillsRow {
    Section {
        label: SharedString,
        count: usize,
    },
    Skill {
        index: usize,
        row_key: u64,
        selected: bool,
    },
}

impl Raku {
    // ── Catalog ────────────────────────────────────────────────────────────

    /// Start a background library scan unless a current-enough catalog (or an
    /// in-flight scan) already covers it. Results from superseded scans are
    /// discarded by generation.
    pub(super) fn ensure_skills_catalog(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.skills_scan_pending {
            return;
        }
        let fresh = self.skills_catalog.is_some()
            && self
                .skills_scanned_at
                .is_some_and(|scanned| scanned.elapsed() < SKILLS_RESCAN_AFTER);
        if !force && fresh {
            return;
        }
        self.skills_scan_pending = true;
        self.skills_scan_generation += 1;
        let generation = self.skills_scan_generation;
        let projects = self.skill_scan_projects();
        let daemon = self.daemon.client();
        cx.spawn(async move |this, cx| {
            let catalog = cx
                .background_executor()
                .spawn(async move {
                    match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        raku_client::Command::LoadSkills { projects },
                    )? {
                        raku_client::ResponsePayload::SkillsCatalog { catalog } => Ok(catalog),
                        _ => anyhow::bail!("the daemon returned an invalid skills response"),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.skills_scan_generation != generation {
                    // A mutation invalidated this scan; the flag and the
                    // result now belong to the newer one.
                    return;
                }
                this.skills_scan_pending = false;
                match catalog {
                    Ok(catalog) => {
                        this.skills_catalog = Some(Rc::new(catalog));
                        this.skills_scanned_at = Some(Instant::now());
                    }
                    Err(error) => this.show_toast(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Drop any in-flight scan's claim and rescan now. Called after every
    /// mutation, so the library on screen always re-reads the disk it just
    /// changed.
    fn invalidate_skills_catalog(&mut self, cx: &mut Context<Self>) {
        self.skills_scan_generation += 1;
        self.skills_scan_pending = false;
        self.ensure_skills_catalog(true, cx);
    }

    /// `(display name, path)` per scannable project. Projectless workspaces
    /// are generated directories that never hold curated skills.
    fn skill_scan_projects(&self) -> Vec<(String, PathBuf)> {
        self.state
            .projects
            .iter()
            .filter(|project| !project.is_projectless())
            .map(|project| (project.display_name(), project.path.clone()))
            .collect()
    }

    // ── Mutations ──────────────────────────────────────────────────────────

    /// Flip every copy of the skill keyed by `primary_dir`. A skill installed
    /// into several roots is one skill; the switch converges all of them.
    fn toggle_skill_enabled(
        &mut self,
        primary_dir: PathBuf,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(skill) = self.skills_catalog.as_mut().and_then(|catalog| {
            Rc::make_mut(catalog)
                .skills
                .iter_mut()
                .find(|skill| skill.primary().dir == primary_dir)
        }) else {
            return;
        };
        // The switch answers immediately. The rescan confirms from disk.
        skill.enabled = enabled;
        skill.row_key = skill.row_key.wrapping_add(1);
        let mut dirs = Vec::with_capacity(skill.installs.len());
        for install in &mut skill.installs {
            dirs.push(install.dir.clone());
            install.enabled = enabled;
            install.skill_file = install.dir.join(if enabled {
                crate::skills::SKILL_FILE
            } else {
                crate::skills::DISABLED_SKILL_FILE
            });
        }
        self.skills_scan_generation += 1;
        self.skills_scan_pending = false;
        let daemon = self.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        raku_client::Command::SetSkillsEnabled { dirs, enabled },
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = result {
                    this.show_toast(tr!("skills.toggle_failed", error = error));
                }
                this.invalidate_skills_catalog(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Only trash the installations shown in the confirmation, even if a
    /// background scan has found more copies since the prompt opened.
    fn delete_skill(&mut self, name: String, dirs: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.skills_selected.as_ref() == dirs.first() {
            self.skills_selected = None;
        }
        if let Some(catalog) = self.skills_catalog.as_mut() {
            Rc::make_mut(catalog)
                .skills
                .retain(|skill| Some(&skill.primary().dir) != dirs.first());
        }
        self.skills_scan_generation += 1;
        self.skills_scan_pending = false;
        let daemon = self.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        raku_client::Command::TrashSkills { dirs },
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(_) => this.show_success_toast(tr!("skills.deleted_toast", name = name)),
                    Err(error) => {
                        this.show_toast(tr!("skills.delete_failed", error = error));
                    }
                }
                this.invalidate_skills_catalog(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Keep the search field focused while walking the filtered list.
    fn step_skill_selection(&mut self, key: &str, cx: &mut Context<Self>) {
        let rows = self.skills_rows.borrow();
        let entries: Vec<(usize, usize)> = rows
            .iter()
            .enumerate()
            .filter_map(|(row_index, row)| match row {
                SkillsRow::Skill { index, .. } => Some((row_index, *index)),
                _ => None,
            })
            .collect();
        drop(rows);
        if entries.is_empty() {
            return;
        }
        let Some(catalog) = self.skills_catalog.clone() else {
            return;
        };
        let current = self.skills_selected.as_ref().and_then(|selected| {
            entries.iter().position(|(_, index)| {
                catalog
                    .skills
                    .get(*index)
                    .is_some_and(|skill| &skill.primary().dir == selected)
            })
        });
        let Some(next) = next_picker_highlight(current, entries.len(), key) else {
            return;
        };
        let (row_index, catalog_index) = entries[next];
        let Some(skill) = catalog.skills.get(catalog_index) else {
            return;
        };
        self.skills_selected = Some(skill.primary().dir.clone());
        self.skills_list_state.scroll_to_reveal_item(row_index);
        cx.notify();
    }

    // ── Page ───────────────────────────────────────────────────────────────

    pub(super) fn render_skills_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let catalog = self.skills_catalog.clone();
        let query = self.skills_search.read(cx).content().trim().to_lowercase();

        let Some(catalog) = catalog else {
            // The startup prefetch makes this a first-frames-only state.
            return div()
                .size_full()
                .pt(px(12.0))
                .child(skills_status_row(&theme, tr!("skills.scanning")))
                .into_any_element();
        };
        if catalog.skills.is_empty() {
            return skills_empty_state(&theme).into_any_element();
        }

        let indices = self.visible_skill_indices(&catalog, &query);
        let rows = self.skills_rows_from(&catalog, &indices, self.skills_selected.as_deref());
        self.sync_skills_rows(&rows);
        self.render_skills_list_column(&catalog, &query, &rows, &theme, cx)
            .into_any_element()
    }

    fn render_skills_list_column(
        &self,
        catalog: &SkillsCatalog,
        query: &str,
        rows: &[SkillsRow],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let shown = rows
            .iter()
            .filter(|row| matches!(row, SkillsRow::Skill { .. }))
            .count();
        let total = catalog.skills.len();
        let footer = if !query.is_empty() || self.skills_source_filter.is_some() {
            tr!("skills.filter_caption", shown = shown, total = total)
        } else {
            let disabled = catalog.disabled_count();
            let mut caption = if total == 1 {
                tr!("skills.count_one")
            } else {
                tr!("skills.count_many", count = total)
            };
            if disabled > 0 {
                caption.push_str(" · ");
                caption.push_str(&tr!("skills.count_disabled", count = disabled));
            }
            caption
        };

        let body: AnyElement = if rows.is_empty() {
            skills_status_row(
                theme,
                if total == 0 {
                    tr!("skills.empty_title")
                } else {
                    tr!("skills.no_match")
                },
            )
            .into_any_element()
        } else {
            let entity = cx.entity().downgrade();
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(
                    div().px(px(15.0)).size_full().child(bounce(
                        &self.skills_list_state,
                        &self.skills_scrollbar,
                        list(self.skills_list_state.clone(), move |index, _window, cx| {
                            entity
                                .upgrade()
                                .map(|entity| {
                                    entity.update(cx, |this, cx| this.skills_row(index, cx))
                                })
                                .unwrap_or_else(|| div().into_any_element())
                        })
                        .size_full(),
                    )),
                )
                .child(scrollbar::vertical(
                    &self.skills_list_state,
                    &self.skills_scrollbar,
                ))
                .into_any_element()
        };

        div()
            .key_context(SKILLS_PANE_CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNextEntry, _, cx| {
                this.step_skill_selection("down", cx);
            }))
            .on_action(cx.listener(|this, _: &SelectPreviousEntry, _, cx| {
                this.step_skill_selection("up", cx);
            }))
            .on_action(cx.listener(|this, _: &ConfirmEntry, window, cx| {
                // Enter moves from search to the highlighted row's controls.
                if this
                    .skills_rows
                    .borrow()
                    .iter()
                    .any(|row| matches!(row, SkillsRow::Skill { selected: true, .. }))
                {
                    window.focus(&this.skill_toggle_focus, cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px(px(24.0))
                    .pb(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div().flex_1().min_w_0().child(
                            TextField::new("skills-search-field", self.skills_search.clone())
                                .icon("icons/search.svg", 13.0)
                                .w_full(),
                        ),
                    )
                    .child(
                        div()
                            .w(px(154.0))
                            .flex_none()
                            .child(self.render_skills_source_filter(catalog, theme, cx)),
                    ),
            )
            .child(body)
            .child(
                div()
                    .flex_none()
                    .h(px(26.0))
                    .px(px(12.0))
                    .border_t_1()
                    .border_color(theme.border)
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_ghost)
                    .child(SharedString::from(footer)),
            )
    }

    /// The provider filter over the list. `None` — every source — is the
    /// default; the menu shows per-source counts so an empty pick is never a
    /// surprise.
    fn render_skills_source_filter(
        &self,
        catalog: &SkillsCatalog,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = self.skills_source_filter;
        let chip_label = match current {
            None => tr!("skills.filter_all"),
            Some(source) => source.label(),
        };
        let mut counts: HashMap<SkillSource, usize> = HashMap::new();
        for skill in &catalog.skills {
            let mut seen = Vec::new();
            for install in &skill.installs {
                if !seen.contains(&install.source) {
                    seen.push(install.source);
                    *counts.entry(install.source).or_default() += 1;
                }
            }
        }
        let weak = cx.entity().downgrade();
        let handle = self.settings_menu_handle("skills-source-filter", cx);
        let sources = [
            SkillSource::Shared,
            SkillSource::Provider(ProviderKind::Claude),
            SkillSource::Provider(ProviderKind::Codex),
            SkillSource::Provider(ProviderKind::Pi),
            SkillSource::Provider(ProviderKind::Antigravity),
        ];
        dropdown_menu(
            MenuChip::new("skills-source-filter")
                .icon(
                    match current {
                        None => "icons/package.svg",
                        Some(source) => skill_source_icon(source),
                    },
                    theme.text_tertiary,
                )
                .label(chip_label)
                .outlined()
                .background(theme.settings_card())
                .height(px(26.0))
                .selected(handle.is_open())
                .w_full()
                .justify_between(),
            "skills-source-filter-menu",
            &handle,
            MenuAlign::BelowLeft,
            move |_| {
                let mut items = Vec::new();
                {
                    let weak = weak.clone();
                    items.push(
                        MenuItem::new(tr!("skills.filter_all"), move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.skills_selected = None;
                                this.skills_source_filter = None;
                                cx.notify();
                            });
                        })
                        .selected(current.is_none()),
                    );
                }
                items.push(MenuItem::Separator);
                for source in sources {
                    let weak = weak.clone();
                    let count = counts.get(&source).copied().unwrap_or(0);
                    let label = if count > 0 {
                        format!("{} · {count}", source.label())
                    } else {
                        source.label()
                    };
                    items.push(
                        MenuItem::new(label, move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.skills_selected = None;
                                this.skills_source_filter = Some(source);
                                cx.notify();
                            });
                        })
                        .icon(skill_source_icon(source))
                        .selected(current == Some(source)),
                    );
                }
                items
            },
        )
    }

    // ── List rows ──────────────────────────────────────────────────────────

    /// Catalog indices the query and source filter leave visible, in catalog
    /// order. A grouped skill passes a source filter when any of its copies
    /// lives in that source's tree.
    fn visible_skill_indices(&self, catalog: &SkillsCatalog, query: &str) -> Vec<usize> {
        catalog
            .skills
            .iter()
            .enumerate()
            .filter(|(_, skill)| {
                self.skills_source_filter.is_none_or(|filter| {
                    skill
                        .installs
                        .iter()
                        .any(|install| install.source == filter)
                }) && (query.is_empty() || skill_matches(skill, query))
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The visible rows: a section per scope group, each holding its skills.
    fn skills_rows_from(
        &self,
        catalog: &SkillsCatalog,
        indices: &[usize],
        selected: Option<&Path>,
    ) -> Vec<SkillsRow> {
        let mut rows = Vec::new();
        let mut section_start: Option<usize> = None;
        let mut current: Option<&Option<String>> = None;
        for &index in indices {
            let Some(skill) = catalog.skills.get(index) else {
                continue;
            };
            if current != Some(&skill.project) {
                current = Some(&skill.project);
                if let Some(start) = section_start {
                    backfill_section_count(&mut rows, start);
                }
                section_start = Some(rows.len());
                let label = SharedString::from(match &skill.project {
                    Some(project) => project.clone(),
                    None => tr!("skills.section_user"),
                });
                rows.push(SkillsRow::Section { label, count: 0 });
            }
            rows.push(SkillsRow::Skill {
                index,
                row_key: skill.row_key,
                selected: selected == Some(skill.primary().dir.as_path()),
            });
        }
        if let Some(start) = section_start {
            backfill_section_count(&mut rows, start);
        }
        rows
    }

    /// Keep the virtualized list in sync with the freshly computed rows.
    /// Sharing a prefix keeps scroll position across filter keystrokes and
    /// selection moves; everything after the first change re-measures.
    fn sync_skills_rows(&self, rows: &[SkillsRow]) {
        let mut cached = self.skills_rows.borrow_mut();
        if cached.as_slice() == rows {
            return;
        }
        let prefix = cached
            .iter()
            .zip(rows.iter())
            .take_while(|(cached, fresh)| cached == fresh)
            .count();
        let old_count = cached.len();
        *cached = rows.to_vec();
        if old_count == 0 {
            self.skills_list_state.reset(rows.len());
            self.skills_list_state.set_size_hints(
                0..rows.len(),
                (0..rows.len()).map(|index| Some(skills_row_height_hint(rows, index))),
            );
        } else {
            self.skills_list_state
                .splice(prefix..old_count, rows.len() - prefix);
            self.skills_list_state.set_size_hints(
                prefix..rows.len(),
                (prefix..rows.len()).map(|index| Some(skills_row_height_hint(rows, index))),
            );
        }
    }

    pub(super) fn remeasure_skills_list(&self) {
        let rows = self.skills_rows.borrow();
        self.skills_scrollbar.reset();
        self.skills_list_state.reset(rows.len());
        self.skills_list_state.set_size_hints(
            0..rows.len(),
            (0..rows.len()).map(|index| Some(skills_row_height_hint(&rows, index))),
        );
    }

    /// One list row, built only while visible. Reads the per-frame row cache;
    /// a stale index from a frame racing a rescan renders empty rather than
    /// panicking.
    fn skills_row(&self, row: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let rows = self.skills_rows.borrow();
        let Some(entry) = rows.get(row) else {
            return div().into_any_element();
        };
        match entry {
            SkillsRow::Section { label, count } => {
                let first = row == 0;
                div()
                    .w_full()
                    .pt(px(if first { 10.0 } else { 18.0 }))
                    .pb(px(4.0))
                    .px(px(9.0))
                    .flex()
                    .items_baseline()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(label.to_uppercase())),
                    )
                    .child(
                        div()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_ghost)
                            .child(SharedString::from(count.to_string())),
                    )
                    .into_any_element()
            }
            SkillsRow::Skill {
                index, selected, ..
            } => {
                let index = *index;
                let selected = *selected;
                drop(rows);
                let catalog = self.skills_catalog.clone();
                let Some(skill) = catalog
                    .as_deref()
                    .and_then(|catalog| catalog.skills.get(index))
                else {
                    return div().into_any_element();
                };
                self.render_skills_list_row(skill, selected, &theme, cx)
            }
        }
    }

    fn render_skills_list_row(
        &self,
        skill: &SkillEntry,
        selected: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dir = skill.primary().dir.clone();
        let enabled = skill.enabled;
        let id = dir.to_string_lossy();
        let toggle = toggle_switch(
            SharedString::from(format!("skill-enabled-{id}")),
            enabled,
            false,
            *theme,
            cx,
            {
                let dir = dir.clone();
                move |this, _, cx| this.toggle_skill_enabled(dir.clone(), !enabled, cx)
            },
        )
        .aria_label(if enabled {
            tr!("skills.disable_named", name = skill.name)
        } else {
            tr!("skills.enable_named", name = skill.name)
        })
        .when(selected, |toggle| {
            toggle.track_focus(&self.skill_toggle_focus)
        });

        let menu = self.settings_menu_handle(format!("skill-actions-{id}"), cx);
        let highlighted = selected || menu.is_open();
        let keyboard_menu = menu.clone();
        let row = div()
            .id(SharedString::from(format!("skill-item-{}", skill.row_key)))
            .w_full()
            .h(px(SKILL_ROW_HEIGHT))
            .px(px(9.0))
            .rounded(px(8.0))
            .when(highlighted, |row| row.bg(theme.sidebar_item_background))
            .when(!highlighted, |row| row.hover(|row| row.bg(theme.overlay)))
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "f10" && event.keystroke.modifiers.shift {
                    keyboard_menu.open_context_menu(window, cx);
                    cx.stop_propagation();
                }
            })
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(icon(skill_icon(skill), 16.0, theme.text_secondary))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(sp(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .child(skill.name.clone()),
            )
            .when(!enabled, |row| {
                row.child(
                    div()
                        .flex_none()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(theme.text_secondary)
                        .child(tr!("skills.disabled_badge")),
                )
            })
            .child(
                div()
                    .max_w(px(160.0))
                    .truncate()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .text_color(theme.text_secondary)
                    .child(skill.sources_label()),
            )
            .child(toggle);

        let file = skill.primary().skill_file.clone();
        let weak = cx.weak_entity();
        context_menu(
            row,
            SharedString::from(format!("skill-menu-{id}")),
            &menu,
            move |_| {
                let open = file.clone();
                let reveal = file.clone();
                let copy = dir.clone();
                let delete = dir.clone();
                let copied = weak.clone();
                let remove = weak.clone();
                vec![
                    MenuItem::new(tr!("skills.open_file"), move |_, cx| {
                        crate::platform::open_with_default_app(&open, cx);
                    })
                    .icon("icons/pencil.svg"),
                    MenuItem::new(crate::platform::reveal_label(), move |_, cx| {
                        crate::platform::reveal_in_file_manager(&reveal, cx);
                    })
                    .icon("icons/folder.svg"),
                    MenuItem::new(tr!("skills.copy_path"), move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            copy.display().to_string(),
                        ));
                        let _ = copied.update(cx, |this, cx| {
                            this.show_success_toast(tr!("skills.path_copied"));
                            cx.notify();
                        });
                    })
                    .icon("icons/copy.svg"),
                    MenuItem::Separator,
                    MenuItem::new(tr!("skills.delete"), move |window, cx| {
                        let _ = remove.update(cx, |this, cx| {
                            this.confirm_delete_skill(&delete, window, cx);
                        });
                    })
                    .icon("icons/trash.svg")
                    .destructive(),
                ]
            },
        )
    }

    fn confirm_delete_skill(&self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(skill) = self.skills_catalog.as_ref().and_then(|catalog| {
            catalog
                .skills
                .iter()
                .find(|skill| skill.primary().dir == dir)
        }) else {
            return;
        };
        let name = skill.name.clone();
        let dirs: Vec<_> = skill
            .installs
            .iter()
            .map(|install| install.dir.clone())
            .collect();
        let paths = dirs
            .iter()
            .map(|dir| compact_path(dir))
            .collect::<Vec<_>>()
            .join("\n");
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            &format!("{} — {}", tr!("skills.confirm_delete"), skill.name),
            Some(&paths),
            &[tr!("common.cancel").as_str(), tr!("skills.delete").as_str()],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await.ok() == Some(1) {
                let _ = this.update(cx, |this, cx| this.delete_skill(name, dirs, cx));
            }
        })
        .detach();
    }
}

fn skills_empty_state(theme: &Theme) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .px(px(40.0))
        .py(px(40.0))
        .child(
            div()
                .w(px(44.0))
                .h(px(44.0))
                .rounded(px(11.0))
                .bg(theme.overlay)
                .flex()
                .items_center()
                .justify_center()
                .child(icon("icons/package.svg", 21.0, theme.text_tertiary)),
        )
        .child(
            div()
                .text_size(sp(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(tr!("skills.empty_title")),
        )
        .child(
            div()
                .max_w(px(420.0))
                .text_size(sp(SMALL_UI_FONT_SIZE))
                .line_height(sp(17.0))
                .text_color(theme.text_secondary)
                .text_center()
                .child(tr!("skills.empty_description")),
        )
}

/// Fill in a section header's count now that its span is known.
fn backfill_section_count(rows: &mut [SkillsRow], start: usize) {
    let count = rows.len() - start - 1;
    if let Some(SkillsRow::Section { count: slot, .. }) = rows.get_mut(start) {
        *slot = count;
    }
}

fn skill_matches(skill: &SkillEntry, query: &str) -> bool {
    skill.name.to_lowercase().contains(query)
        || skill.description.to_lowercase().contains(query)
        || skill
            .installs
            .iter()
            .any(|install| install.source.label().to_lowercase().contains(query))
        || skill
            .project
            .as_ref()
            .is_some_and(|project| project.to_lowercase().contains(query))
}

fn skills_status_row(theme: &Theme, message: String) -> Div {
    div()
        .px(px(18.0))
        .py(px(16.0))
        .text_size(sp(SMALL_UI_FONT_SIZE))
        .text_color(theme.text_tertiary)
        .child(SharedString::from(message))
}

fn skills_row_height_hint(rows: &[SkillsRow], index: usize) -> Pixels {
    match rows.get(index) {
        Some(SkillsRow::Section { .. }) => px(if index == 0 { 31.0 } else { 39.0 }),
        Some(SkillsRow::Skill { .. }) | None => px(SKILL_ROW_HEIGHT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn skills_list_size_hints_report_full_extent_before_scrolling(cx: &mut gpui::TestAppContext) {
        struct SkillsListHarness {
            list_state: ListState,
            rows: Vec<SkillsRow>,
        }

        impl Render for SkillsListHarness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let rows = self.rows.clone();
                div().w(px(260.0)).h(px(300.0)).child(
                    list(self.list_state.clone(), move |index, _, _| {
                        let height = skills_row_height_hint(&rows, index);
                        div().w_full().h(height).into_any_element()
                    })
                    .size_full(),
                )
            }
        }

        let mut rows = vec![SkillsRow::Section {
            label: "User".into(),
            count: 30,
        }];
        for i in 0..30 {
            rows.push(SkillsRow::Skill {
                index: i,
                row_key: i as u64,
                selected: i == 0,
            });
        }
        rows.push(SkillsRow::Section {
            label: "Project".into(),
            count: 30,
        });
        for i in 30..60 {
            rows.push(SkillsRow::Skill {
                index: i,
                row_key: i as u64,
                selected: false,
            });
        }

        let expected_total: f32 = (0..rows.len())
            .map(|i| f32::from(skills_row_height_hint(&rows, i)))
            .sum();
        let list_state = ListState::new(0, ListAlignment::Top, px(512.0));
        list_state.reset(rows.len());
        list_state.set_size_hints(
            0..rows.len(),
            (0..rows.len()).map(|index| Some(skills_row_height_hint(&rows, index))),
        );

        let (_harness, cx) = cx.add_window_view(|_, _| SkillsListHarness {
            list_state: list_state.clone(),
            rows,
        });
        cx.run_until_parked();

        assert_eq!(
            list_state.max_offset_for_scrollbar().y,
            px(expected_total - 300.0)
        );
    }
}
