use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::simulator::SimulatorView;

mod diff;
mod editor;
mod files;
#[cfg(test)]
mod tests;

pub(super) use diff::{DiffRowStyle, ReviewDiffTreeRow, render_diff_code_row};
pub(super) use editor::{FileImageSource, is_image_file, is_svg_file, read_workspace_image};
pub(super) use files::{
    AttachmentFile, WorkingTreeEntry, file_icon_for_path, markdown_workspace_file,
    markdown_workspace_file_in,
};

const TAB_SCROLL_FADE_WIDTH: f32 = 24.0;
const RIGHT_TITLEBAR_GAP: f32 = 6.0;
pub(super) const RIGHT_WINDOW_NAVIGATION_WIDTH: f32 = 14.0 + files::RIGHT_PANEL_TOGGLE_SIZE;

fn is_right_panel_menu_id(id: &str) -> bool {
    id == "add-right-panel-surface" || id.starts_with("right-panel-tab-share-")
}

fn vertical_focus_step(key: &str, current: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last = len - 1;
    match key {
        "down" => Some(current.map_or(0, |index| (index + 1).min(last))),
        "up" => Some(current.map_or(last, |index| index.saturating_sub(1))),
        "home" => Some(0),
        "end" => Some(last),
        _ => None,
    }
}

fn move_vertical_focus(
    key: &str,
    focuses: &[FocusHandle],
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some(current) = focuses.iter().position(|focus| focus.is_focused(window)) else {
        return false;
    };
    let Some(next) = vertical_focus_step(key, Some(current), focuses.len()) else {
        return false;
    };
    if let Some(target) = focuses.get(next) {
        window.focus(target, cx);
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusSurfaceTarget {
    KeepActive,
    ActivateTab(usize),
    OpenNew,
}

fn focus_existing_surface_target(
    surfaces: &[RightPanelSurface],
    active_surface: Option<usize>,
    matches_kind: fn(&RightPanelSurface) -> bool,
) -> FocusSurfaceTarget {
    if active_surface
        .and_then(|index| surfaces.get(index))
        .is_some_and(matches_kind)
    {
        return FocusSurfaceTarget::KeepActive;
    }
    match surfaces.iter().position(matches_kind) {
        Some(index) => FocusSurfaceTarget::ActivateTab(index),
        None => FocusSurfaceTarget::OpenNew,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum RightPanelSurface {
    Browser(Uuid),
    Terminal(Uuid),
    Simulator(Uuid),
    BackgroundWork {
        key: BackgroundWorkKey,
        title: String,
    },
    Files,
    Diff,
    /// What occupies the selected task's context window.
    Context,
    File(String),
    AttachmentFile(AttachmentFile),
    /// A pasted text attachment, shown from the in-memory text its chip
    /// carries rather than from a workspace file.
    PastedText {
        id: Uuid,
        name: SharedString,
        text: SharedString,
    },
    /// A read-only side chat branched off the task. The title is captured
    /// when the tab opens, like a background-work tab's.
    SideChat {
        id: Uuid,
        title: SharedString,
    },
}

impl RightPanelSurface {
    pub(super) fn new_browser() -> Self {
        Self::Browser(Uuid::new_v4())
    }

    pub(super) fn new_terminal() -> Self {
        Self::Terminal(Uuid::new_v4())
    }

    pub(super) fn new_simulator() -> Self {
        Self::Simulator(Uuid::new_v4())
    }

    /// A tab of `kind` that already exists.
    pub(super) fn of_kind(kind: host_tools::PanelSurfaceKind, id: Uuid) -> Self {
        match kind {
            host_tools::PanelSurfaceKind::Browser => Self::Browser(id),
            host_tools::PanelSurfaceKind::Terminal => Self::Terminal(id),
            host_tools::PanelSurfaceKind::Simulator => Self::Simulator(id),
        }
    }

    /// The tab's identity for surfaces agents can use.
    fn shareable(&self) -> Option<(Uuid, host_tools::PanelSurfaceKind)> {
        match self {
            Self::Browser(id) => Some((*id, host_tools::PanelSurfaceKind::Browser)),
            Self::Terminal(id) => Some((*id, host_tools::PanelSurfaceKind::Terminal)),
            Self::Simulator(id) => Some((*id, host_tools::PanelSurfaceKind::Simulator)),
            _ => None,
        }
    }

    pub(super) fn terminal_id(&self) -> Option<Uuid> {
        match self {
            Self::Terminal(id) => Some(*id),
            _ => None,
        }
    }

    pub(super) fn browser_id(&self) -> Option<Uuid> {
        match self {
            Self::Browser(id) => Some(*id),
            _ => None,
        }
    }

    /// Tabs an agent loses when it closes them or its task ends. Terminals
    /// are handed to the user instead.
    fn closable_id(&self) -> Option<Uuid> {
        self.browser_id().or_else(|| self.simulator_id())
    }

    pub(super) fn simulator_id(&self) -> Option<Uuid> {
        match self {
            Self::Simulator(id) => Some(*id),
            _ => None,
        }
    }

    fn take_editor_path_on_close(self, files_selected_path: &mut Option<String>) -> Option<String> {
        match self {
            Self::Files => files_selected_path.take(),
            Self::File(path) => Some(path),
            Self::AttachmentFile(attachment) => Some(attachment.editor_path()),
            _ => None,
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Browser(_) => tr!("right_panel.browser"),
            Self::Terminal(_) => tr!("right_panel.terminal"),
            Self::Simulator(_) => tr!("right_panel.simulator"),
            Self::BackgroundWork { key, title } => {
                if title.is_empty() {
                    match key.kind {
                        BackgroundWorkKind::Process => tr!("background.process"),
                        BackgroundWorkKind::Monitor => tr!("background.monitor"),
                        BackgroundWorkKind::Subagent => tr!("background.subagent"),
                    }
                } else {
                    title.clone()
                }
            }
            Self::Files => tr!("right_panel.files"),
            Self::Diff => tr!("right_panel.diff"),
            Self::Context => tr!("context_inspector.title"),
            Self::File(path) => path.rsplit('/').next().unwrap_or(path).to_owned(),
            Self::AttachmentFile(attachment) => attachment.name.to_string(),
            Self::PastedText { name, .. } => name.to_string(),
            Self::SideChat { title, .. } => title.to_string(),
        }
    }

    fn icon_path(&self) -> &'static str {
        match self {
            Self::Browser(_) => "icons/globe.svg",
            Self::Terminal(_) => "icons/terminal.svg",
            Self::Simulator(_) => "icons/ant/mobile-app.svg",
            Self::BackgroundWork { key, .. } => work_kind_icon(key.kind),
            Self::Files => "icons/folder.svg",
            Self::Diff => "icons/file-diff.svg",
            Self::Context => "icons/eye.svg",
            Self::File(path) => file_icon_for_path(path),
            Self::AttachmentFile(attachment) => file_icon_for_path(&attachment.name),
            Self::PastedText { .. } => "icons/file.svg",
            Self::SideChat { .. } => "icons/ant/messages.svg",
        }
    }

    fn is_root_hosted(&self) -> bool {
        matches!(
            self,
            Self::BackgroundWork { .. } | Self::Context | Self::SideChat { .. }
        )
    }
}

pub(super) struct RightPanelFileEditor {
    pub(super) state: Entity<TextInput>,
    /// Uploaded files retain their daemon reference and are always read-only.
    pub(super) attachment: Option<AttachmentFile>,
    /// The checkout `disk_content` was read from. A task can move into a new
    /// worktree while this file has unsaved edits, and those still belong to
    /// the file they were made in.
    pub(super) root: Option<PathBuf>,
    pub(super) disk_content: String,
    /// Workspace file path confirmed on a background worker for direct local
    /// WebView loads (relative `<script>`/`<link>`/images resolve against it).
    pub(super) local_path: Option<PathBuf>,
    /// Image bytes are fetched and prepared on a worker. Rendering only reads
    /// this source; GPUI decodes encoded images through its background cache.
    pub(super) image: Option<Result<FileImageSource, String>>,
    /// Local path (workspace file or disposable temp cache) for PDF previews.
    pub(super) pdf_path: Option<Result<PathBuf, String>>,
    pub(super) pdf_fingerprint: Option<(u64, Option<std::time::SystemTime>)>,
    /// Parsed table data for CSV/TSV previews, computed off the UI thread.
    pub(super) csv: Option<Result<Arc<artifacts::CsvTable>, String>>,
    pub(super) csv_view: Option<artifacts::CsvTableViewState>,
    /// Embedded `BrowserView` id in `RightPanel::browsers` for HTML/PDF previews.
    pub(super) webview_id: Option<Uuid>,
    /// `preview_epoch` last loaded into the embedded `BrowserView`.
    pub(super) webview_loaded_epoch: u64,
    pub(super) preview: bool,
    /// Bumped only when the embedded WebView must (re)load: the file's disk
    /// content or PDF changed, HTML preview was switched on, or the user asked
    /// for a reload. Session restores and saves leave it alone so scroll and
    /// page state survive.
    pub(super) preview_epoch: u64,
    /// Guards in-flight SVG decodes and CSV parses started from the buffer. A
    /// result whose epoch no longer matches describes superseded content.
    pub(super) parse_epoch: u64,
    pub(super) writable: bool,
    pub(super) dirty: bool,
    /// A read is in flight on the background executor. Set from the moment the
    /// editor is created, because `render` may not touch the filesystem: until
    /// the first read lands the editor is empty and locked, and that means
    /// "not read yet", never "empty file".
    pub(super) reading: bool,
    /// Bumped whenever the editor's idea of the file changes, so a read that
    /// started earlier cannot apply over a newer truth — a save in particular,
    /// which makes any read already in flight describe the pre-save file.
    pub(super) read_epoch: u64,
    /// No project is open, so there is no file to read. HTML previews show
    /// the "preview unavailable" card instead of an empty native WebView;
    /// cleared by the next read that lands.
    pub(super) source_unavailable: bool,
}

pub(super) struct RightPanelSessionState {
    pub(super) visible: bool,
    pub(super) surfaces: Vec<RightPanelSurface>,
    pub(super) active_surface: Option<usize>,
    pub(super) surface_meta: HashMap<Uuid, host_tools::SurfaceMetadata>,
    pub(super) tabs_scroll_handle: ScrollHandle,
    pub(super) pending_tab_reveal: Option<usize>,
    pub(super) expanded_paths: HashSet<PathBuf>,
    pub(super) files_selected_path: Option<String>,
    pub(super) file_tree_visible: bool,
    pub(super) file_tree_width: f32,
    pub(super) file_editors: HashMap<String, RightPanelFileEditor>,
    pub(super) diff_source: ReviewDiffSource,
    pub(super) diff_snapshot: Option<Arc<ReviewDiffSnapshot>>,
    pub(super) diff_selected_file: Option<usize>,
    pub(super) diff_expanded_paths: HashSet<String>,
}

impl RightPanelSessionState {
    fn empty(visible: bool) -> Self {
        Self {
            visible,
            surfaces: Vec::new(),
            active_surface: None,
            surface_meta: HashMap::new(),
            tabs_scroll_handle: ScrollHandle::new(),
            pending_tab_reveal: None,
            expanded_paths: HashSet::new(),
            files_selected_path: None,
            file_tree_visible: true,
            file_tree_width: DEFAULT_FILE_TREE_WIDTH,
            file_editors: HashMap::new(),
            diff_source: ReviewDiffSource::default(),
            diff_snapshot: None,
            diff_selected_file: None,
            diff_expanded_paths: HashSet::new(),
        }
    }

    /// Closes a tab of a session that is not on screen. The panel closes with
    /// its last tab, so returning to the session does not show an empty one.
    fn remove_surface(&mut self, index: usize) {
        let removed = self.surfaces.remove(index);
        if let Some((id, _)) = removed.shareable() {
            self.surface_meta.remove(&id);
        }
        if self.surfaces.is_empty() {
            self.active_surface = None;
            self.pending_tab_reveal = None;
            self.visible = false;
            return;
        }
        self.active_surface = Some(match self.active_surface {
            Some(active) if active > index => active - 1,
            Some(active) if active == index => index.saturating_sub(1),
            Some(active) => active.min(self.surfaces.len() - 1),
            None => 0,
        });
    }

    fn take_or_closed(states: &mut HashMap<Uuid, Self>, session_id: Uuid) -> Self {
        states
            .remove(&session_id)
            .unwrap_or_else(|| Self::empty(false))
    }
}

/// Snapshot of host-owned state that [`RightPanel`] renders or compares against,
/// passed by value from [`Raku`] so [`RightPanel`] never borrows [`Raku`] while
/// [`Raku`] is already mutably borrowed.
#[derive(Clone)]
pub(super) struct RightPanelHostContext {
    pub(super) selected_session: Option<Uuid>,
    pub(super) workspace_path: Option<PathBuf>,
    pub(super) has_selected_project: bool,
    pub(super) markdown_preview: bool,
    pub(super) render_math: bool,
    pub(super) code_font_size: f32,
    pub(super) transcript_markdown_metrics: MarkdownMetrics,
    pub(super) mention_file_index: Arc<Vec<FileEntry>>,
    pub(super) mention_file_index_path: Option<PathBuf>,
    pub(super) mention_file_index_loading: bool,
    pub(super) latest_review_turn_source: Option<ReviewDiffSource>,
    pub(super) can_side_chat: bool,
    pub(super) markdown_link_handler: md::render::LinkHandler,
}

/// Deferred mutations that [`RightPanel`] asks [`Raku`] to apply after
/// releasing its borrow of [`RightPanel`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct RightPanelEffects {
    pub(super) visible: Option<bool>,
    pub(super) widen_for_file_editor: Option<u32>,
    pub(super) widen_for_review: bool,
    pub(super) toast: Option<String>,
    pub(super) refresh_composer_sources: bool,
    pub(super) notify_transcript_pane: bool,
    pub(super) surfaces_changed: bool,
    pub(super) closed_surfaces: Vec<Uuid>,
}

impl RightPanelEffects {
    pub(super) fn is_empty(&self) -> bool {
        self.visible.is_none()
            && self.widen_for_file_editor.is_none()
            && !self.widen_for_review
            && self.toast.is_none()
            && !self.refresh_composer_sources
            && !self.notify_transcript_pane
            && !self.surfaces_changed
            && self.closed_surfaces.is_empty()
    }

    pub(super) fn merge(&mut self, other: Self) {
        if other.visible.is_some() {
            self.visible = other.visible;
        }
        if other.widen_for_file_editor.is_some() {
            self.widen_for_file_editor = other.widen_for_file_editor;
        }
        self.widen_for_review |= other.widen_for_review;
        if other.toast.is_some() {
            self.toast = other.toast;
        }
        self.refresh_composer_sources |= other.refresh_composer_sources;
        self.notify_transcript_pane |= other.notify_transcript_pane;
        self.surfaces_changed |= other.surfaces_changed;
        self.closed_surfaces.extend(other.closed_surfaces);
    }
}

#[derive(Clone, Debug)]
pub(super) enum RightPanelEvent {
    ApplyEffects(RightPanelEffects),
    ToggleMarkdownPreview,
    BeginPanelResize {
        target: PanelResizeTarget,
        mouse_x: f32,
    },
    StagePickedElement {
        browser_id: Uuid,
        element: crate::browser::PickedBrowserElement,
    },
    StageConsoleErrors {
        browser_id: Uuid,
        url: String,
        title: String,
        entries: Vec<crate::browser::BrowserConsoleEntry>,
    },
    StageTerminalSelection {
        terminal_id: Uuid,
        cwd: PathBuf,
        selected_text: String,
    },
    StageFailedCommand {
        terminal_id: Uuid,
        cwd: PathBuf,
        exit_code: i32,
        output: String,
    },
    BrowserOriginChanged {
        browser_id: Uuid,
        url: Option<String>,
    },
    BrowserCommitted {
        browser_id: Uuid,
        url: String,
        document_generation: u64,
    },
    SimulatorDeviceChanged {
        simulator_id: Uuid,
        udid: Option<String>,
    },
    StageSimulatorScreenshot {
        simulator_id: Uuid,
        filename: String,
        png: Vec<u8>,
    },
    SurfaceGrantRevoked {
        surface_id: Uuid,
        caller_session_id: Option<Uuid>,
    },
    /// The user took back Control of a terminal, by revoking it or lowering it
    /// to read access.
    TerminalControlWithdrawn {
        callers: Vec<Uuid>,
    },
}

/// Sharing covers the device the menu was opened for, not one that has
/// replaced it since.
fn device_to_share(showing: Option<String>, expected: Option<String>) -> Option<String> {
    showing.filter(|device| expected.as_ref() == Some(device))
}

#[derive(Clone, Default)]
struct ShareContextSnapshot {
    session_id: Option<Uuid>,
    is_eligible: bool,
    is_group: bool,
    group_members: Vec<(Uuid, String)>,
    caller_names: HashMap<Uuid, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceBadgeTone {
    Accent,
    Control,
    Warning,
}

#[derive(Debug, PartialEq, Eq)]
struct SurfaceBadge {
    icon: &'static str,
    label: Option<String>,
    tooltip: Option<String>,
    tone: SurfaceBadgeTone,
}

fn surface_badge_for_meta(
    meta: &host_tools::SurfaceMetadata,
    share_ctx: &ShareContextSnapshot,
    now: std::time::Instant,
) -> Option<SurfaceBadge> {
    match &meta.owner {
        host_tools::SurfaceOwner::Agent { caller_session_id } => {
            let (label, tooltip) = match share_ctx.caller_names.get(caller_session_id) {
                Some(name) => (
                    Some(name.clone()),
                    Some(tr!("right_panel.badge_agent_named", name = name)),
                ),
                None => (None, Some(tr!("right_panel.badge_agent"))),
            };
            Some(SurfaceBadge {
                icon: "icons/bot.svg",
                label,
                tooltip,
                tone: SurfaceBadgeTone::Accent,
            })
        }
        host_tools::SurfaceOwner::User { grants, .. } => {
            let mut active_count = 0usize;
            let mut has_control = false;
            for record in grants.values() {
                if record.expires_at.is_some_and(|exp| now >= exp)
                    || record.grant == host_tools::AttachGrant::None
                {
                    continue;
                }
                active_count += 1;
                if record.grant == host_tools::AttachGrant::Control {
                    has_control = true;
                }
            }
            if active_count > 0 {
                if has_control {
                    // Not the agent-owned bot: without a label, the icon is all
                    // that tells the two apart besides color.
                    Some(SurfaceBadge {
                        icon: "icons/lock-open.svg",
                        label: None,
                        tooltip: Some(tr!("right_panel.badge_control")),
                        tone: SurfaceBadgeTone::Control,
                    })
                } else {
                    let label = if share_ctx.is_group {
                        tr!("right_panel.badge_shared_count", count = active_count)
                    } else {
                        tr!("right_panel.badge_shared")
                    };
                    Some(SurfaceBadge {
                        icon: "icons/eye.svg",
                        label: Some(label),
                        tooltip: None,
                        tone: SurfaceBadgeTone::Accent,
                    })
                }
            } else if meta.suspended_origin_note.is_some() {
                Some(SurfaceBadge {
                    icon: "icons/alert.svg",
                    label: Some(tr!("right_panel.badge_suspended")),
                    tooltip: None,
                    tone: SurfaceBadgeTone::Warning,
                })
            } else {
                None
            }
        }
    }
}

/// Cheaply comparable projection of root state that can invalidate a cached
/// self-contained [`RightPanel`] surface. Unrelated root updates (such as main
/// transcript streaming commits) leave this identical and skip rebuilding the
/// right panel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RightPanelRootSnapshot {
    pub(super) theme_is_dark: bool,
    pub(super) fonts_generation: u64,
    pub(super) language: raku_protocol::i18n::AppLanguage,
    pub(super) code_font_size_bits: u32,
    pub(super) transcript_font_size: raku_client::persistence::TranscriptFontSize,
    pub(super) render_math: bool,
    pub(super) markdown_preview: bool,
    pub(super) selected_session: Option<Uuid>,
    pub(super) has_selected_project: bool,
    pub(super) workspace_path_hash: u64,
    pub(super) latest_review_turn: Option<ReviewDiffSource>,
    pub(super) side_chat_tabs_hash: u64,
    pub(super) can_side_chat: bool,
    pub(super) images_revision: u64,
}

/// Decides whether an incoming root change should invalidate [`RightPanel`].
///
/// Panel slides suppress fan-out, root-hosted surfaces (`BackgroundWork`,
/// `Context`, `SideChat`) always refresh when visible, and self-contained
/// surfaces only rebuild when a field in [`RightPanelRootSnapshot`] changed.
pub(super) fn should_notify_from_root_change(
    panels_sliding: bool,
    right_panel_visible: bool,
    active_surface: Option<&RightPanelSurface>,
    last_snapshot: Option<&RightPanelRootSnapshot>,
    next_snapshot: &RightPanelRootSnapshot,
) -> bool {
    if panels_sliding {
        return false;
    }
    if right_panel_visible && active_surface.is_some_and(RightPanelSurface::is_root_hosted) {
        return true;
    }
    last_snapshot != Some(next_snapshot)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabStripKeyAction {
    Focus(usize),
    Close(usize),
    Consume,
}

fn tab_strip_key_action(key: &str, index: usize, tab_count: usize) -> Option<TabStripKeyAction> {
    if tab_count == 0 {
        return None;
    }
    match key {
        "left" => Some(if index > 0 {
            TabStripKeyAction::Focus(index - 1)
        } else {
            TabStripKeyAction::Consume
        }),
        "right" => Some(if index + 1 < tab_count {
            TabStripKeyAction::Focus(index + 1)
        } else {
            TabStripKeyAction::Consume
        }),
        "home" => Some(TabStripKeyAction::Focus(0)),
        "end" => Some(TabStripKeyAction::Focus(tab_count - 1)),
        "backspace" | "delete" => Some(TabStripKeyAction::Close(index)),
        _ => None,
    }
}

fn right_panel_tab_label(surface: &RightPanelSurface, files_selected_path: Option<&str>) -> String {
    let label = match surface {
        RightPanelSurface::Files => files_selected_path
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("right_panel.files")),
        _ => surface.label(),
    };
    single_line_label(&label)
}

fn right_panel_tab_icon(
    surface: &RightPanelSurface,
    files_selected_path: Option<&str>,
) -> &'static str {
    match surface {
        RightPanelSurface::Files => files_selected_path
            .map(file_icon_for_path)
            .unwrap_or_else(|| surface.icon_path()),
        _ => surface.icon_path(),
    }
}

fn reusable_surface_index(
    surfaces: &[RightPanelSurface],
    requested: &RightPanelSurface,
) -> Option<usize> {
    match requested {
        RightPanelSurface::Browser(_)
        | RightPanelSurface::Terminal(_)
        | RightPanelSurface::Simulator(_) => None,
        RightPanelSurface::BackgroundWork { key, .. } => surfaces.iter().position(|surface| {
            matches!(surface, RightPanelSurface::BackgroundWork { key: candidate, .. } if candidate == key)
        }),
        RightPanelSurface::PastedText { id, .. } => surfaces.iter().position(|surface| {
            matches!(
                surface,
                RightPanelSurface::PastedText { id: candidate, .. } if candidate == id
            )
        }),
        RightPanelSurface::SideChat { id, .. } => surfaces.iter().position(|surface| {
            matches!(surface, RightPanelSurface::SideChat { id: candidate, .. } if candidate == id)
        }),
        RightPanelSurface::Files
        | RightPanelSurface::Diff
        | RightPanelSurface::Context
        | RightPanelSurface::File(_)
        | RightPanelSurface::AttachmentFile(_) => {
            surfaces.iter().position(|surface| surface == requested)
        }
    }
}

#[derive(Clone, Copy)]
enum TabScrollFadeSide {
    Left,
    Right,
}

fn tab_scroll_fade_visibility(offset_x: Pixels, max_offset: Pixels) -> (bool, bool) {
    let scrolled = -offset_x;
    let threshold = px(0.5);
    (scrolled > threshold, max_offset - scrolled > threshold)
}

fn fade_safe_tab_offset(
    current_offset: Pixels,
    max_offset: Pixels,
    item_left: Pixels,
    item_right: Pixels,
    viewport_left: Pixels,
    viewport_right: Pixels,
) -> Pixels {
    let inset = px(TAB_SCROLL_FADE_WIDTH);
    let mut offset = current_offset;
    let visible_left = item_left + offset;
    let visible_right = item_right + offset;
    if visible_left < viewport_left + inset {
        offset += viewport_left + inset - visible_left;
    } else if visible_right > viewport_right - inset {
        offset -= visible_right - (viewport_right - inset);
    }
    offset.clamp(-max_offset, px(0.0))
}

fn tab_scroll_reveal_guard(
    scroll_handle: ScrollHandle,
    tab_index: usize,
    panel: WeakEntity<RightPanel>,
) -> impl IntoElement {
    canvas(
        move |_, window, _| {
            if let Some(item) = scroll_handle.bounds_for_item(tab_index) {
                let viewport = scroll_handle.bounds();
                let offset = scroll_handle.offset();
                let safe_offset = fade_safe_tab_offset(
                    offset.x,
                    scroll_handle.max_offset().x,
                    item.left(),
                    item.right(),
                    viewport.left(),
                    viewport.right(),
                );
                if safe_offset != offset.x {
                    scroll_handle.set_offset(point(safe_offset, offset.y));
                }
            }

            window.on_next_frame(move |_, cx| {
                let _ = panel.update(cx, |this, cx| {
                    if this.pending_tab_reveal == Some(tab_index) {
                        this.pending_tab_reveal = None;
                        cx.notify();
                    }
                });
            });
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

fn tab_scroll_fade(
    scroll_handle: ScrollHandle,
    side: TabScrollFadeSide,
    surface: Hsla,
) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            let (show_left, show_right) =
                tab_scroll_fade_visibility(scroll_handle.offset().x, scroll_handle.max_offset().x);
            let visible = match side {
                TabScrollFadeSide::Left => show_left,
                TabScrollFadeSide::Right => show_right,
            };
            visible.then(|| {
                let transparent = surface.opacity(0.0);
                let background = match side {
                    TabScrollFadeSide::Left => linear_gradient(
                        90.0,
                        linear_color_stop(surface, 0.0),
                        linear_color_stop(transparent, 1.0),
                    ),
                    TabScrollFadeSide::Right => linear_gradient(
                        90.0,
                        linear_color_stop(transparent, 0.0),
                        linear_color_stop(surface, 1.0),
                    ),
                };
                fill(bounds, background)
            })
        },
        |_, fade, window, _| {
            if let Some(fade) = fade {
                window.paint_quad(fade);
            }
        },
    )
    .absolute()
    .top_0()
    .bottom_0()
    .when(matches!(side, TabScrollFadeSide::Left), |element| {
        element.left_0()
    })
    .when(matches!(side, TabScrollFadeSide::Right), |element| {
        element.right_0()
    })
    .w(px(TAB_SCROLL_FADE_WIDTH))
}

fn hash_workspace_path(path: Option<&Path>) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    hasher.finish()
}

/// Independent GPUI view entity owning all right-panel state (tabs, working tree,
/// file editors, markdown/CSV/HTML/PDF previews, file search, unified diff,
/// terminals, and browsers).
///
/// Mounted via `Entity::cached` on [`Raku`]. Interactions inside the panel notify
/// only `RightPanel` so cached sibling islands (`sidebar_pane`, `transcript_pane`)
/// replay without rebuilding, while [`RightPanel::bind`] observes
/// [`Raku`] through a lightweight [`RightPanelRootSnapshot`] so main-transcript
/// streaming does not rebuild self-contained right-panel surfaces.
pub(super) struct RightPanel {
    raku: WeakEntity<Raku>,
    daemon: raku_client::DaemonSupervisor,
    composer: Entity<ComposerInput>,
    menus: Rc<RefCell<HashMap<SharedString, ContextMenuHandle>>>,
    header_drag_armed: bool,
    panel_focus: FocusHandle,
    control_focuses: RefCell<HashMap<String, FocusHandle>>,
    last_root_snapshot: Option<RightPanelRootSnapshot>,

    session_states: HashMap<Uuid, RightPanelSessionState>,
    surfaces: Vec<RightPanelSurface>,
    active_surface: Option<usize>,
    pub(super) surface_meta: HashMap<Uuid, host_tools::SurfaceMetadata>,
    tabs_scroll_handle: ScrollHandle,
    pending_tab_reveal: Option<usize>,
    pending_terminal_focus: Option<Uuid>,
    pending_browser_focus: Option<Uuid>,
    pending_simulator_focus: Option<Uuid>,

    pub(super) files_filter: Entity<TextInput>,
    pub(super) files_list_state: ListState,
    pub(super) files_scrollbar: Rc<ScrollbarState>,
    pub(super) expanded_paths: HashSet<PathBuf>,
    pub(super) files_selected_path: Option<String>,
    pub(super) file_tree_visible: bool,
    pub(super) file_tree_width: f32,
    pub(super) working_tree: Vec<WorkingTreeEntry>,
    pub(super) filtered_working_tree: Option<Vec<WorkingTreeEntry>>,
    pub(super) files_filter_generation: u64,
    pub(super) files_filter_collapsed_paths: HashSet<PathBuf>,
    pub(super) working_trees: QueryCache<PathBuf, Vec<WorkingTreeEntry>>,

    pub(super) file_editors: HashMap<String, RightPanelFileEditor>,
    pub(super) editor_scroll_handle: ScrollHandle,
    pub(super) editor_scrollbar: Rc<ScrollbarState>,
    pub(super) file_preview_markdown: RefCell<Option<(String, MarkdownView)>>,
    pub(super) file_preview_selection: TranscriptSelection,
    pub(super) file_preview_scroll_handle: ScrollHandle,
    pub(super) file_preview_scrollbar: Rc<ScrollbarState>,
    pub(super) file_search: Option<file_search::FileSearch>,

    pub(super) pasted_text_views: HashMap<Uuid, Entity<TextInput>>,
    pub(super) pasted_text_plain: HashSet<Uuid>,
    pub(super) pasted_text_scroll: ScrollHandle,
    pub(super) pasted_text_scrollbar: Rc<ScrollbarState>,

    pub(super) diff_filter: Entity<TextInput>,
    pub(super) diff_list_state: ListState,
    pub(super) diff_scrollbar: Rc<ScrollbarState>,
    pub(super) diff_layout_width: Cell<f32>,
    pub(super) diff_hints_known_width: Cell<bool>,
    pub(super) diff_selection: TranscriptSelection,
    pub(super) diff_tree_list_state: ListState,
    pub(super) diff_tree_scrollbar: Rc<ScrollbarState>,
    pub(super) diff_source: ReviewDiffSource,
    pub(super) diff_snapshot: Option<Arc<ReviewDiffSnapshot>>,
    pub(super) diff_loading: bool,
    pub(super) diff_error: Option<String>,
    pub(super) diff_generation: u64,
    pub(super) diff_selected_file: Option<usize>,
    review_walk: Option<diff::ReviewWalk>,
    pub(super) diff_reveal_path: Option<String>,
    pub(super) diff_expanded_paths: HashSet<String>,
    pub(super) diff_tree_rows: RefCell<Vec<ReviewDiffTreeRow>>,
    pub(super) diff_tree_cursor: Option<usize>,

    pub(super) terminals: HashMap<Uuid, Entity<TerminalView>>,
    pub(super) browsers: HashMap<Uuid, Entity<BrowserView>>,
    pub(super) simulators: HashMap<Uuid, Entity<SimulatorView>>,
    agent_data_stores:
        HashMap<Uuid, crate::browser::BrowserRetained<crate::browser::BrowserWebsiteDataStore>>,
    browser_download_blocks: HashMap<Uuid, Arc<AtomicBool>>,
}

impl gpui::EventEmitter<RightPanelEvent> for RightPanel {}

impl RightPanel {
    pub(super) fn new(
        daemon: raku_client::DaemonSupervisor,
        composer: Entity<ComposerInput>,
        menus: Rc<RefCell<HashMap<SharedString, ContextMenuHandle>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let files_filter = cx.new(|cx| {
            TextInput::new(window, cx)
                .clear_on_escape()
                .placeholder(tr!("files.filter_files"))
        });
        let diff_filter =
            cx.new(|cx| TextInput::new(window, cx).placeholder(tr!("diff.filter_files")));
        cx.subscribe(
            &files_filter,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Edited) {
                    this.files_filter_collapsed_paths.clear();
                    this.files_list_state.scroll_to(ListOffset {
                        item_ix: 0,
                        offset_in_item: px(0.0),
                    });
                    if let Some(host) = this.host_context(cx) {
                        let effects = this.sync_files_filter(&host, cx);
                        this.emit_effects(effects, cx);
                    }
                    cx.notify();
                }
            },
        )
        .detach();
        cx.subscribe(
            &diff_filter,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Edited) {
                    this.sync_diff_tree_rows(cx);
                    cx.notify();
                }
            },
        )
        .detach();

        let view_id = cx.entity_id();
        let diff_list_state = ListState::new(0, ListAlignment::Top, px(512.0));
        diff_list_state.set_scroll_handler(move |_, _, cx| cx.notify(view_id));

        Self {
            raku: WeakEntity::new_invalid(),
            daemon,
            composer,
            menus,
            header_drag_armed: false,
            panel_focus: cx.focus_handle(),
            control_focuses: RefCell::new(HashMap::new()),
            last_root_snapshot: None,
            session_states: HashMap::new(),
            surfaces: Vec::new(),
            active_surface: None,
            surface_meta: HashMap::new(),
            tabs_scroll_handle: ScrollHandle::new(),
            pending_tab_reveal: None,
            pending_terminal_focus: None,
            pending_browser_focus: None,
            pending_simulator_focus: None,
            files_filter,
            files_list_state: ListState::new(0, ListAlignment::Top, px(180.0))
                .with_uniform_item_height(px(30.0)),
            files_scrollbar: ScrollbarState::new(),
            expanded_paths: HashSet::new(),
            files_selected_path: None,
            file_tree_visible: true,
            file_tree_width: DEFAULT_FILE_TREE_WIDTH,
            working_tree: Vec::new(),
            filtered_working_tree: None,
            files_filter_generation: 0,
            files_filter_collapsed_paths: HashSet::new(),
            working_trees: QueryCache::new(MAX_CACHED_WORKSPACES),
            file_editors: HashMap::new(),
            editor_scroll_handle: ScrollHandle::new(),
            editor_scrollbar: ScrollbarState::new(),
            file_preview_markdown: RefCell::new(None),
            file_preview_selection: TranscriptSelection::default(),
            file_preview_scroll_handle: ScrollHandle::new(),
            file_preview_scrollbar: ScrollbarState::new(),
            file_search: None,
            pasted_text_views: HashMap::new(),
            pasted_text_plain: HashSet::new(),
            pasted_text_scroll: ScrollHandle::new(),
            pasted_text_scrollbar: ScrollbarState::new(),
            diff_filter,
            diff_list_state,
            diff_scrollbar: ScrollbarState::new(),
            diff_layout_width: Cell::new(0.0),
            diff_hints_known_width: Cell::new(false),
            diff_selection: TranscriptSelection::default(),
            diff_tree_list_state: ListState::new(0, ListAlignment::Top, px(180.0))
                .with_uniform_item_height(px(30.0)),
            diff_tree_scrollbar: ScrollbarState::new(),
            diff_source: ReviewDiffSource::default(),
            diff_snapshot: None,
            diff_loading: false,
            diff_error: None,
            diff_generation: 0,
            diff_selected_file: None,
            review_walk: None,
            diff_reveal_path: None,
            diff_expanded_paths: HashSet::new(),
            diff_tree_rows: RefCell::new(Vec::new()),
            diff_tree_cursor: None,
            terminals: HashMap::new(),
            browsers: HashMap::new(),
            simulators: HashMap::new(),
            agent_data_stores: HashMap::new(),
            browser_download_blocks: HashMap::new(),
        }
    }

    pub(super) fn bind(&mut self, raku: &Entity<Raku>, cx: &mut Context<Self>) {
        self.raku = raku.downgrade();
        self.last_root_snapshot = Some(self.compute_root_snapshot(raku.read(cx), cx));
        cx.observe(raku, |this, raku, cx| {
            let raku = raku.read(cx);
            if raku.panels_sliding() {
                return;
            }
            let snapshot = this.compute_root_snapshot(raku, cx);
            let should_notify = should_notify_from_root_change(
                false,
                raku.right_panel_visible,
                this.active_surface(),
                this.last_root_snapshot.as_ref(),
                &snapshot,
            );
            this.last_root_snapshot = Some(snapshot);
            if should_notify {
                cx.notify();
            }
        })
        .detach();
    }

    fn compute_root_snapshot(&self, raku: &Raku, cx: &App) -> RightPanelRootSnapshot {
        let latest_review_turn = matches!(self.active_surface(), Some(RightPanelSurface::Diff))
            .then(|| raku.latest_review_turn_source())
            .flatten();
        let side_chat_tabs_hash = if self
            .surfaces
            .iter()
            .any(|surface| matches!(surface, RightPanelSurface::SideChat { .. }))
        {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for surface in &self.surfaces {
                if let RightPanelSurface::SideChat { id, .. } = surface {
                    id.hash(&mut hasher);
                    raku.side_chat_title(*id).hash(&mut hasher);
                    raku.is_subagent_session(*id).hash(&mut hasher);
                }
            }
            hasher.finish()
        } else {
            0
        };
        RightPanelRootSnapshot {
            theme_is_dark: Theme::current(cx).is_dark,
            fonts_generation: raku.fonts_generation,
            language: raku.state.language,
            code_font_size_bits: raku.state.code_font_size.to_bits(),
            transcript_font_size: raku.state.transcript_font_size,
            render_math: raku.state.render_math,
            markdown_preview: raku.state.markdown_preview,
            selected_session: raku.state.selected_session,
            has_selected_project: raku.selected_project().is_some(),
            workspace_path_hash: hash_workspace_path(raku.selected_workspace_path()),
            latest_review_turn,
            side_chat_tabs_hash,
            can_side_chat: raku.side_chat_parent_session().is_some(),
            images_revision: raku.remote_images.borrow().right_panel_revision(),
        }
    }

    /// Reads host context from [`Raku`]. Must only be called from `RightPanel`-
    /// initiated callbacks/tasks, never inside methods entered from [`Raku`].
    pub(super) fn host_context(&self, cx: &App) -> Option<RightPanelHostContext> {
        self.raku
            .upgrade()
            .map(|raku| raku.read(cx).right_panel_context())
    }

    pub(super) fn emit_effects(&mut self, effects: RightPanelEffects, cx: &mut Context<Self>) {
        if !effects.is_empty() {
            cx.emit(RightPanelEvent::ApplyEffects(effects));
        }
    }

    pub(super) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.panel_focus.contains_focused(window, cx)
    }

    pub(super) fn take_open_menus(&self) -> Vec<ContextMenuHandle> {
        self.menus
            .borrow()
            .iter()
            .filter(|(id, menu)| is_right_panel_menu_id(id.as_ref()) && menu.is_open())
            .map(|(_, menu)| menu.clone())
            .collect()
    }

    pub(super) fn close_open_menus(&self, window: &mut Window, cx: &mut App) {
        let open = self.take_open_menus();
        for menu in open {
            menu.close(window, cx);
        }
    }

    fn control_focus(&self, key: impl Into<String>, cx: &mut App) -> FocusHandle {
        self.control_focuses
            .borrow_mut()
            .entry(key.into())
            .or_insert_with(|| cx.focus_handle())
            .clone()
    }

    pub(super) fn menu_handle(
        &self,
        id: impl Into<SharedString>,
        cx: &mut App,
    ) -> ContextMenuHandle {
        self.menu_handle_with(id, cx, |_, _, _| {})
    }

    pub(super) fn menu_handle_with(
        &self,
        id: impl Into<SharedString>,
        cx: &mut App,
        extra: impl Fn(bool, &mut Window, &mut App) + 'static,
    ) -> ContextMenuHandle {
        super::transcript_view::shared_menu_handle_with(
            &self.menus,
            &self.composer,
            id.into(),
            cx,
            extra,
        )
    }

    fn window_drag_region(&self, region: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        super::sidebar::bind_window_drag_region(region, cx, |this| &mut this.header_drag_armed)
    }

    pub(super) fn render_resize_handle(
        &self,
        id: &'static str,
        target: PanelResizeTarget,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        super::render::panel_resize_handle(id, target, cx, move |_, event, _, cx| {
            cx.emit(RightPanelEvent::BeginPanelResize {
                target,
                mouse_x: f32::from(event.position.x),
            });
            cx.stop_propagation();
        })
    }

    pub(super) fn render_empty_message(
        &self,
        title: String,
        description: String,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pb(px(32.0))
            .child(
                div()
                    .text_size(sp(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text)
                    .child(title),
            )
            .child(
                div()
                    .mt(px(6.0))
                    .max_w(px(300.0))
                    .text_center()
                    .text_size(sp(SMALL_UI_FONT_SIZE))
                    .line_height(sp(17.0))
                    .text_color(theme.text_tertiary)
                    .child(description),
            )
    }

    pub(super) fn store_session_state(&mut self, session_id: Uuid, visible: bool) {
        let state = self.take_active_state(visible);
        self.session_states.insert(session_id, state);
    }

    pub(super) fn restore_session_state(
        &mut self,
        session_id: Uuid,
        host: &RightPanelHostContext,
        right_panel_visible_out: &mut bool,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let state = RightPanelSessionState::take_or_closed(&mut self.session_states, session_id);
        let restored_visible = state.visible;
        *right_panel_visible_out = restored_visible;
        self.replace_active_state(state);
        self.sync_diff_tree_rows(cx);
        // A read in flight when this session was switched away from had its
        // result dropped, and the flag it left behind would stop the editor
        // ever asking again. Clear it and read afresh, which also picks up
        // edits made while another session was on screen.
        // Leave `preview_epoch` alone: the embedded WebViews survived the
        // switch, and reloading them would throw away scroll and page state.
        // A fresh read bumps it if the file actually changed.
        for editor in self.file_editors.values_mut() {
            editor.reading = false;
        }
        // The find bar pointed into the editors that were just swapped out;
        // its match list means nothing here, and restored editors may carry
        // washes stored mid-search.
        self.reset_file_search_for_session(cx);
        self.reload_clean_file_editors(host, cx);
        if self.active_surface() == Some(&RightPanelSurface::Diff) {
            self.refresh_right_panel_diff(host, cx);
        }
        let mut effects = RightPanelEffects::default();
        if matches!(
            self.active_surface(),
            Some(RightPanelSurface::Files | RightPanelSurface::File(_))
        ) {
            effects.merge(self.refresh_working_tree(host, cx));
        }
        self.ensure_terminals(host.workspace_path.as_deref(), cx);
        self.retain_browsers();
        if restored_visible {
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
        }
        cx.notify();
        effects
    }

    pub(super) fn remove_session_state(&mut self, session_id: Uuid, is_selected: bool) {
        let state = if is_selected {
            let state = self.take_active_state(false);
            self.replace_active_state(RightPanelSessionState::empty(false));
            Some(state)
        } else {
            self.session_states.remove(&session_id)
        };
        if let Some(state) = state {
            for surface in &state.surfaces {
                if let Some(terminal_id) = surface.terminal_id() {
                    self.terminals.remove(&terminal_id);
                }
                if let Some(browser_id) = surface.browser_id() {
                    self.browsers.remove(&browser_id);
                    self.browser_download_blocks.remove(&browser_id);
                }
                if let Some(simulator_id) = surface.simulator_id() {
                    self.simulators.remove(&simulator_id);
                }
            }
            for meta in state.surface_meta.values() {
                if let host_tools::SurfaceOwner::Agent { caller_session_id } = &meta.owner {
                    self.agent_data_stores.remove(caller_session_id);
                }
            }
            for editor in state.file_editors.values() {
                if let Some(browser_id) = editor.webview_id {
                    self.browsers.remove(&browser_id);
                    self.browser_download_blocks.remove(&browser_id);
                }
            }
        }
        self.agent_data_stores.remove(&session_id);
    }

    pub(super) fn remove_side_chat_tabs(
        &mut self,
        id: Uuid,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let is_tab = |surface: &RightPanelSurface| matches!(surface, RightPanelSurface::SideChat { id: tab, .. } if *tab == id);
        let mut effects = RightPanelEffects::default();
        if let Some(position) = self.surfaces.iter().position(is_tab) {
            effects.merge(self.close_surface(position, cx));
        }
        for state in self.session_states.values_mut() {
            while let Some(position) = state.surfaces.iter().position(is_tab) {
                state.surfaces.remove(position);
                state.active_surface = match state.active_surface {
                    _ if state.surfaces.is_empty() => None,
                    Some(active) if active > position => Some(active - 1),
                    Some(active) => Some(active.min(state.surfaces.len() - 1)),
                    None => None,
                };
            }
        }
        effects.merge(self.close_agent_tabs_for_caller(id, cx));
        effects
    }

    fn take_active_state(&mut self, visible: bool) -> RightPanelSessionState {
        RightPanelSessionState {
            visible,
            surfaces: std::mem::take(&mut self.surfaces),
            active_surface: self.active_surface.take(),
            surface_meta: std::mem::take(&mut self.surface_meta),
            tabs_scroll_handle: std::mem::replace(
                &mut self.tabs_scroll_handle,
                ScrollHandle::new(),
            ),
            pending_tab_reveal: self.pending_tab_reveal.take(),
            expanded_paths: std::mem::take(&mut self.expanded_paths),
            files_selected_path: self.files_selected_path.take(),
            file_tree_visible: self.file_tree_visible,
            file_tree_width: self.file_tree_width,
            file_editors: std::mem::take(&mut self.file_editors),
            diff_source: self.diff_source,
            diff_snapshot: self.diff_snapshot.take(),
            diff_selected_file: self.diff_selected_file.take(),
            diff_expanded_paths: std::mem::take(&mut self.diff_expanded_paths),
        }
    }

    fn replace_active_state(&mut self, state: RightPanelSessionState) {
        self.files_filter_generation = self.files_filter_generation.wrapping_add(1);
        self.filtered_working_tree = None;
        self.files_filter_collapsed_paths.clear();
        self.surfaces = state.surfaces;
        self.active_surface = state.active_surface;
        self.surface_meta = state.surface_meta;
        self.tabs_scroll_handle = state.tabs_scroll_handle;
        self.pending_tab_reveal = state.pending_tab_reveal;
        self.expanded_paths = state.expanded_paths;
        self.files_selected_path = state.files_selected_path;
        self.file_tree_visible = state.file_tree_visible;
        self.file_tree_width = state.file_tree_width;
        self.file_editors = state.file_editors;
        self.diff_generation = self.diff_generation.wrapping_add(1);
        self.diff_selection.clear();
        self.review_walk = None;
        self.diff_reveal_path = None;
        self.diff_source = state.diff_source;
        self.diff_snapshot = state.diff_snapshot;
        self.diff_loading = false;
        self.diff_error = None;
        self.diff_selected_file = state.diff_selected_file;
        self.diff_expanded_paths = state.diff_expanded_paths;
        self.diff_tree_cursor = None;
        self.diff_tree_rows.borrow_mut().clear();
        self.files_scrollbar.reset();
        self.diff_tree_scrollbar.reset();
        self.diff_tree_list_state.reset(0);
        let code_font_size = self.diff_code_font_size(None);
        self.reset_diff_list_for_snapshot(code_font_size);
    }

    fn reveal_tab(&mut self, index: usize) {
        self.pending_tab_reveal = Some(index);
        self.tabs_scroll_handle.scroll_to_item(index);
    }

    /// Focus handles for the header's tab strip are keyed by position, so
    /// after a close the handle at an index belongs to whichever tab slid
    /// into that slot — exactly where keyboard focus should land.
    fn tab_focus(&self, index: usize, cx: &mut App) -> FocusHandle {
        self.control_focus(format!("right-panel-tab-{index}"), cx)
    }

    fn tab_close_focus(&self, index: usize, cx: &mut App) -> FocusHandle {
        self.control_focus(format!("close-right-panel-tab-{index}"), cx)
    }

    /// Shared by a tab's click and its enter/space key.
    fn activate_tab(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.surfaces.len() {
            return;
        }
        let was_files_active = self.files_are_active();
        self.active_surface = Some(index);
        self.reveal_tab(index);
        self.request_active_terminal_focus();
        if was_files_active != self.files_are_active() {
            self.emit_effects(
                RightPanelEffects {
                    notify_transcript_pane: true,
                    ..Default::default()
                },
                cx,
            );
        }
        cx.notify();
    }

    /// Moves keyboard focus along the tab strip without activating, the way
    /// arrow keys walk a native tab bar; enter or space then commits.
    fn focus_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.surfaces.len() {
            return;
        }
        self.reveal_tab(index);
        let focus = self.tab_focus(index, cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Closes a tab from the keyboard and keeps focus on the strip, landing
    /// on the tab that took its place (or the new last tab).
    fn close_tab_from_keyboard(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effects = self.close_surface(index, cx);
        self.emit_effects(effects, cx);
        if let Some(last) = self.surfaces.len().checked_sub(1) {
            // `close_surface` queues focus for an active terminal or browser;
            // drop those requests so the next render keeps focus on the strip.
            self.pending_terminal_focus = None;
            self.pending_browser_focus = None;
            self.pending_simulator_focus = None;
            self.focus_tab(index.min(last), window, cx);
        }
    }

    pub(super) fn active_surface(&self) -> Option<&RightPanelSurface> {
        self.active_surface
            .and_then(|index| self.surfaces.get(index))
    }

    pub(super) fn active_surface_index(&self) -> Option<usize> {
        self.active_surface
    }

    pub(super) fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    pub(super) fn files_are_active(&self) -> bool {
        matches!(
            self.active_surface(),
            Some(
                RightPanelSurface::Files
                    | RightPanelSurface::File(_)
                    | RightPanelSurface::AttachmentFile(_)
                    | RightPanelSurface::PastedText { .. }
            )
        )
    }

    pub(super) fn has_open_browser(&self) -> bool {
        self.surfaces
            .iter()
            .any(|surface| surface.browser_id().is_some())
    }

    pub(super) fn has_open_terminal(&self) -> bool {
        self.surfaces
            .iter()
            .any(|surface| surface.terminal_id().is_some())
    }

    pub(super) fn preferred_browser(&self) -> Option<(Uuid, Entity<BrowserView>)> {
        if let Some(id) = self
            .active_surface()
            .and_then(RightPanelSurface::browser_id)
            && let Some(browser) = self.browsers.get(&id)
        {
            return Some((id, browser.clone()));
        }
        self.surfaces.iter().rev().find_map(|surface| {
            let id = surface.browser_id()?;
            Some((id, self.browsers.get(&id)?.clone()))
        })
    }

    pub(super) fn preferred_terminal(&self) -> Option<(Uuid, Entity<TerminalView>)> {
        if let Some(id) = self
            .active_surface()
            .and_then(RightPanelSurface::terminal_id)
            && let Some(terminal) = self.terminals.get(&id)
        {
            return Some((id, terminal.clone()));
        }
        self.surfaces.iter().rev().find_map(|surface| {
            let id = surface.terminal_id()?;
            Some((id, self.terminals.get(&id)?.clone()))
        })
    }

    pub(super) fn open_or_focus_browser(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        match focus_existing_surface_target(&self.surfaces, self.active_surface, |surface| {
            surface.browser_id().is_some()
        }) {
            FocusSurfaceTarget::KeepActive => {
                self.request_active_browser_focus();
                cx.notify();
                RightPanelEffects {
                    visible: Some(true),
                    ..Default::default()
                }
            }
            FocusSurfaceTarget::ActivateTab(index) => {
                self.activate_tab(index, cx);
                self.request_active_browser_focus();
                RightPanelEffects {
                    visible: Some(true),
                    ..Default::default()
                }
            }
            FocusSurfaceTarget::OpenNew => {
                self.open_surface(RightPanelSurface::new_browser(), host, cx)
            }
        }
    }

    pub(super) fn open_or_focus_terminal(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        match focus_existing_surface_target(&self.surfaces, self.active_surface, |surface| {
            surface.terminal_id().is_some()
        }) {
            FocusSurfaceTarget::KeepActive => {
                self.request_active_terminal_focus();
                cx.notify();
                RightPanelEffects {
                    visible: Some(true),
                    ..Default::default()
                }
            }
            FocusSurfaceTarget::ActivateTab(index) => {
                self.activate_tab(index, cx);
                RightPanelEffects {
                    visible: Some(true),
                    ..Default::default()
                }
            }
            FocusSurfaceTarget::OpenNew => {
                self.open_surface(RightPanelSurface::new_terminal(), host, cx)
            }
        }
    }

    pub(super) fn open_or_focus_simulator(
        &mut self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        match focus_existing_surface_target(&self.surfaces, self.active_surface, |surface| {
            surface.simulator_id().is_some()
        }) {
            FocusSurfaceTarget::KeepActive => {
                self.request_active_browser_focus();
                cx.notify();
            }
            FocusSurfaceTarget::ActivateTab(index) => {
                self.activate_tab(index, cx);
                self.request_active_browser_focus();
            }
            FocusSurfaceTarget::OpenNew => {
                return self.open_surface(RightPanelSurface::new_simulator(), host, cx);
            }
        }
        RightPanelEffects {
            visible: Some(true),
            ..Default::default()
        }
    }

    pub(super) fn is_side_chat_active(&self, session_id: Uuid) -> bool {
        matches!(
            self.active_surface(),
            Some(RightPanelSurface::SideChat { id, .. }) if *id == session_id
        )
    }

    pub(super) fn active_side_chat_tab_index(&self, session_id: Uuid) -> Option<usize> {
        let index = self.active_surface?;
        matches!(
            self.surfaces.get(index),
            Some(RightPanelSurface::SideChat { id, .. }) if *id == session_id
        )
        .then_some(index)
    }

    pub(super) fn is_background_work_active(&self) -> bool {
        matches!(
            self.active_surface(),
            Some(RightPanelSurface::BackgroundWork { .. })
        )
    }

    pub(super) fn has_active_files_filter(&self, cx: &App) -> bool {
        !self.files_filter.read(cx).content().trim().is_empty()
    }

    pub(super) fn file_tree_width(&self) -> f32 {
        self.file_tree_width
    }

    pub(super) fn set_file_tree_width(&mut self, width: f32) {
        self.file_tree_width = width;
    }

    pub(super) fn request_active_terminal_focus(&mut self) {
        self.pending_terminal_focus = self
            .active_surface()
            .and_then(RightPanelSurface::terminal_id);
    }

    pub(super) fn clear_pending_focus(&mut self) {
        self.pending_terminal_focus = None;
        self.pending_browser_focus = None;
        self.pending_simulator_focus = None;
    }

    pub(super) fn request_active_browser_focus(&mut self) {
        self.pending_browser_focus = self
            .active_surface()
            .and_then(RightPanelSurface::browser_id);
        self.pending_simulator_focus = self
            .active_surface()
            .and_then(RightPanelSurface::simulator_id);
    }

    /// The file the active editor surface is showing, whether via a File tab
    /// or the Files browser's selection — regardless of whether the panel is
    /// currently visible, which is a per-caller decision: save works on a
    /// hidden panel, find does not.
    pub(super) fn visible_file_path(&self) -> Option<String> {
        match self.active_surface() {
            Some(RightPanelSurface::Files) => self.files_selected_path.clone(),
            Some(RightPanelSurface::File(path)) => Some(path.clone()),
            Some(RightPanelSurface::AttachmentFile(attachment)) => Some(attachment.editor_path()),
            _ => None,
        }
    }

    pub(super) fn diff_selected_text(&self, right_panel_visible: bool) -> Option<String> {
        (right_panel_visible && matches!(self.active_surface(), Some(RightPanelSurface::Diff)))
            .then(|| self.diff_selection.selection.borrow().selected_text())
            .flatten()
    }

    /// Text selected in the active file's rendered markdown preview.
    ///
    /// The preview's selection registry is only reset while the preview
    /// paints, so a hidden tab keeps its last selection. Gate on the surface
    /// actually on screen instead of copying text the reader cannot see.
    pub(super) fn markdown_preview_selected_text(
        &self,
        right_panel_visible: bool,
        markdown_preview: bool,
    ) -> Option<String> {
        let selection = self.file_preview_selection.selection.borrow();
        if let Some(text) = editor::selected_pasted_text_preview_text(
            right_panel_visible,
            self.active_surface(),
            |id| self.pasted_text_plain.contains(&id),
            &selection,
        ) {
            return Some(text);
        }
        editor::selected_markdown_preview_text(
            right_panel_visible,
            markdown_preview,
            self.active_surface(),
            self.files_selected_path.as_deref(),
            &selection,
            |editor_path| {
                self.file_editors
                    .get(editor_path)
                    .is_some_and(|editor| editor.reading && editor.attachment.is_some())
            },
        )
    }

    fn look_up_file_at(
        &self,
        display_path: &str,
        editor_path: &str,
        attachment: bool,
        markdown_preview: bool,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        let editor = self.file_editors.get(editor_path)?;
        if editor.reading {
            return None;
        }
        let is_markdown = editor::file_highlighter_language(display_path) == "markdown";
        let is_image = !attachment && is_image_file(display_path);
        let is_pdf = super::artifacts::is_pdf_file(display_path);
        let is_html = super::artifacts::is_html_file(display_path);
        let is_tabular = super::artifacts::is_tabular_file(display_path);
        let preview = if is_pdf {
            true
        } else if is_image || is_html || is_tabular {
            editor.preview
        } else {
            is_markdown && markdown_preview
        };
        if preview {
            if is_pdf || is_html || is_image {
                return None;
            }
            if is_tabular {
                return editor
                    .csv_view
                    .as_ref()
                    .and_then(|view| view.filter.read(cx).look_up_request_at(position))
                    .map(|(req, _)| req);
            }
            return md::render::look_up_at(&self.file_preview_selection, position)
                .map(|(req, _)| req);
        }
        self.file_search_look_up_at(editor.writable, position, cx)
            .or_else(|| {
                editor
                    .state
                    .read(cx)
                    .look_up_request_at(position)
                    .map(|(req, _)| req)
            })
    }

    fn look_up_file_selection(
        &self,
        display_path: &str,
        editor_path: &str,
        attachment: bool,
        markdown_preview: bool,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        let editor = self.file_editors.get(editor_path)?;
        if editor.reading {
            return None;
        }
        let is_markdown = editor::file_highlighter_language(display_path) == "markdown";
        let is_image = !attachment && is_image_file(display_path);
        let is_pdf = super::artifacts::is_pdf_file(display_path);
        let is_html = super::artifacts::is_html_file(display_path);
        let is_tabular = super::artifacts::is_tabular_file(display_path);
        let preview = if is_pdf {
            true
        } else if is_image || is_html || is_tabular {
            editor.preview
        } else {
            is_markdown && markdown_preview
        };
        if preview {
            if is_pdf || is_html || is_image {
                return None;
            }
            if is_tabular {
                return editor.csv_view.as_ref().and_then(|view| {
                    crate::app::components::look_up_text_inputs_selection(
                        &[&view.filter],
                        window,
                        cx,
                    )
                });
            }
            return md::render::look_up_selection(&self.file_preview_selection).map(|(req, _)| req);
        }
        self.file_search_look_up_selection(editor.writable, window, cx)
            .or_else(|| {
                crate::app::components::look_up_text_inputs_selection(&[&editor.state], window, cx)
            })
    }

    pub(super) fn look_up_at(
        &self,
        position: Point<Pixels>,
        markdown_preview: bool,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        match self.active_surface()? {
            RightPanelSurface::Diff => {
                crate::app::components::look_up_text_inputs_at(&[&self.diff_filter], position, cx)
                    .or_else(|| {
                        md::render::look_up_at(&self.diff_selection, position).map(|(req, _)| req)
                    })
            }
            RightPanelSurface::Files => {
                crate::app::components::look_up_text_inputs_at(&[&self.files_filter], position, cx)
                    .or_else(|| {
                        let path = self.files_selected_path.as_deref()?;
                        self.look_up_file_at(path, path, false, markdown_preview, position, cx)
                    })
            }
            RightPanelSurface::File(path) => {
                self.look_up_file_at(path, path, false, markdown_preview, position, cx)
            }
            RightPanelSurface::AttachmentFile(attachment) => self.look_up_file_at(
                &attachment.name,
                &attachment.editor_path(),
                true,
                markdown_preview,
                position,
                cx,
            ),
            RightPanelSurface::PastedText { id, .. } => {
                if self.pasted_text_plain.contains(id) {
                    self.pasted_text_views
                        .get(id)
                        .and_then(|input| input.read(cx).look_up_request_at(position))
                        .map(|(req, _)| req)
                } else {
                    md::render::look_up_at(&self.file_preview_selection, position)
                        .map(|(req, _)| req)
                }
            }
            RightPanelSurface::Browser(_)
            | RightPanelSurface::Terminal(_)
            | RightPanelSurface::Simulator(_)
            | RightPanelSurface::BackgroundWork { .. }
            | RightPanelSurface::Context
            | RightPanelSurface::SideChat { .. } => None,
        }
    }

    pub(super) fn look_up_selection(
        &self,
        markdown_preview: bool,
        window: &Window,
        cx: &App,
    ) -> Option<crate::platform::LookUpRequest> {
        match self.active_surface()? {
            RightPanelSurface::Diff => crate::app::components::look_up_text_inputs_selection(
                &[&self.diff_filter],
                window,
                cx,
            )
            .or_else(|| md::render::look_up_selection(&self.diff_selection).map(|(req, _)| req)),
            RightPanelSurface::Files => crate::app::components::look_up_text_inputs_selection(
                &[&self.files_filter],
                window,
                cx,
            )
            .or_else(|| {
                let path = self.files_selected_path.as_deref()?;
                self.look_up_file_selection(path, path, false, markdown_preview, window, cx)
            }),
            RightPanelSurface::File(path) => {
                self.look_up_file_selection(path, path, false, markdown_preview, window, cx)
            }
            RightPanelSurface::AttachmentFile(attachment) => self.look_up_file_selection(
                &attachment.name,
                &attachment.editor_path(),
                true,
                markdown_preview,
                window,
                cx,
            ),
            RightPanelSurface::PastedText { id, .. } => {
                if self.pasted_text_plain.contains(id) {
                    self.pasted_text_views.get(id).and_then(|input| {
                        crate::app::components::look_up_text_inputs_selection(&[input], window, cx)
                    })
                } else {
                    md::render::look_up_selection(&self.file_preview_selection).map(|(req, _)| req)
                }
            }
            RightPanelSurface::Browser(_)
            | RightPanelSurface::Terminal(_)
            | RightPanelSurface::Simulator(_)
            | RightPanelSurface::BackgroundWork { .. }
            | RightPanelSurface::Context
            | RightPanelSurface::SideChat { .. } => None,
        }
    }

    pub(super) fn file_is_dirty(&self, relative_path: &str) -> bool {
        self.file_editors
            .get(relative_path)
            .is_some_and(|editor| editor.dirty)
    }

    fn surface_is_dirty(&self, surface: &RightPanelSurface) -> bool {
        match surface {
            RightPanelSurface::Files => self
                .files_selected_path
                .as_deref()
                .is_some_and(|path| self.file_is_dirty(path)),
            RightPanelSurface::File(path) => self.file_is_dirty(path),
            _ => false,
        }
    }

    pub(super) fn merge_initial_file_editor_width(&self, effects: &mut RightPanelEffects) {
        if !self
            .file_editors
            .values()
            .any(|editor| editor.attachment.is_none())
        {
            effects.widen_for_file_editor = Some(self.file_tree_width.to_bits());
        }
    }

    pub(super) fn open_surface(
        &mut self,
        surface: RightPanelSurface,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        let was_files_active = self.files_are_active();
        let reusable_index = reusable_surface_index(&self.surfaces, &surface);
        if matches!(
            &surface,
            RightPanelSurface::Files | RightPanelSurface::File(_)
        ) {
            self.merge_initial_file_editor_width(&mut effects);
        }
        if surface == RightPanelSurface::Diff {
            if reusable_index.is_none() {
                effects.widen_for_review = true;
            }
            self.refresh_right_panel_diff(host, cx);
        }
        if matches!(
            surface,
            RightPanelSurface::Files | RightPanelSurface::File(_)
        ) {
            effects.merge(self.refresh_working_tree(host, cx));
        }
        if let Some(terminal_id) = surface.terminal_id() {
            self.ensure_terminal(terminal_id, host.workspace_path.as_deref(), cx);
        }
        if let Some((id, _)) = surface.shareable() {
            self.surface_meta
                .entry(id)
                .or_insert_with(host_tools::SurfaceMetadata::user);
            effects.surfaces_changed = true;
        }
        // Browser and simulator views are created on the surface's first render, which has
        // the `Window` their native view must attach to.
        let index = match reusable_index {
            Some(index) => index,
            None => {
                self.surfaces.push(surface);
                self.surfaces.len() - 1
            }
        };
        self.active_surface = Some(index);
        self.reveal_tab(index);
        self.request_active_terminal_focus();
        self.request_active_browser_focus();
        effects.visible = Some(true);
        if was_files_active != self.files_are_active() {
            effects.notify_transcript_pane = true;
        }
        cx.notify();
        effects
    }

    pub(super) fn release_unreferenced_file_webview(&mut self, editor_path: &str) {
        let still_open = self.surfaces.iter().any(|surface| match surface {
            RightPanelSurface::Files => self.files_selected_path.as_deref() == Some(editor_path),
            RightPanelSurface::File(path) => path == editor_path,
            RightPanelSurface::AttachmentFile(attachment) => {
                attachment.editor_path() == editor_path
            }
            _ => false,
        });
        if !still_open && let Some(editor) = self.file_editors.get_mut(editor_path) {
            if let Some(webview_id) = editor.webview_id.take() {
                self.browsers.remove(&webview_id);
            }
            editor.webview_loaded_epoch = 0;
        }
    }

    pub(super) fn close_surface(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        if index >= self.surfaces.len() {
            return effects;
        }
        let was_files_active = self.files_are_active();
        let closed = self.surfaces.remove(index);
        if closed == RightPanelSurface::Diff {
            self.review_walk = None;
        }
        if let Some(terminal_id) = closed.terminal_id() {
            self.terminals.remove(&terminal_id);
            self.surface_meta.remove(&terminal_id);
            effects.surfaces_changed = true;
            effects.closed_surfaces.push(terminal_id);
        }
        if let Some(browser_id) = closed.browser_id() {
            self.browsers.remove(&browser_id);
            self.surface_meta.remove(&browser_id);
            self.browser_download_blocks.remove(&browser_id);
            effects.surfaces_changed = true;
            effects.closed_surfaces.push(browser_id);
        }
        if let Some(simulator_id) = closed.simulator_id() {
            self.simulators.remove(&simulator_id);
            self.surface_meta.remove(&simulator_id);
            effects.surfaces_changed = true;
            effects.closed_surfaces.push(simulator_id);
        }
        if let RightPanelSurface::PastedText { id, .. } = &closed {
            self.pasted_text_views.remove(id);
            self.pasted_text_plain.remove(id);
        }
        if let Some(editor_path) = closed.take_editor_path_on_close(&mut self.files_selected_path) {
            self.release_unreferenced_file_webview(&editor_path);
        }
        self.active_surface = if self.surfaces.is_empty() {
            None
        } else {
            Some(match self.active_surface {
                Some(active) if active > index => active - 1,
                Some(active) if active == index => index.saturating_sub(1),
                Some(active) => active.min(self.surfaces.len() - 1),
                None => 0,
            })
        };
        if let Some(active) = self.active_surface {
            self.reveal_tab(active);
            self.request_active_terminal_focus();
            self.request_active_browser_focus();
        } else {
            self.pending_tab_reveal = None;
            self.pending_terminal_focus = None;
            self.pending_browser_focus = None;
            self.pending_simulator_focus = None;
            effects.visible = Some(false);
        }
        if was_files_active != self.files_are_active() {
            effects.notify_transcript_pane = true;
        }
        cx.notify();
        effects
    }

    /// Closes a tab on an agent's behalf. The user may be typing elsewhere, so
    /// the tab that takes its place does not ask for the keyboard.
    fn close_surface_for_agent(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let focus = (
            self.pending_terminal_focus,
            self.pending_browser_focus,
            self.pending_simulator_focus,
        );
        let effects = self.close_surface(index, cx);
        (
            self.pending_terminal_focus,
            self.pending_browser_focus,
            self.pending_simulator_focus,
        ) = focus;
        effects
    }

    fn subscribe_browser_view(
        &mut self,
        browser_id: Uuid,
        browser: &Entity<crate::browser::BrowserView>,
        cx: &mut Context<Self>,
    ) {
        // Tab titles and toolbar state live on the browser entity; the panel
        // chrome re-renders when they move.
        cx.observe(browser, |_, _, cx| cx.notify()).detach();
        cx.subscribe(
            browser,
            move |this, _, event: &crate::browser::BrowserEvent, cx| match event {
                crate::browser::BrowserEvent::SendPickedElement(element) => {
                    cx.emit(RightPanelEvent::StagePickedElement {
                        browser_id,
                        element: element.clone(),
                    });
                }
                crate::browser::BrowserEvent::SendConsoleErrors {
                    url,
                    title,
                    entries,
                } => {
                    cx.emit(RightPanelEvent::StageConsoleErrors {
                        browser_id,
                        url: url.clone(),
                        title: title.clone(),
                        entries: entries.clone(),
                    });
                }
                crate::browser::BrowserEvent::NavigationOriginChanged { url } => {
                    this.suspend_browser_grants_on_origin_change(browser_id, url.as_deref(), cx);
                    cx.emit(RightPanelEvent::BrowserOriginChanged {
                        browser_id,
                        url: url.clone(),
                    });
                }
                crate::browser::BrowserEvent::NavigationCommitted {
                    url,
                    document_generation,
                } => {
                    cx.emit(RightPanelEvent::BrowserCommitted {
                        browser_id,
                        url: url.clone(),
                        document_generation: *document_generation,
                    });
                }
                crate::browser::BrowserEvent::NavigationBlocked { .. } => {}
            },
        )
        .detach();
    }

    fn sync_browser_download_policy(&self, surface_id: Uuid) {
        let Some(flag) = self.browser_download_blocks.get(&surface_id) else {
            return;
        };
        let meta = self.surface_meta.get(&surface_id).or_else(|| {
            self.session_states
                .values()
                .find_map(|s| s.surface_meta.get(&surface_id))
        });
        let now = std::time::Instant::now();
        let blocked = meta.is_some_and(|meta| match &meta.owner {
            host_tools::SurfaceOwner::Agent { .. } => true,
            host_tools::SurfaceOwner::User { grants, .. } => grants.values().any(|record| {
                record.grant == host_tools::AttachGrant::Control
                    && !record.expires_at.is_some_and(|exp| now >= exp)
            }),
        });
        flag.store(blocked, Ordering::Release);
    }

    pub(super) fn open_agent_browser_tab(
        &mut self,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
        caller_session_id: Uuid,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Uuid, Entity<crate::browser::BrowserView>, RightPanelEffects) {
        let browser_id = Uuid::new_v4();
        let store = self
            .agent_data_stores
            .get(&caller_session_id)
            .cloned()
            .or_else(|| {
                let created = crate::browser::new_ephemeral_data_store()?;
                self.agent_data_stores
                    .insert(caller_session_id, created.clone());
                Some(created)
            });
        let browser = cx.new(|cx| crate::browser::BrowserView::new_agent(window, store, cx));
        self.subscribe_browser_view(browser_id, &browser, cx);
        self.browsers.insert(browser_id, browser.clone());

        let effects = self.insert_agent_tab(
            RightPanelSurface::Browser(browser_id),
            browser_id,
            selected_session,
            surface_session_id,
            caller_session_id,
            reveal,
        );
        cx.notify();
        (browser_id, browser, effects)
    }

    fn insert_agent_tab(
        &mut self,
        surface: RightPanelSurface,
        id: Uuid,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
        caller_session_id: Uuid,
        reveal: bool,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects {
            surfaces_changed: true,
            ..Default::default()
        };
        let meta = host_tools::SurfaceMetadata::agent(caller_session_id);
        if selected_session == Some(surface_session_id) {
            let was_files_active = self.files_are_active();
            let index = self.surfaces.len();
            self.surfaces.push(surface);
            self.surface_meta.insert(id, meta);
            if reveal {
                self.active_surface = Some(index);
                self.reveal_tab(index);
                effects.visible = Some(true);
            }
            if was_files_active != self.files_are_active() {
                effects.notify_transcript_pane = true;
            }
        } else {
            let state = self
                .session_states
                .entry(surface_session_id)
                .or_insert_with(|| RightPanelSessionState::empty(false));
            let index = state.surfaces.len();
            state.surfaces.push(surface);
            state.surface_meta.insert(id, meta);
            if reveal {
                state.active_surface = Some(index);
                state.visible = true;
                state.pending_tab_reveal = Some(index);
            }
        }
        effects
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_agent_simulator_tab(
        &mut self,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
        caller_session_id: Uuid,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Uuid, Entity<SimulatorView>, RightPanelEffects) {
        let id = Uuid::new_v4();
        let simulator = cx.new(|cx| SimulatorView::new_agent(window, cx));
        self.subscribe_simulator_view(id, &simulator, cx);
        self.simulators.insert(id, simulator.clone());
        let effects = self.insert_agent_tab(
            RightPanelSurface::Simulator(id),
            id,
            selected_session,
            surface_session_id,
            caller_session_id,
            reveal,
        );
        cx.notify();
        (id, simulator, effects)
    }

    fn subscribe_simulator_view(
        &mut self,
        simulator_id: Uuid,
        simulator: &Entity<SimulatorView>,
        cx: &mut Context<Self>,
    ) {
        cx.observe(simulator, |_, _, cx| cx.notify()).detach();
        cx.subscribe(simulator, move |this, simulator, event, cx| match event {
            crate::simulator::SimulatorEvent::DeviceChanged => {
                let udid = simulator.read(cx).udid().map(str::to_owned);
                this.suspend_grants_on_target_change(simulator_id, udid.as_deref(), cx);
                cx.emit(RightPanelEvent::SimulatorDeviceChanged { simulator_id, udid });
            }
            crate::simulator::SimulatorEvent::SendScreenshot { filename, png } => {
                cx.emit(RightPanelEvent::StageSimulatorScreenshot {
                    simulator_id,
                    filename: filename.clone(),
                    png: png.clone(),
                });
            }
        })
        .detach();
    }

    /// Whether a tab that `caller` does not own shows this device.
    pub(super) fn others_show_device(&self, caller: Uuid, udid: &str, cx: &App) -> bool {
        self.simulators
            .iter()
            .filter(|(_, simulator)| simulator.read(cx).udid() == Some(udid))
            .any(|(id, _)| {
                let meta = self.surface_meta.get(id).or_else(|| {
                    self.session_states
                        .values()
                        .find_map(|state| state.surface_meta.get(id))
                });
                !meta.is_some_and(|meta| meta.is_owned_by(caller))
            })
    }

    fn ensure_simulator(
        &mut self,
        simulator_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<SimulatorView> {
        if let Some(simulator) = self.simulators.get(&simulator_id) {
            return simulator.clone();
        }
        let simulator = cx.new(|cx| SimulatorView::new(window, cx));
        self.subscribe_simulator_view(simulator_id, &simulator, cx);
        self.simulators.insert(simulator_id, simulator.clone());
        simulator
    }

    /// Shows the active tab's simulator and hides every other one. Hidden
    /// simulators stop streaming.
    pub(super) fn sync_simulators(
        &mut self,
        right_panel_visible: bool,
        sliding: bool,
        overlay_open: bool,
        cx: &mut Context<Self>,
    ) {
        // Like a webview, the picture ignores the panel's clip mid-slide.
        let active = self
            .active_surface()
            .and_then(RightPanelSurface::simulator_id)
            .filter(|_| right_panel_visible && !sliding);
        for (id, simulator) in &self.simulators {
            simulator.update(cx, |view, _| {
                view.sync_native_state(active == Some(*id), overlay_open);
            });
        }
    }

    /// Closes a browser or simulator tab in any session.
    pub(super) fn close_tab_by_id(
        &mut self,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
        id: Uuid,
        cx: &mut Context<Self>,
    ) -> Option<RightPanelEffects> {
        if selected_session == Some(surface_session_id) {
            let pos = self
                .surfaces
                .iter()
                .position(|s| s.closable_id() == Some(id))?;
            return Some(self.close_surface_for_agent(pos, cx));
        }
        let state = self.session_states.get_mut(&surface_session_id)?;
        let pos = state
            .surfaces
            .iter()
            .position(|s| s.closable_id() == Some(id))?;
        state.remove_surface(pos);
        self.browsers.remove(&id);
        self.browser_download_blocks.remove(&id);
        self.simulators.remove(&id);
        cx.notify();
        Some(RightPanelEffects {
            surfaces_changed: true,
            closed_surfaces: vec![id],
            ..Default::default()
        })
    }

    pub(super) fn close_agent_tabs_for_caller(
        &mut self,
        caller_session_id: Uuid,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        for (id, _) in agent_tabs(&self.surfaces, &self.surface_meta, caller_session_id) {
            if let Some(pos) = self
                .surfaces
                .iter()
                .position(|s| s.closable_id() == Some(id))
            {
                effects.merge(self.close_surface_for_agent(pos, cx));
            }
        }
        for state in self.session_states.values_mut() {
            for (id, _) in agent_tabs(&state.surfaces, &state.surface_meta, caller_session_id) {
                if let Some(pos) = state
                    .surfaces
                    .iter()
                    .position(|s| s.closable_id() == Some(id))
                {
                    state.remove_surface(pos);
                    self.browsers.remove(&id);
                    self.browser_download_blocks.remove(&id);
                    self.simulators.remove(&id);
                    effects.surfaces_changed = true;
                    effects.closed_surfaces.push(id);
                }
            }
        }
        self.agent_data_stores.remove(&caller_session_id);
        if effects.surfaces_changed {
            cx.notify();
        }
        effects
    }

    fn ensure_browser_view_with(
        &mut self,
        browser_id: Uuid,
        embedded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        if let Some(browser) = self.browsers.get(&browser_id) {
            return browser.clone();
        }
        let browser = cx.new(|cx| {
            if embedded {
                crate::browser::BrowserView::new_embedded(window, cx)
            } else {
                crate::browser::BrowserView::new(window, cx)
            }
        });
        if !embedded {
            self.subscribe_browser_view(browser_id, &browser, cx);
            let dl_flag = self
                .browser_download_blocks
                .entry(browser_id)
                .or_insert_with(|| Arc::new(AtomicBool::new(false)))
                .clone();
            self.sync_browser_download_policy(browser_id);
            browser.update(cx, |view, _| {
                view.set_navigation_policies(
                    None,
                    None,
                    Some(Rc::new(move || dl_flag.load(Ordering::Acquire))),
                );
            });
        } else {
            cx.observe(&browser, |_, _, cx| cx.notify()).detach();
        }
        self.browsers.insert(browser_id, browser.clone());
        browser
    }

    fn ensure_browser(
        &mut self,
        browser_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        self.ensure_browser_view_with(browser_id, false, window, cx)
    }

    pub(super) fn ensure_embedded_browser(
        &mut self,
        browser_id: Uuid,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::browser::BrowserView> {
        self.ensure_browser_view_with(browser_id, true, window, cx)
    }

    /// Drop browser and simulator views whose tab or file editor no longer exists in any session.
    pub(super) fn retain_browsers(&mut self) {
        let retained_browser_ids = self
            .surfaces
            .iter()
            .filter_map(RightPanelSurface::browser_id)
            .chain(
                self.file_editors
                    .values()
                    .filter_map(|editor| editor.webview_id),
            )
            .chain(self.session_states.values().flat_map(|state| {
                state
                    .surfaces
                    .iter()
                    .filter_map(RightPanelSurface::browser_id)
                    .chain(
                        state
                            .file_editors
                            .values()
                            .filter_map(|editor| editor.webview_id),
                    )
            }))
            .collect::<HashSet<_>>();
        self.browsers
            .retain(|browser_id, _| retained_browser_ids.contains(browser_id));
        let retained_simulator_ids = self
            .surfaces
            .iter()
            .chain(
                self.session_states
                    .values()
                    .flat_map(|state| &state.surfaces),
            )
            .filter_map(RightPanelSurface::simulator_id)
            .collect::<HashSet<_>>();
        self.simulators
            .retain(|id, _| retained_simulator_ids.contains(id));
    }

    fn active_file_webview_id(&self, display_path: &str, editor_path: &str) -> Option<Uuid> {
        let editor = self.file_editors.get(editor_path)?;
        if editor.source_unavailable {
            return None;
        }
        editor::file_webview_id_if_active(
            display_path,
            editor.preview,
            editor.reading,
            editor.webview_loaded_epoch,
            matches!(editor.pdf_path, Some(Ok(_))),
            editor.webview_id,
        )
    }

    /// The native WebView that belongs on screen right now, across Browser tabs,
    /// HTML artifact previews, and PDF previews.
    pub(super) fn active_webview_id(
        &self,
        right_panel_visible: bool,
        sliding: bool,
    ) -> Option<Uuid> {
        editor::active_webview_id_for_state(
            right_panel_visible,
            sliding,
            self.active_surface(),
            self.files_selected_path.as_deref(),
            |display_path, editor_path| self.active_file_webview_id(display_path, editor_path),
        )
    }

    pub(super) fn has_browsers(&self) -> bool {
        !self.browsers.is_empty()
    }

    pub(super) fn has_simulators(&self) -> bool {
        !self.simulators.is_empty()
    }

    pub(super) fn any_native_view_overlay_open(&self, cx: &App) -> bool {
        self.browsers
            .values()
            .any(|browser| browser.read(cx).overlay_open(cx))
            || self
                .simulators
                .values()
                .any(|simulator| simulator.read(cx).overlay_open())
    }

    pub(super) fn sync_browser_webviews(
        &mut self,
        right_panel_visible: bool,
        sliding: bool,
        overlay_open: bool,
        cx: &mut Context<Self>,
    ) {
        if self.browsers.is_empty() {
            return;
        }
        // A webview composites above the GPUI scene, so the panel's clip does
        // not apply to it: shown mid-slide it would hang over the transcript
        // at full width. Keep it down until the panel has finished moving.
        let active_browser = self.active_webview_id(right_panel_visible, sliding);
        for (browser_id, browser) in &self.browsers {
            let surface_visible = active_browser == Some(*browser_id);
            browser.update(cx, |view, cx| {
                view.sync_native_state(surface_visible, overlay_open, cx);
            });
        }
    }

    fn subscribe_terminal_view(
        &mut self,
        terminal_id: Uuid,
        terminal: &Entity<TerminalView>,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe(
            terminal,
            move |_, _, event: &crate::terminal::TerminalBridgeEvent, cx| match event {
                crate::terminal::TerminalBridgeEvent::SendSelectionToAgent {
                    cwd,
                    selected_text,
                } => {
                    cx.emit(RightPanelEvent::StageTerminalSelection {
                        terminal_id,
                        cwd: cwd.clone(),
                        selected_text: selected_text.clone(),
                    });
                }
                crate::terminal::TerminalBridgeEvent::AttachFailedCommand {
                    cwd,
                    exit_code,
                    output,
                } => {
                    cx.emit(RightPanelEvent::StageFailedCommand {
                        terminal_id,
                        cwd: cwd.clone(),
                        exit_code: *exit_code,
                        output: output.clone(),
                    });
                }
            },
        )
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_agent_terminal_tab(
        &mut self,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
        caller_session_id: Uuid,
        workspace_directory: PathBuf,
        initial_cwd: PathBuf,
        title: Option<String>,
        reveal: bool,
        cx: &mut Context<Self>,
    ) -> (Uuid, Entity<TerminalView>, RightPanelEffects) {
        let terminal_id = Uuid::new_v4();
        let terminal = cx.new(|cx| {
            let mut view = TerminalView::new_in_workspace(workspace_directory, initial_cwd, cx);
            if let Some(title) = title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                view.set_custom_title(title.to_owned(), cx);
            }
            view
        });
        self.subscribe_terminal_view(terminal_id, &terminal, cx);
        self.terminals.insert(terminal_id, terminal.clone());

        let mut effects = RightPanelEffects {
            surfaces_changed: true,
            ..Default::default()
        };
        let meta = host_tools::SurfaceMetadata::agent(caller_session_id);
        if selected_session == Some(surface_session_id) {
            let was_files_active = self.files_are_active();
            let index = self.surfaces.len();
            self.surfaces.push(RightPanelSurface::Terminal(terminal_id));
            self.surface_meta.insert(terminal_id, meta);
            if reveal {
                self.active_surface = Some(index);
                self.reveal_tab(index);
                effects.visible = Some(true);
            }
            if was_files_active != self.files_are_active() {
                effects.notify_transcript_pane = true;
            }
        } else {
            let state = self
                .session_states
                .entry(surface_session_id)
                .or_insert_with(|| RightPanelSessionState::empty(false));
            let index = state.surfaces.len();
            state
                .surfaces
                .push(RightPanelSurface::Terminal(terminal_id));
            state.surface_meta.insert(terminal_id, meta);
            if reveal {
                state.active_surface = Some(index);
                state.visible = true;
                state.pending_tab_reveal = Some(index);
            }
        }
        cx.notify();
        (terminal_id, terminal, effects)
    }

    pub(super) fn close_terminal_tab_by_id(
        &mut self,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
        terminal_id: Uuid,
        cx: &mut Context<Self>,
    ) -> Option<RightPanelEffects> {
        if selected_session == Some(surface_session_id) {
            let pos = self
                .surfaces
                .iter()
                .position(|s| s.terminal_id() == Some(terminal_id))?;
            return Some(self.close_surface_for_agent(pos, cx));
        }
        let state = self.session_states.get_mut(&surface_session_id)?;
        let pos = state
            .surfaces
            .iter()
            .position(|s| s.terminal_id() == Some(terminal_id))?;
        state.remove_surface(pos);
        self.terminals.remove(&terminal_id);
        cx.notify();
        Some(RightPanelEffects {
            surfaces_changed: true,
            closed_surfaces: vec![terminal_id],
            ..Default::default()
        })
    }

    /// The tabs a scheduled run of `task` has open, oldest first.
    pub(super) fn run_tabs(
        &self,
        selected_session: Option<Uuid>,
        task: Uuid,
        run_id: Uuid,
    ) -> Vec<(Uuid, host_tools::PanelSurfaceKind)> {
        if selected_session == Some(task) {
            agent_tabs(&self.surfaces, &self.surface_meta, run_id)
        } else {
            self.session_states
                .get(&task)
                .map(|state| agent_tabs(&state.surfaces, &state.surface_meta, run_id))
                .unwrap_or_default()
        }
    }

    /// Closes the tabs a scheduled run opened, terminals included.
    pub(super) fn close_run_tabs(
        &mut self,
        selected_session: Option<Uuid>,
        task: Uuid,
        run_id: Uuid,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = self.close_agent_tabs_for_caller(run_id, cx);
        for (id, kind) in self.run_tabs(selected_session, task, run_id) {
            if kind == host_tools::PanelSurfaceKind::Terminal
                && let Some(closed) = self.close_terminal_tab_by_id(selected_session, task, id, cx)
            {
                effects.merge(closed);
            }
        }
        effects
    }

    pub(super) fn detach_agent_terminals_for_caller(
        &mut self,
        caller_session_id: Uuid,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        if detach_agent_terminals_in(&self.surfaces, &mut self.surface_meta, caller_session_id) {
            effects.surfaces_changed = true;
        }
        for state in self.session_states.values_mut() {
            if detach_agent_terminals_in(
                &state.surfaces,
                &mut state.surface_meta,
                caller_session_id,
            ) {
                effects.surfaces_changed = true;
            }
        }
        if effects.surfaces_changed {
            cx.notify();
        }
        effects
    }

    fn ensure_terminal(
        &mut self,
        terminal_id: Uuid,
        working_directory: Option<&Path>,
        cx: &mut Context<Self>,
    ) {
        let Some(working_directory) = working_directory.map(Path::to_path_buf) else {
            self.terminals.remove(&terminal_id);
            return;
        };
        let matches_project = self
            .terminals
            .get(&terminal_id)
            .is_some_and(|terminal| terminal.read(cx).working_directory() == working_directory);
        if !matches_project {
            let terminal = cx.new(|cx| TerminalView::new(working_directory.clone(), cx));
            self.subscribe_terminal_view(terminal_id, &terminal, cx);
            self.terminals.insert(terminal_id, terminal);
        }
    }

    /// Whether a session's file tabs hold edits that are not on disk yet.
    pub(in crate::app) fn has_unsaved_files(&self, session_id: Uuid, selected: bool) -> bool {
        let editors = if selected {
            Some(&self.file_editors)
        } else {
            self.session_states
                .get(&session_id)
                .map(|state| &state.file_editors)
        };
        editors.is_some_and(|editors| editors.values().any(|editor| editor.dirty))
    }

    pub(super) fn ensure_terminals(
        &mut self,
        working_directory: Option<&Path>,
        cx: &mut Context<Self>,
    ) {
        let active_terminal_ids = self
            .surfaces
            .iter()
            .filter_map(RightPanelSurface::terminal_id)
            .collect::<Vec<_>>();
        let retained_terminal_ids = active_terminal_ids
            .iter()
            .copied()
            .chain(self.session_states.values().flat_map(|state| {
                state
                    .surfaces
                    .iter()
                    .filter_map(RightPanelSurface::terminal_id)
            }))
            .collect::<HashSet<_>>();
        self.terminals
            .retain(|terminal_id, _| retained_terminal_ids.contains(terminal_id));
        for terminal_id in active_terminal_ids {
            self.ensure_terminal(terminal_id, working_directory, cx);
        }
    }

    pub(super) fn panel_surfaces_for(
        &self,
        selected_session: Option<Uuid>,
        surface_session_id: Uuid,
    ) -> Vec<host_tools::PanelSurfaceEntry> {
        let (surfaces, active_surface, surface_meta): (
            &[RightPanelSurface],
            Option<usize>,
            &HashMap<Uuid, host_tools::SurfaceMetadata>,
        ) = if selected_session == Some(surface_session_id) {
            (&self.surfaces, self.active_surface, &self.surface_meta)
        } else if let Some(state) = self.session_states.get(&surface_session_id) {
            (&state.surfaces, state.active_surface, &state.surface_meta)
        } else {
            return Vec::new();
        };

        surfaces
            .iter()
            .enumerate()
            .filter_map(|(idx, surface)| {
                let (id, kind) = surface.shareable()?;
                Some(host_tools::PanelSurfaceEntry {
                    id,
                    kind,
                    active: active_surface == Some(idx),
                    metadata: surface_meta
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(host_tools::SurfaceMetadata::user),
                })
            })
            .collect()
    }

    pub(super) fn has_live_surface(&self, surface: &RightPanelSurface) -> bool {
        self.surfaces.iter().any(|candidate| candidate == surface)
    }

    pub(super) fn session_owning_simulator(
        &self,
        simulator_id: Uuid,
        selected_session: Option<Uuid>,
    ) -> Option<Uuid> {
        if self
            .surfaces
            .iter()
            .any(|surface| surface.simulator_id() == Some(simulator_id))
        {
            return selected_session;
        }
        self.session_states.iter().find_map(|(&session_id, state)| {
            state
                .surfaces
                .iter()
                .any(|surface| surface.simulator_id() == Some(simulator_id))
                .then_some(session_id)
        })
    }

    pub(super) fn session_owning_browser(
        &self,
        browser_id: Uuid,
        selected_session: Option<Uuid>,
    ) -> Option<Uuid> {
        if self
            .surfaces
            .iter()
            .any(|surface| surface.browser_id() == Some(browser_id))
        {
            return selected_session;
        }
        self.session_states.iter().find_map(|(&session_id, state)| {
            state
                .surfaces
                .iter()
                .any(|surface| surface.browser_id() == Some(browser_id))
                .then_some(session_id)
        })
    }

    pub(super) fn reveal_surface_by_id(
        &mut self,
        surface: RightPanelSurface,
        _host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> RightPanelEffects {
        let mut effects = RightPanelEffects::default();
        let Some(index) = self
            .surfaces
            .iter()
            .position(|candidate| candidate == &surface)
        else {
            return effects;
        };
        self.active_surface = Some(index);
        self.reveal_tab(index);
        self.request_active_terminal_focus();
        self.request_active_browser_focus();
        effects.visible = Some(true);
        cx.notify();
        effects
    }

    pub(super) fn grant_surface_read(
        &mut self,
        surface_id: Uuid,
        kind: host_tools::PanelSurfaceKind,
        callers: &[Uuid],
        surface_label: String,
        expected_origin: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.grant_surface_access(
            surface_id,
            kind,
            callers,
            host_tools::AttachGrant::Read,
            surface_label,
            expected_origin,
            cx,
        );
    }

    pub(super) fn grant_surface_access(
        &mut self,
        surface_id: Uuid,
        kind: host_tools::PanelSurfaceKind,
        callers: &[Uuid],
        grant: host_tools::AttachGrant,
        surface_label: String,
        expected_target: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if callers.is_empty() {
            return;
        }
        let bound_origin = if kind == host_tools::PanelSurfaceKind::Browser {
            let Some(browser) = self.browsers.get(&surface_id) else {
                return;
            };
            let bv = browser.read(cx);
            let committed = bv.committed_origin();
            if bv.has_pending_cross_origin_navigation()
                || bv.has_load_failure()
                || committed.is_none()
                || committed != expected_target
            {
                cx.emit(RightPanelEvent::ApplyEffects(RightPanelEffects {
                    toast: Some(tr!("composer.share_live_origin_changed")),
                    ..Default::default()
                }));
                return;
            }
            committed
        } else if kind == host_tools::PanelSurfaceKind::Simulator {
            let showing = self
                .simulators
                .get(&surface_id)
                .and_then(|simulator| simulator.read(cx).udid().map(str::to_owned));
            let device = device_to_share(showing, expected_target);
            if device.is_none() {
                cx.emit(RightPanelEvent::ApplyEffects(RightPanelEffects {
                    toast: Some(tr!("right_panel.share_device_changed_toast")),
                    ..Default::default()
                }));
                return;
            }
            device
        } else {
            None
        };
        let meta = self
            .surface_meta
            .entry(surface_id)
            .or_insert_with(host_tools::SurfaceMetadata::user);
        if meta.is_agent_owned() {
            return;
        }
        let mut withdrawn = Vec::new();
        if kind == host_tools::PanelSurfaceKind::Terminal
            && grant != host_tools::AttachGrant::Control
        {
            withdrawn = meta.control_callers();
            withdrawn.retain(|caller| callers.contains(caller));
        }
        for &caller in callers {
            meta.grant_for_caller(caller, grant, bound_origin.clone(), None);
        }
        if !withdrawn.is_empty() {
            cx.emit(RightPanelEvent::TerminalControlWithdrawn { callers: withdrawn });
        }
        if kind == host_tools::PanelSurfaceKind::Browser {
            self.sync_browser_download_policy(surface_id);
        }
        cx.emit(RightPanelEvent::ApplyEffects(RightPanelEffects {
            toast: Some(tr!(
                "right_panel.share_granted_toast",
                surface = surface_label
            )),
            surfaces_changed: true,
            ..Default::default()
        }));
        cx.notify();
    }

    fn terminal_control_callers(&self, surface_id: Uuid) -> Vec<Uuid> {
        if !self.terminals.contains_key(&surface_id) {
            return Vec::new();
        }
        self.surface_meta
            .get(&surface_id)
            .map(host_tools::SurfaceMetadata::control_callers)
            .unwrap_or_default()
    }

    pub(super) fn revoke_surface_caller_grant(
        &mut self,
        surface_id: Uuid,
        caller_session_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        let mut withdrawn = self.terminal_control_callers(surface_id);
        withdrawn.retain(|caller| *caller == caller_session_id);
        if let Some(meta) = self.surface_meta.get_mut(&surface_id)
            && meta.revoke_caller(caller_session_id)
        {
            self.sync_browser_download_policy(surface_id);
            cx.emit(RightPanelEvent::SurfaceGrantRevoked {
                surface_id,
                caller_session_id: Some(caller_session_id),
            });
            if !withdrawn.is_empty() {
                cx.emit(RightPanelEvent::TerminalControlWithdrawn { callers: withdrawn });
            }
            cx.emit(RightPanelEvent::ApplyEffects(RightPanelEffects {
                toast: Some(tr!("right_panel.share_revoked_toast")),
                surfaces_changed: true,
                ..Default::default()
            }));
            cx.notify();
        }
    }

    pub(super) fn revoke_all_surface_grants(
        &mut self,
        surface_id: Uuid,
        notify_toast: bool,
        cx: &mut Context<Self>,
    ) {
        let withdrawn = self.terminal_control_callers(surface_id);
        if let Some(meta) = self.surface_meta.get_mut(&surface_id)
            && !meta.revoke_all().is_empty()
        {
            self.sync_browser_download_policy(surface_id);
            cx.emit(RightPanelEvent::SurfaceGrantRevoked {
                surface_id,
                caller_session_id: None,
            });
            if !withdrawn.is_empty() {
                cx.emit(RightPanelEvent::TerminalControlWithdrawn { callers: withdrawn });
            }
            if notify_toast {
                cx.emit(RightPanelEvent::ApplyEffects(RightPanelEffects {
                    toast: Some(tr!("right_panel.share_revoked_toast")),
                    surfaces_changed: true,
                    ..Default::default()
                }));
            }
            cx.notify();
        }
    }

    pub(super) fn revoke_caller_grants(&mut self, caller_session_id: Uuid, cx: &mut Context<Self>) {
        let mut changed_ids = Vec::new();
        for (&id, meta) in &mut self.surface_meta {
            if meta.revoke_caller(caller_session_id) {
                changed_ids.push(id);
            }
        }
        for state in self.session_states.values_mut() {
            for (&id, meta) in &mut state.surface_meta {
                if meta.revoke_caller(caller_session_id) {
                    changed_ids.push(id);
                }
            }
        }
        for id in &changed_ids {
            self.sync_browser_download_policy(*id);
        }
        if !changed_ids.is_empty() {
            cx.notify();
        }
    }

    pub(super) fn suspend_browser_grants_on_origin_change(
        &mut self,
        browser_id: Uuid,
        new_url: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Vec<Uuid> {
        let new_origin = new_url.and_then(crate::browser::url_origin_key);
        self.suspend_grants_on_target_change(browser_id, new_origin.as_deref(), cx)
    }

    /// `target` is the browser's origin or the simulator's device.
    fn suspend_grants_on_target_change(
        &mut self,
        surface_id: Uuid,
        target: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Vec<Uuid> {
        let mut suspended = Vec::new();
        if let Some(meta) = self.surface_meta.get_mut(&surface_id) {
            suspended.extend(meta.suspend_if_origin_changed(target));
        }
        for state in self.session_states.values_mut() {
            if let Some(meta) = state.surface_meta.get_mut(&surface_id) {
                suspended.extend(meta.suspend_if_origin_changed(target));
            }
        }
        if !suspended.is_empty() {
            self.sync_browser_download_policy(surface_id);
            cx.notify();
        }
        suspended
    }

    fn surface_badge(
        &self,
        surface_id: Uuid,
        share_ctx: &ShareContextSnapshot,
    ) -> Option<SurfaceBadge> {
        let meta = self.surface_meta.get(&surface_id)?;
        surface_badge_for_meta(meta, share_ctx, std::time::Instant::now())
    }

    fn can_open_surface_share_menu(
        meta: Option<&host_tools::SurfaceMetadata>,
        share_ctx: &ShareContextSnapshot,
    ) -> bool {
        share_ctx.is_eligible || meta.is_some_and(host_tools::SurfaceMetadata::is_agent_owned)
    }

    #[allow(clippy::too_many_arguments)]
    fn build_surface_share_menu_items(
        weak: WeakEntity<Self>,
        surface_id: Uuid,
        kind: host_tools::PanelSurfaceKind,
        meta: Option<&host_tools::SurfaceMetadata>,
        surface_label: String,
        target: Option<String>,
        share_blocked: bool,
        share_ctx: &ShareContextSnapshot,
        now: std::time::Instant,
    ) -> Vec<MenuItem> {
        if !Self::can_open_surface_share_menu(meta, share_ctx) {
            return Vec::new();
        }

        // A device's identifier would mean nothing in the menu.
        let origin = target
            .clone()
            .filter(|_| kind != host_tools::PanelSurfaceKind::Simulator);

        let mut items = vec![MenuItem::Header(tr!("right_panel.share_menu_title").into())];

        if let Some(meta) = meta
            && let host_tools::SurfaceOwner::Agent { caller_session_id } = &meta.owner
        {
            if let Some(ref origin_str) = origin {
                items.push(MenuItem::Header(
                    tr!("right_panel.share_origin_label", origin = origin_str).into(),
                ));
            }
            let text = match share_ctx.caller_names.get(caller_session_id) {
                Some(name) => tr!("right_panel.badge_agent_named", name = name),
                None => tr!("right_panel.badge_agent"),
            };
            items.push(
                MenuItem::new(text, |_, _| {})
                    .icon("icons/bot.svg")
                    .disabled(true),
            );
            return items;
        }

        let suspended_notice = if kind == host_tools::PanelSurfaceKind::Simulator {
            items.push(MenuItem::Header(
                tr!("right_panel.share_simulator_note").into(),
            ));
            tr!("right_panel.share_device_changed_notice")
        } else {
            tr!("right_panel.share_suspended_notice")
        };

        if share_ctx.is_group {
            if let Some(ref origin_str) = origin {
                items.push(MenuItem::Header(
                    tr!("right_panel.share_origin_label", origin = origin_str).into(),
                ));
            }
            if meta.is_some_and(|m| {
                m.active_grants_count(now) == 0 && m.suspended_origin_note.is_some()
            }) {
                items.push(MenuItem::Header(suspended_notice.into()));
            }

            let active_members = share_ctx.group_members.clone();
            let member_ids: Vec<Uuid> = active_members.iter().map(|(id, _)| *id).collect();
            let grant_label = surface_label.clone();
            let grant_weak = weak.clone();
            let grant_target = target.clone();
            let all_ids = member_ids.clone();
            items.push(
                MenuItem::new(
                    tr!("right_panel.share_all_current_members"),
                    move |_, cx| {
                        let _ = grant_weak.update(cx, |panel, cx| {
                            panel.grant_surface_read(
                                surface_id,
                                kind,
                                &all_ids,
                                grant_label.clone(),
                                grant_target.clone(),
                                cx,
                            );
                        });
                    },
                )
                .icon("icons/eye.svg")
                .disabled(member_ids.is_empty() || share_blocked),
            );
            items.push(MenuItem::Separator);

            for (member_id, member_name) in &active_members {
                let member_id = *member_id;
                let is_granted = meta
                    .and_then(|m| m.active_grant_for(member_id, now))
                    .is_some();
                let member_weak = weak.clone();
                let member_label = surface_label.clone();
                let member_target = target.clone();
                items.push(
                    MenuItem::new(member_name.clone(), move |_, cx| {
                        let _ = member_weak.update(cx, |panel, cx| {
                            if is_granted {
                                panel.revoke_surface_caller_grant(surface_id, member_id, cx);
                            } else {
                                panel.grant_surface_read(
                                    surface_id,
                                    kind,
                                    &[member_id],
                                    member_label.clone(),
                                    member_target.clone(),
                                    cx,
                                );
                            }
                        });
                    })
                    .selected(is_granted)
                    .disabled(!is_granted && share_blocked),
                );
            }

            items.push(MenuItem::Separator);
            let ctrl_rows: Vec<(Uuid, String, bool)> = active_members
                .iter()
                .map(|(member_id, member_name)| {
                    let has_ctrl = meta
                        .and_then(|m| m.active_grant_for(*member_id, now))
                        .is_some_and(|g| g.grant == host_tools::AttachGrant::Control);
                    (*member_id, member_name.clone(), has_ctrl)
                })
                .collect();
            let any_control = ctrl_rows.iter().any(|(_, _, has_ctrl)| *has_ctrl);
            let ctrl_weak = weak.clone();
            let ctrl_label = surface_label;
            let ctrl_origin = origin;
            let ctrl_target = target;
            items.push(
                MenuItem::submenu(tr!("right_panel.share_allow_control"), move |_| {
                    let mut sub = Vec::new();
                    if any_control && let Some(ref origin_str) = ctrl_origin {
                        sub.push(MenuItem::Header(
                            tr!("right_panel.share_control_origin", origin = origin_str).into(),
                        ));
                    }
                    let all_ctrl_weak = ctrl_weak.clone();
                    let all_ctrl_ids: Vec<Uuid> = ctrl_rows.iter().map(|(id, _, _)| *id).collect();
                    let all_ctrl_disabled = all_ctrl_ids.is_empty() || share_blocked;
                    let all_ctrl_label = ctrl_label.clone();
                    let all_ctrl_target = ctrl_target.clone();
                    sub.push(
                        MenuItem::new(
                            tr!("right_panel.share_all_current_members"),
                            move |_, cx| {
                                let _ = all_ctrl_weak.update(cx, |panel, cx| {
                                    panel.grant_surface_access(
                                        surface_id,
                                        kind,
                                        &all_ctrl_ids,
                                        host_tools::AttachGrant::Control,
                                        all_ctrl_label.clone(),
                                        all_ctrl_target.clone(),
                                        cx,
                                    );
                                });
                            },
                        )
                        .icon("icons/lock-open.svg")
                        .disabled(all_ctrl_disabled),
                    );
                    sub.push(MenuItem::Separator);
                    for (member_id, member_name, has_ctrl) in &ctrl_rows {
                        let member_id = *member_id;
                        let has_ctrl = *has_ctrl;
                        let m_weak = ctrl_weak.clone();
                        let m_label = ctrl_label.clone();
                        let m_target = ctrl_target.clone();
                        sub.push(
                            MenuItem::new(member_name.clone(), move |_, cx| {
                                let _ = m_weak.update(cx, |panel, cx| {
                                    if has_ctrl {
                                        panel
                                            .revoke_surface_caller_grant(surface_id, member_id, cx);
                                    } else {
                                        panel.grant_surface_access(
                                            surface_id,
                                            kind,
                                            &[member_id],
                                            host_tools::AttachGrant::Control,
                                            m_label.clone(),
                                            m_target.clone(),
                                            cx,
                                        );
                                    }
                                });
                            })
                            .selected(has_ctrl)
                            .disabled(!has_ctrl && share_blocked),
                        );
                    }
                    sub
                })
                .icon("icons/lock-open.svg"),
            );

            if meta.is_some_and(|m| m.active_grants_count(now) > 0) {
                items.push(MenuItem::Separator);
                let revoke_weak = weak;
                items.push(
                    MenuItem::new(tr!("right_panel.share_revoke_all"), move |_, cx| {
                        let _ = revoke_weak.update(cx, |panel, cx| {
                            panel.revoke_all_surface_grants(surface_id, true, cx);
                        });
                    })
                    .icon("icons/x.svg")
                    .destructive(),
                );
            }
        } else if let Some(session_id) = share_ctx.session_id {
            let active_grant = meta
                .and_then(|m| m.active_grant_for(session_id, now))
                .map(|g| g.grant);
            let has_read = active_grant == Some(host_tools::AttachGrant::Read);
            let has_control = active_grant == Some(host_tools::AttachGrant::Control);
            if let Some(ref origin_str) = origin {
                let header = if has_control {
                    tr!("right_panel.share_control_origin", origin = origin_str)
                } else {
                    tr!("right_panel.share_origin_label", origin = origin_str)
                };
                items.push(MenuItem::Header(header.into()));
            }
            if meta.is_some_and(|m| {
                m.active_grants_count(now) == 0 && m.suspended_origin_note.is_some()
            }) {
                items.push(MenuItem::Header(suspended_notice.into()));
            }
            let read_weak = weak.clone();
            let read_label = surface_label.clone();
            let read_target = target.clone();
            items.push(
                MenuItem::new(tr!("right_panel.share_with_task"), move |_, cx| {
                    let _ = read_weak.update(cx, |panel, cx| {
                        if has_read {
                            panel.revoke_surface_caller_grant(surface_id, session_id, cx);
                        } else {
                            panel.grant_surface_read(
                                surface_id,
                                kind,
                                &[session_id],
                                read_label.clone(),
                                read_target.clone(),
                                cx,
                            );
                        }
                    });
                })
                .icon("icons/eye.svg")
                .selected(has_read)
                .disabled(!has_read && share_blocked),
            );
            let ctrl_weak = weak.clone();
            let ctrl_label = surface_label;
            let ctrl_target = target;
            items.push(
                MenuItem::new(tr!("right_panel.share_allow_control"), move |_, cx| {
                    let _ = ctrl_weak.update(cx, |panel, cx| {
                        if has_control {
                            panel.revoke_surface_caller_grant(surface_id, session_id, cx);
                        } else {
                            panel.grant_surface_access(
                                surface_id,
                                kind,
                                &[session_id],
                                host_tools::AttachGrant::Control,
                                ctrl_label.clone(),
                                ctrl_target.clone(),
                                cx,
                            );
                        }
                    });
                })
                .icon("icons/lock-open.svg")
                .selected(has_control)
                .disabled(!has_control && share_blocked),
            );
            if active_grant.is_some() {
                items.push(MenuItem::Separator);
                let stop_weak = weak;
                items.push(
                    MenuItem::new(tr!("right_panel.share_stop"), move |_, cx| {
                        let _ = stop_weak.update(cx, |panel, cx| {
                            panel.revoke_surface_caller_grant(surface_id, session_id, cx);
                        });
                    })
                    .icon("icons/x.svg")
                    .destructive(),
                );
            }
        }
        items
    }

    fn surface_share_menu_items(
        &self,
        weak: WeakEntity<Self>,
        surface_id: Uuid,
        kind: host_tools::PanelSurfaceKind,
        share_ctx: &ShareContextSnapshot,
        cx: &App,
    ) -> Vec<MenuItem> {
        let now = std::time::Instant::now();
        let meta = self.surface_meta.get(&surface_id);
        let surface_label = match kind {
            host_tools::PanelSurfaceKind::Browser => self
                .browsers
                .get(&surface_id)
                .and_then(|b| b.read(cx).tab_label())
                .unwrap_or_else(|| tr!("right_panel.browser")),
            host_tools::PanelSurfaceKind::Terminal => self
                .terminals
                .get(&surface_id)
                .map(|t| t.read(cx).title().to_owned())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| tr!("right_panel.terminal")),
            host_tools::PanelSurfaceKind::Simulator => self
                .simulators
                .get(&surface_id)
                .and_then(|simulator| simulator.read(cx).tab_label())
                .unwrap_or_else(|| tr!("right_panel.simulator")),
        };
        let (target, share_blocked) = match kind {
            host_tools::PanelSurfaceKind::Browser => self
                .browsers
                .get(&surface_id)
                .map(|b| {
                    let bv = b.read(cx);
                    let committed = bv.committed_origin();
                    let blocked = committed.is_none()
                        || bv.has_pending_cross_origin_navigation()
                        || bv.has_load_failure();
                    (committed, blocked)
                })
                .unwrap_or((None, true)),
            host_tools::PanelSurfaceKind::Terminal => (None, false),
            host_tools::PanelSurfaceKind::Simulator => {
                let device = self
                    .simulators
                    .get(&surface_id)
                    .and_then(|simulator| simulator.read(cx).udid().map(str::to_owned));
                let blocked = device.is_none();
                (device, blocked)
            }
        };
        Self::build_surface_share_menu_items(
            weak,
            surface_id,
            kind,
            meta,
            surface_label,
            target,
            share_blocked,
            share_ctx,
            now,
        )
    }

    pub(super) fn diff_code_font_size(&self, cx: Option<&App>) -> f32 {
        cx.and_then(|cx| self.host_context(cx))
            .map(|host| host.code_font_size)
            .or_else(|| {
                self.last_root_snapshot
                    .as_ref()
                    .map(|snapshot| f32::from_bits(snapshot.code_font_size_bits))
            })
            .unwrap_or(raku_client::persistence::DEFAULT_CODE_FONT_SIZE)
    }

    pub(super) fn remeasure_font_sized_surfaces(&self, code_font_size: f32) {
        self.reset_diff_list_for_snapshot(code_font_size);
        self.diff_tree_scrollbar.reset();
        self.diff_tree_list_state
            .reset_with_uniform_height(self.diff_tree_rows.borrow().len(), px(30.0));
    }

    pub(super) fn refresh_localized_text(&mut self, cx: &mut Context<Self>) {
        self.files_filter.update(cx, |input, cx| {
            input.set_placeholder(tr!("files.filter_files"), cx)
        });
        self.diff_filter.update(cx, |input, cx| {
            input.set_placeholder(tr!("diff.filter_files"), cx)
        });
        self.refresh_file_search_localized_text(cx);
        for browser in self.browsers.values() {
            browser.update(cx, |browser, cx| browser.refresh_localized_text(cx));
        }
        for terminal in self.terminals.values() {
            terminal.update(cx, |terminal, cx| terminal.refresh_localized_text(cx));
        }
    }

    fn launcher_row_shell(
        id: &'static str,
        icon_path: &'static str,
        title: String,
        description: String,
        focus: &FocusHandle,
        theme: Theme,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(title.clone())
            .track_focus(focus)
            .tab_index(0)
            .tab_stop(true)
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.composer)
            .flex()
            .items_center()
            .gap(px(12.0))
            .cursor_default()
            .hover(|element| element.bg(theme.raised).border_color(theme.text_ghost))
            .active(|element| element.bg(theme.overlay_strong))
            .focus_ring(theme)
            .child(icon(icon_path, 18.0, theme.text_secondary))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(sp(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(title),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(sp(SMALL_UI_FONT_SIZE))
                            .text_color(theme.text_tertiary)
                            .child(description),
                    ),
            )
    }

    fn render_right_panel_launcher_surface_row(
        &self,
        id: &'static str,
        icon_path: &'static str,
        title: String,
        description: String,
        focus: &FocusHandle,
        on_activate: fn(&mut Self, &RightPanelHostContext, &mut Context<Self>) -> RightPanelEffects,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        Self::launcher_row_shell(id, icon_path, title, description, focus, theme)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if let Some(host) = this.host_context(cx) {
                    let effects = on_activate(this, &host, cx);
                    this.emit_effects(effects, cx);
                }
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    if let Some(host) = this.host_context(cx) {
                        let effects = on_activate(this, &host, cx);
                        this.emit_effects(effects, cx);
                    }
                    cx.stop_propagation();
                }
            }))
    }

    fn render_right_panel_launcher(
        &self,
        host: &RightPanelHostContext,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let browser_focus = self.control_focus("right-panel-launcher-browser", cx);
        let terminal_focus = self.control_focus("right-panel-launcher-terminal", cx);
        let simulator_focus = self.control_focus("right-panel-launcher-simulator", cx);
        let files_focus = self.control_focus("right-panel-launcher-files", cx);
        let side_chat_focus = self.control_focus("right-panel-launcher-side-chat", cx);
        let mut focuses = vec![
            browser_focus.clone(),
            terminal_focus.clone(),
            simulator_focus.clone(),
            files_focus.clone(),
        ];

        let side_chat_row = host.can_side_chat.then(|| {
            focuses.push(side_chat_focus.clone());
            let click_raku = self.raku.clone();
            let key_raku = self.raku.clone();
            Self::launcher_row_shell(
                "right-panel-launcher-side-chat",
                "icons/ant/messages.svg",
                tr!("side_chat.title"),
                tr!("right_panel.side_chat_description"),
                &side_chat_focus,
                theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let _ = click_raku.update(cx, |raku, cx| raku.open_standard_side_chat(window, cx));
            })
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    let _ =
                        key_raku.update(cx, |raku, cx| raku.open_standard_side_chat(window, cx));
                    cx.stop_propagation();
                }
            })
        });

        div()
            .id("right-panel-launcher")
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .px(px(20.0))
            .pb(px(32.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(300.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        div()
                            .text_size(sp(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(tr!("right_panel.open_surface")),
                    )
                    .child(
                        div()
                            .mt(px(5.0))
                            .text_center()
                            .text_size(sp(12.5))
                            .text_color(theme.text_tertiary)
                            .child(tr!("right_panel.choose_surface")),
                    )
                    .child(
                        div()
                            .mt(px(16.0))
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .tab_index(0)
                            .tab_group()
                            .tab_stop(false)
                            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                                if !event.keystroke.modifiers.modified()
                                    && move_vertical_focus(
                                        event.keystroke.key.as_str(),
                                        &focuses,
                                        window,
                                        cx,
                                    )
                                {
                                    cx.stop_propagation();
                                }
                            })
                            .child(self.render_right_panel_launcher_surface_row(
                                "right-panel-launcher-browser",
                                "icons/globe.svg",
                                tr!("right_panel.browser"),
                                tr!("right_panel.browser_description"),
                                &browser_focus,
                                |this, host, cx| this.open_or_focus_browser(host, cx),
                                cx,
                            ))
                            .child(self.render_right_panel_launcher_surface_row(
                                "right-panel-launcher-terminal",
                                "icons/terminal.svg",
                                tr!("right_panel.terminal"),
                                tr!("right_panel.terminal_description"),
                                &terminal_focus,
                                |this, host, cx| this.open_or_focus_terminal(host, cx),
                                cx,
                            ))
                            .child(self.render_right_panel_launcher_surface_row(
                                "right-panel-launcher-simulator",
                                "icons/ant/mobile-app.svg",
                                tr!("right_panel.simulator"),
                                tr!("right_panel.simulator_description"),
                                &simulator_focus,
                                |this, host, cx| this.open_or_focus_simulator(host, cx),
                                cx,
                            ))
                            .child(self.render_right_panel_launcher_surface_row(
                                "right-panel-launcher-files",
                                "icons/folder.svg",
                                tr!("right_panel.files"),
                                tr!("right_panel.files_description"),
                                &files_focus,
                                |this, host, cx| {
                                    this.open_surface(RightPanelSurface::Files, host, cx)
                                },
                                cx,
                            ))
                            .children(side_chat_row),
                    ),
            )
    }

    fn share_context_snapshot(raku_ref: &Raku) -> ShareContextSnapshot {
        let selected_session = raku_ref
            .state
            .selected_session
            .and_then(|sid| raku_ref.state.sessions.iter().find(|s| s.id == sid));
        if let Some(session) = selected_session {
            let is_group = session.group_chat.is_some();
            let is_eligible = session.side_chat.is_none() && session.subagent.is_none();
            let mut group_members = Vec::new();
            let mut caller_names = HashMap::new();
            if let Some(spec) = &session.group_chat {
                for member in spec.active_members() {
                    group_members.push((member.session_id, member.name().to_owned()));
                }
                for member in &spec.members {
                    caller_names.insert(member.session_id, member.name().to_owned());
                }
            }
            ShareContextSnapshot {
                session_id: Some(session.id),
                is_eligible,
                is_group,
                group_members,
                caller_names,
            }
        } else {
            ShareContextSnapshot::default()
        }
    }

    fn render_right_panel_header(
        &self,
        side_chat_tab_meta: &HashMap<Uuid, (Option<String>, bool)>,
        share_ctx: &ShareContextSnapshot,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active_surface = self.active_surface;
        let mut tabs = div()
            .id("right-panel-tabs")
            .h_full()
            .min_w_0()
            .flex_shrink(1.0)
            .flex()
            .items_center()
            .gap(px(4.0))
            .overflow_x_scroll()
            .track_scroll(&self.tabs_scroll_handle)
            .tab_index(0)
            .tab_group()
            .tab_stop(false);
        let tab_count = self.surfaces.len();
        for (index, surface) in self.surfaces.iter().cloned().enumerate() {
            let active = active_surface == Some(index);
            let dirty = self.surface_is_dirty(&surface);
            let label = SharedString::from(match &surface {
                // Browser tabs read like browser tabs: the page title once
                // known, the address until then.
                RightPanelSurface::Browser(browser_id) => self
                    .browsers
                    .get(browser_id)
                    .and_then(|browser| browser.read(cx).tab_label())
                    .unwrap_or_else(|| surface.label()),
                RightPanelSurface::Simulator(simulator_id) => self
                    .simulators
                    .get(simulator_id)
                    .and_then(|simulator| simulator.read(cx).tab_label())
                    .unwrap_or_else(|| surface.label()),
                // A side chat's title can arrive after its tab opened.
                RightPanelSurface::SideChat { id, .. } => side_chat_tab_meta
                    .get(id)
                    .and_then(|(title, _)| title.clone())
                    .unwrap_or_else(|| surface.label()),
                _ => right_panel_tab_label(&surface, self.files_selected_path.as_deref()),
            });
            let icon_path = match &surface {
                RightPanelSurface::SideChat { id, .. }
                    if side_chat_tab_meta
                        .get(id)
                        .is_some_and(|(_, is_subagent)| *is_subagent) =>
                {
                    "icons/bot.svg"
                }
                _ => right_panel_tab_icon(&surface, self.files_selected_path.as_deref()),
            };
            let uses_file_icon = matches!(
                &surface,
                RightPanelSurface::File(_) | RightPanelSurface::AttachmentFile(_)
            ) || matches!(&surface, RightPanelSurface::Files)
                && self.files_selected_path.is_some();
            let activate_weak = cx.entity().downgrade();
            let close_weak = cx.entity().downgrade();
            let tab_surface_info = surface.shareable();
            let badge = tab_surface_info.and_then(|(id, _)| self.surface_badge(id, share_ctx));
            let tab_max_w = match &badge {
                Some(badge) if badge.label.is_some() => 228.0,
                Some(_) => 196.0,
                None => 176.0,
            };
            let tab_menu = tab_surface_info.and_then(|(id, _)| {
                Self::can_open_surface_share_menu(self.surface_meta.get(&id), share_ctx)
                    .then(|| self.menu_handle(format!("right-panel-tab-share-{id}"), cx))
            });
            let tab_focus = self.tab_focus(index, cx);
            let close_focus = self.tab_close_focus(index, cx);
            let close_label =
                SharedString::from(tr!("right_panel.close_tab", title = label.clone()));
            let key_tab_menu = tab_menu.clone();
            let tab_element = div()
                .id(SharedString::from(format!("right-panel-tab-{index}")))
                .track_focus(&tab_focus)
                .tab_index(0)
                .tab_stop(true)
                .h(px(28.0))
                .min_w(px(100.0))
                .max_w(px(tab_max_w))
                // 7px + the 1px focus-ring border keeps the old 8px inset.
                .px(px(7.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(theme.accent.opacity(0.0))
                .focus_ring(theme)
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_default()
                // Stopping here also runs ahead of the tab's own
                // focus-on-mouse-down listener, so a click activates the
                // tab without pulling focus off the composer or editor.
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                    let keystroke = &event.keystroke;
                    if keystroke.key.as_str() == "f10" && keystroke.modifiers.shift {
                        if let Some(ref menu) = key_tab_menu {
                            menu.open_context_menu(window, cx);
                            cx.stop_propagation();
                        }
                        return;
                    }
                    if keystroke.modifiers.modified() {
                        return;
                    }
                    // Enter/space arrive as a keyboard click via `on_click`.
                    let Some(action) =
                        tab_strip_key_action(keystroke.key.as_str(), index, tab_count)
                    else {
                        return;
                    };
                    match action {
                        TabStripKeyAction::Focus(target) => this.focus_tab(target, window, cx),
                        TabStripKeyAction::Close(target) => {
                            this.close_tab_from_keyboard(target, window, cx)
                        }
                        TabStripKeyAction::Consume => {}
                    }
                    cx.stop_propagation();
                }))
                .when(active, |element| element.bg(theme.overlay_strong))
                .when(!active, |element| {
                    element.hover(|element| element.bg(theme.overlay))
                })
                .child(if uses_file_icon {
                    file_icon(icon_path, files::RIGHT_PANEL_FILE_ICON_SIZE).into_any_element()
                } else {
                    let size = if matches!(surface, RightPanelSurface::Files) {
                        files::RIGHT_PANEL_FOLDER_ICON_SIZE
                    } else {
                        files::RIGHT_PANEL_ICON_SIZE
                    };
                    icon(icon_path, size, theme.text_secondary).into_any_element()
                })
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_size(sp(SMALL_UI_FONT_SIZE))
                        .text_color(if active {
                            theme.text
                        } else {
                            theme.text_secondary
                        })
                        .child(label),
                )
                .when_some(badge, |element, badge| {
                    let (bg, fg) = match badge.tone {
                        SurfaceBadgeTone::Accent => (theme.accent.opacity(0.14), theme.accent),
                        SurfaceBadgeTone::Control => (theme.success.opacity(0.14), theme.success),
                        SurfaceBadgeTone::Warning => (theme.warning.opacity(0.14), theme.warning),
                    };
                    let pill = div()
                        .id(SharedString::from(format!("right-panel-tab-badge-{index}")))
                        .flex_none()
                        .rounded(px(4.0))
                        .bg(bg)
                        .flex()
                        .items_center();
                    let pill = match badge.label {
                        Some(badge_text) => pill
                            .px(px(5.0))
                            .py(px(1.0))
                            .gap(px(3.0))
                            .text_size(sp(10.5))
                            .text_color(fg)
                            .child(icon(badge.icon, 10.0, fg))
                            .child(SharedString::from(badge_text)),
                        None => pill
                            .size(px(16.0))
                            .justify_center()
                            .child(icon(badge.icon, 10.0, fg)),
                    };
                    element.child(pill.when_some(badge.tooltip, |pill, tooltip| {
                        pill.tooltip(Tooltip::text(tooltip))
                    }))
                })
                .when(dirty, |element| {
                    element.child(
                        div()
                            .id(SharedString::from(format!("right-panel-tab-dirty-{index}")))
                            .size(px(7.0))
                            .flex_none()
                            .rounded_full()
                            .bg(theme.warning)
                            .tooltip(|window, cx| {
                                Tooltip::new(tr!("files.unsaved_changes", shortcut = "⌘S"))
                                    .build(window, cx)
                            }),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("close-right-panel-tab-{index}")))
                        .track_focus(&close_focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .size(px(16.0))
                        .flex_none()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(theme.accent.opacity(0.0))
                        .focus_ring(theme)
                        .flex()
                        .items_center()
                        .justify_center()
                        .hover(|element| element.bg(theme.overlay_strong))
                        .child(icon("icons/x.svg", 10.0, theme.text_tertiary))
                        .tooltip(Tooltip::text(close_label))
                        // Suppress this button's focus-on-mouse-down (it
                        // runs after this listener) so a click closes the
                        // tab without moving focus onto a vanishing control.
                        .on_mouse_down(MouseButton::Left, |_, window, _| {
                            window.prevent_default();
                        })
                        .on_click(move |event, window, cx| {
                            cx.stop_propagation();
                            let _ = close_weak.update(cx, |this, cx| {
                                // Enter/space on the focused button: keep
                                // focus on the strip instead of dropping it.
                                if event.is_keyboard() {
                                    this.close_tab_from_keyboard(index, window, cx);
                                } else {
                                    let effects = this.close_surface(index, cx);
                                    this.emit_effects(effects, cx);
                                }
                            });
                        }),
                )
                .on_click(move |_, _, cx| {
                    let _ = activate_weak.update(cx, |this, cx| this.activate_tab(index, cx));
                });

            if let (Some((surface_id, kind)), Some(tab_menu)) = (tab_surface_info, tab_menu) {
                let menu_weak = cx.entity().downgrade();
                let menu_share_ctx = share_ctx.clone();
                tabs = tabs.child(context_menu(
                    tab_element,
                    SharedString::from(format!("right-panel-tab-{index}-context-menu")),
                    &tab_menu,
                    move |cx| {
                        menu_weak
                            .read_with(cx, |panel, cx| {
                                panel.surface_share_menu_items(
                                    menu_weak.clone(),
                                    surface_id,
                                    kind,
                                    &menu_share_ctx,
                                    cx,
                                )
                            })
                            .unwrap_or_default()
                    },
                ));
            } else {
                tabs = tabs.child(tab_element);
            }
        }
        let tabs_viewport = div()
            .relative()
            .h_full()
            .min_w_0()
            .flex_shrink(1.0)
            .overflow_hidden()
            .flex()
            .child(tabs)
            .when_some(self.pending_tab_reveal, |element, tab_index| {
                element.child(tab_scroll_reveal_guard(
                    self.tabs_scroll_handle.clone(),
                    tab_index,
                    cx.entity().downgrade(),
                ))
            })
            .child(tab_scroll_fade(
                self.tabs_scroll_handle.clone(),
                TabScrollFadeSide::Left,
                theme.surface,
            ))
            .child(tab_scroll_fade(
                self.tabs_scroll_handle.clone(),
                TabScrollFadeSide::Right,
                theme.surface,
            ));

        let header = div()
            .id("right-panel-header")
            .h(px(48.0))
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(RIGHT_TITLEBAR_GAP))
            .pl(px(10.0))
            .pr(px(RIGHT_WINDOW_NAVIGATION_WIDTH + RIGHT_TITLEBAR_GAP))
            .child(
                div()
                    .h_full()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .when(!self.surfaces.is_empty(), |strip| {
                        let weak = cx.entity().downgrade();
                        let panel_weak = weak.clone();
                        let raku_weak = self.raku.clone();
                        let existing_surfaces = self.surfaces.clone();
                        let handle = self.menu_handle_with(
                            "add-right-panel-surface",
                            cx,
                            move |_, window, cx| {
                                let panel_weak = panel_weak.clone();
                                window.defer(cx, move |_, cx| {
                                    let _ = panel_weak.update(cx, |_, cx| cx.notify());
                                });
                            },
                        );
                        let add_open = handle.is_open();
                        let add_button = div()
                            .id("add-right-panel-surface")
                            .size(px(28.0))
                            .rounded(px(6.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_default()
                            .border_1()
                            .border_color(theme.accent.opacity(0.0))
                            .focus_ring(theme)
                            .when(add_open, |style| style.bg(theme.overlay_strong))
                            .when(!add_open, |style| {
                                style.hover(|style| style.bg(theme.overlay))
                            })
                            .active(|style| style.bg(theme.overlay_strong))
                            .child(icon("icons/plus.svg", 14.0, theme.text_secondary))
                            .tooltip(Tooltip::text(tr!("right_panel.add_tab")));
                        let add_tab_control = div()
                            .flex_none()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(dropdown_menu(
                                add_button,
                                "add-right-panel-surface-menu",
                                &handle,
                                MenuAlign::BelowLeft,
                                move |cx| {
                                    let mut items: Vec<MenuItem> = [
                                        RightPanelSurface::new_browser(),
                                        RightPanelSurface::new_terminal(),
                                        RightPanelSurface::new_simulator(),
                                        RightPanelSurface::Files,
                                        RightPanelSurface::Diff,
                                    ]
                                    .into_iter()
                                    .map(|surface| {
                                        let weak = weak.clone();
                                        let open_surface = surface.clone();
                                        let already_open =
                                            reusable_surface_index(&existing_surfaces, &surface)
                                                .is_some();
                                        MenuItem::new(surface.label(), move |_, cx| {
                                            let _ = weak.update(cx, |this, cx| {
                                                if let Some(host) = this.host_context(cx) {
                                                    let effects = this.open_surface(
                                                        open_surface.clone(),
                                                        &host,
                                                        cx,
                                                    );
                                                    this.emit_effects(effects, cx);
                                                }
                                            });
                                        })
                                        .icon(surface.icon_path())
                                        .selected(already_open)
                                    })
                                    .collect();
                                    if let Some((standard_id, anchored)) = raku_weak
                                        .read_with(cx, |raku, _| raku.side_chat_menu_entries())
                                        .ok()
                                        .flatten()
                                    {
                                        items.push(MenuItem::Separator);
                                        let standard_open = standard_id.is_some_and(|id| {
                                            existing_surfaces.iter().any(|surface| {
                                                matches!(
                                                    surface,
                                                    RightPanelSurface::SideChat { id: tab_id, .. }
                                                        if *tab_id == id
                                                )
                                            })
                                        });
                                        let std_raku = raku_weak.clone();
                                        items.push(
                                            MenuItem::new(tr!("side_chat.title"), move |window, cx| {
                                                let _ = std_raku.update(cx, |raku, cx| {
                                                    raku.open_standard_side_chat(window, cx);
                                                });
                                            })
                                            .icon("icons/ant/messages.svg")
                                            .selected(standard_open),
                                        );
                                        if !anchored.is_empty() {
                                            let sub_raku = raku_weak.clone();
                                            let sub_surfaces = existing_surfaces.clone();
                                            items.push(
                                                MenuItem::submenu(
                                                    tr!("side_chat.from_selections"),
                                                    move |_| {
                                                        anchored
                                                            .iter()
                                                            .map(|(id, title)| {
                                                                let id = *id;
                                                                let item_raku = sub_raku.clone();
                                                                let is_open = sub_surfaces
                                                                    .iter()
                                                                    .any(|surface| {
                                                                        matches!(
                                                                            surface,
                                                                            RightPanelSurface::SideChat {
                                                                                id: tab_id,
                                                                                ..
                                                                            } if *tab_id == id
                                                                        )
                                                                    });
                                                                MenuItem::new(
                                                                    title.clone(),
                                                                    move |window, cx| {
                                                                        let _ = item_raku.update(
                                                                            cx,
                                                                            |raku, cx| {
                                                                                raku.open_side_chat(
                                                                                    id, window, cx,
                                                                                );
                                                                            },
                                                                        );
                                                                    },
                                                                )
                                                                .icon("icons/ant/blockquote.svg")
                                                                .selected(is_open)
                                                            })
                                                            .collect()
                                                    },
                                                )
                                                .icon("icons/ant/blockquote.svg"),
                                            );
                                        }
                                    }
                                    items
                                },
                            ));
                        strip.child(tabs_viewport).child(add_tab_control)
                    }),
            );

        self.window_drag_region(header, cx)
    }
}

impl Render for RightPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(raku) = self.raku.upgrade() else {
            return div().into_any_element();
        };
        let (width, host_ctx, snapshot, side_chat_tab_meta, share_ctx) = {
            let raku_ref = raku.read(cx);
            if !raku_ref.panels_sliding() {
                raku_ref
                    .remote_images
                    .borrow_mut()
                    .begin_frame(image_preview::ImageCacheSurface::RightPanel);
            }
            let (_, width) = raku_ref.effective_panel_widths(window);
            let host_ctx = raku_ref.right_panel_context();
            let snapshot = self.compute_root_snapshot(raku_ref, cx);
            let side_chat_tab_meta = self
                .surfaces
                .iter()
                .filter_map(|surface| {
                    if let RightPanelSurface::SideChat { id, .. } = surface {
                        Some((
                            *id,
                            (
                                raku_ref.side_chat_title(*id),
                                raku_ref.is_subagent_session(*id),
                            ),
                        ))
                    } else {
                        None
                    }
                })
                .collect::<HashMap<_, _>>();
            let share_ctx = Self::share_context_snapshot(raku_ref);
            (width, host_ctx, snapshot, side_chat_tab_meta, share_ctx)
        };
        self.last_root_snapshot = Some(snapshot);

        let theme = Theme::current(cx);
        let active_terminal_id = self
            .active_surface()
            .and_then(RightPanelSurface::terminal_id);
        if self.pending_terminal_focus == active_terminal_id
            && let Some(terminal_id) = active_terminal_id
            && let Some(terminal) = self.terminals.get(&terminal_id)
        {
            let focus_handle = terminal.read(cx).focus_handle(cx);
            window.focus(&focus_handle, cx);
            self.pending_terminal_focus = None;
        }

        let body = match self.active_surface().cloned() {
            None => self
                .render_right_panel_launcher(&host_ctx, cx)
                .into_any_element(),
            Some(RightPanelSurface::BackgroundWork { key, .. }) => raku.update(cx, |raku, cx| {
                raku.render_background_work_surface(&key, cx)
                    .into_any_element()
            }),
            Some(RightPanelSurface::Files) => self
                .render_files(
                    self.files_selected_path.clone(),
                    width,
                    &host_ctx,
                    window,
                    cx,
                )
                .into_any_element(),
            Some(RightPanelSurface::Diff) => self
                .render_right_panel_diff(width, &host_ctx, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::Context) => {
                raku.update(cx, |raku, cx| raku.render_context_surface(cx))
            }
            Some(RightPanelSurface::Terminal(terminal_id)) => self
                .terminals
                .get(&terminal_id)
                .cloned()
                .inspect(|terminal| {
                    terminal.update(cx, |terminal, _| terminal.set_panel_width(width));
                })
                .map(IntoElement::into_any_element)
                .unwrap_or_else(|| {
                    self.render_empty_message(
                        tr!("right_panel.terminal_unavailable"),
                        tr!("right_panel.terminal_unavailable_description"),
                        cx,
                    )
                    .into_any_element()
                }),
            Some(RightPanelSurface::File(path)) => self
                .render_files(Some(path), width, &host_ctx, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::AttachmentFile(attachment)) => self
                .render_right_panel_file(
                    attachment.editor_path(),
                    Some(attachment),
                    width,
                    &host_ctx,
                    window,
                    cx,
                )
                .into_any_element(),
            Some(RightPanelSurface::PastedText { id, name, text }) => self
                .render_pasted_text(id, &name, &text, &host_ctx, window, cx)
                .into_any_element(),
            Some(RightPanelSurface::SideChat { id, .. }) => {
                raku.update(cx, |raku, cx| raku.render_side_chat_surface(id, window, cx))
            }
            Some(RightPanelSurface::Browser(browser_id)) => {
                let browser = self.ensure_browser(browser_id, window, cx);
                if self
                    .pending_browser_focus
                    .take_if(|pending| *pending == browser_id)
                    .is_some()
                {
                    browser.update(cx, |view, cx| view.focus_default(window, cx));
                }
                browser.into_any_element()
            }
            Some(RightPanelSurface::Simulator(simulator_id)) => {
                let simulator = self.ensure_simulator(simulator_id, window, cx);
                if self
                    .pending_simulator_focus
                    .take_if(|pending| *pending == simulator_id)
                    .is_some()
                {
                    let focus = simulator.read(cx).focus_handle(cx);
                    window.focus(&focus, cx);
                }
                simulator.into_any_element()
            }
        };

        div()
            .id("right-panel")
            .track_focus(&self.panel_focus)
            .tab_stop(false)
            .w(px(width))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .min_w_0()
            .border_l_1()
            .border_color(theme.border_strong)
            .bg(theme.surface)
            .relative()
            .child(self.render_right_panel_header(&side_chat_tab_meta, &share_ctx, cx))
            .child(body)
            .child(self.render_resize_handle(
                "right-panel-resize-handle",
                PanelResizeTarget::RightPanel,
                cx,
            ))
            .into_any_element()
    }
}

impl Raku {
    pub(super) fn latest_review_turn_source(&self) -> Option<ReviewDiffSource> {
        let session = self.selected_session()?;
        session
            .turns
            .iter()
            .rev()
            .find(|turn| {
                turn.turn_count > 0
                    && turn
                        .checkpoint
                        .as_ref()
                        .is_some_and(|checkpoint| checkpoint.status == CheckpointStatus::Ready)
            })
            .map(|turn| ReviewDiffSource::LastTurn {
                session_id: session.id,
                turn_id: turn.id,
                turn_count: turn.turn_count,
            })
    }

    pub(super) fn right_panel_context(&self) -> RightPanelHostContext {
        RightPanelHostContext {
            selected_session: self.state.selected_session,
            workspace_path: self.selected_workspace_path().map(Path::to_path_buf),
            has_selected_project: self.selected_project().is_some(),
            markdown_preview: self.state.markdown_preview,
            render_math: self.state.render_math,
            code_font_size: self.state.code_font_size,
            transcript_markdown_metrics: self.transcript_markdown_metrics(MarkdownMetrics::BODY),
            mention_file_index: self.mention_file_index.clone(),
            mention_file_index_path: self.mention_file_index_path.clone(),
            mention_file_index_loading: self.mention_file_index_loading,
            latest_review_turn_source: self.latest_review_turn_source(),
            can_side_chat: self.side_chat_parent_session().is_some(),
            markdown_link_handler: self.markdown_link_handler.clone(),
        }
    }

    pub(super) fn apply_right_panel_effects(
        &mut self,
        effects: RightPanelEffects,
        cx: &mut Context<Self>,
    ) {
        if effects.is_empty() {
            return;
        }
        let old_width = self.right_panel_width;
        if let Some(tree_width_bits) = effects.widen_for_file_editor {
            self.right_panel_width = widened_panel_width_for_file_editor(
                self.right_panel_width,
                f32::from_bits(tree_width_bits),
            );
        }
        if effects.widen_for_review {
            self.right_panel_width = widened_panel_width_for_review(self.right_panel_width);
        }
        let width_changed = (self.right_panel_width - old_width).abs() > f32::EPSILON;
        let visibility_changed = effects
            .visible
            .is_some_and(|visible| visible != self.right_panel_visible);
        if let Some(visible) = effects.visible {
            self.set_right_panel_visible(visible, cx);
        }
        if width_changed && !visibility_changed {
            self.persist_panel_layout();
            cx.notify();
        }
        if effects.notify_transcript_pane && !visibility_changed && !width_changed {
            self.transcript_pane.update(cx, |_, cx| cx.notify());
        }
        if let Some(toast) = effects.toast {
            self.show_toast(toast);
            cx.notify();
        }
        if effects.refresh_composer_sources {
            self.refresh_composer_sources(cx);
        }
        if effects.surfaces_changed {
            self.invalidate_agent_completions();
            // The card of a run counts the tabs in the hidden panel.
            if !self.right_panel_visible
                && self
                    .state
                    .selected_session
                    .is_some_and(|session_id| self.is_automation_running(session_id))
            {
                cx.notify();
            }
        }
        for closed_id in effects.closed_surfaces {
            self.cancel_host_tools_for_surface(
                closed_id,
                None,
                host_tools::CancelDisposition::ReplyError {
                    code: "cancelled",
                    message: "Target surface was closed",
                },
            );
        }
    }

    pub(super) fn handle_right_panel_event(
        &mut self,
        event: &RightPanelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            RightPanelEvent::ApplyEffects(effects) => {
                self.apply_right_panel_effects(effects.clone(), cx);
            }
            RightPanelEvent::ToggleMarkdownPreview => {
                self.state.markdown_preview = !self.state.markdown_preview;
                self.save();
            }
            RightPanelEvent::BeginPanelResize { target, mouse_x } => {
                self.begin_panel_resize_at(*target, *mouse_x, window, cx);
            }
            RightPanelEvent::StagePickedElement {
                browser_id,
                element,
            } => {
                self.stage_picked_browser_element(*browser_id, element, cx);
            }
            RightPanelEvent::StageConsoleErrors {
                browser_id,
                url,
                title,
                entries,
            } => {
                self.stage_browser_console_errors(*browser_id, url, title, entries, cx);
            }
            RightPanelEvent::StageTerminalSelection {
                terminal_id,
                cwd,
                selected_text,
            } => {
                self.stage_terminal_selection(*terminal_id, cwd, selected_text, cx);
            }
            RightPanelEvent::StageFailedCommand {
                terminal_id,
                cwd,
                exit_code,
                output,
            } => {
                self.stage_terminal_failed_command(*terminal_id, cwd, *exit_code, output, cx);
            }
            RightPanelEvent::BrowserOriginChanged { browser_id, url } => {
                let suspended = self.right_panel.update(cx, |panel, cx| {
                    panel.suspend_browser_grants_on_origin_change(*browser_id, url.as_deref(), cx)
                });
                for caller_id in suspended {
                    self.cancel_host_tools_for_surface(
                        *browser_id,
                        Some(caller_id),
                        host_tools::CancelDisposition::ReplyError {
                            code: "not_attached",
                            message: "Browser navigated to another origin; live sharing suspended",
                        },
                    );
                }
                // Cancel any active non-agent calls on this tab whose pinned origin differs from the new destination.
                let new_origin = url.as_deref().and_then(crate::browser::url_origin_key);
                let cancelled = self.host_tools.cancel_matching(|_, _, item| {
                    item.pinned().is_some_and(|p| {
                        p.surface_id == *browser_id
                            && !p.agent_owned
                            && p.bound_origin != new_origin
                    })
                });
                self.apply_host_tool_cancel(
                    cancelled,
                    host_tools::CancelDisposition::ReplyError {
                        code: "not_attached",
                        message: "Browser navigated to another origin; live sharing suspended",
                    },
                );
            }
            RightPanelEvent::BrowserCommitted {
                browser_id,
                url,
                document_generation,
            } => {
                self.invalidate_browser_approvals(
                    *browser_id,
                    Some(url),
                    Some(*document_generation),
                );
            }
            RightPanelEvent::SimulatorDeviceChanged { simulator_id, udid } => {
                let cancelled = self.host_tools.cancel_matching(|_, _, item| {
                    item.pinned().is_some_and(|pinned| {
                        pinned.surface_id == *simulator_id && pinned.bound_origin != *udid
                    })
                });
                self.apply_host_tool_cancel(
                    cancelled,
                    host_tools::CancelDisposition::ReplyError {
                        code: "not_attached",
                        message: "The simulator tab now shows another device",
                    },
                );
            }
            RightPanelEvent::StageSimulatorScreenshot {
                simulator_id,
                filename,
                png,
            } => {
                self.stage_simulator_screenshot(*simulator_id, filename, png.clone(), cx);
            }
            RightPanelEvent::TerminalControlWithdrawn { callers } => {
                for caller in callers {
                    self.host_tools.withdraw_terminal_write_trust(*caller);
                }
            }
            RightPanelEvent::SurfaceGrantRevoked {
                surface_id,
                caller_session_id,
            } => {
                self.cancel_host_tools_for_surface(
                    *surface_id,
                    *caller_session_id,
                    host_tools::CancelDisposition::ReplyError {
                        code: "not_attached",
                        message: "Surface live sharing was revoked",
                    },
                );
            }
        }
    }

    pub(super) fn open_transcript_link(&mut self, target: &str, cx: &mut Context<Self>) -> bool {
        if side_chat::side_chat_link_target(target).is_some() {
            // Routed with a window by the markdown link handler.
            return true;
        }
        match files::transcript_link_route(target, self.selected_workspace_path()) {
            files::TranscriptLinkRoute::ProjectFile(relative_path) => {
                let host = self.right_panel_context();
                let effects = self.right_panel.update(cx, |panel, cx| {
                    let mut effects = panel.open_surface(RightPanelSurface::Files, &host, cx);
                    effects.merge(panel.open_right_panel_file(relative_path, &host, cx));
                    effects
                });
                self.apply_right_panel_effects(effects, cx);
            }
            files::TranscriptLinkRoute::Finder(path) => {
                crate::platform::reveal_in_file_manager(&path, cx);
            }
            files::TranscriptLinkRoute::External => return false,
        }
        true
    }

    /// Open a path a tool reported, from an activity in the transcript.
    ///
    /// Providers name a changed file however they like — absolute, or relative
    /// to the session's workspace — so resolve it before routing. Inside the
    /// workspace it opens in the file viewer; anywhere else it goes to the file
    /// manager, the same split a file link in the transcript takes.
    pub(super) fn open_activity_file(&mut self, path: &str, cx: &mut Context<Self>) {
        let path = Path::new(path.trim());
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(workspace) = self.selected_workspace_path() {
            workspace.join(path)
        } else {
            return;
        };
        self.open_transcript_link(&resolved.to_string_lossy(), cx);
    }

    pub(super) fn store_selected_right_panel_state(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.state.selected_session else {
            return;
        };
        let visible = self.right_panel_visible;
        self.right_panel.update(cx, |panel, _| {
            panel.store_session_state(session_id, visible)
        });
    }

    pub(super) fn restore_right_panel_state(&mut self, session_id: Uuid, cx: &mut Context<Self>) {
        let host = self.right_panel_context();
        let mut visible = false;
        let effects = self.right_panel.update(cx, |panel, cx| {
            panel.restore_session_state(session_id, &host, &mut visible, cx)
        });
        self.right_panel_visible = visible;
        self.state.right_panel_visible = visible;
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn remove_right_panel_session_state(
        &mut self,
        session_id: Uuid,
        cx: &mut Context<Self>,
    ) {
        let is_selected = self.state.selected_session == Some(session_id);
        self.right_panel.update(cx, |panel, _| {
            panel.remove_session_state(session_id, is_selected)
        });
        if is_selected {
            self.right_panel_visible = false;
            self.state.right_panel_visible = false;
        }
    }

    pub(super) fn remove_side_chat_right_panel_tabs(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.remove_side_chat_tabs(id, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn open_right_panel_surface(
        &mut self,
        surface: RightPanelSurface,
        cx: &mut Context<Self>,
    ) {
        let host = self.right_panel_context();
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.open_surface(surface, &host, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn open_turn_diff(&mut self, turn_id: Uuid, cx: &mut Context<Self>) {
        self.open_turn_diff_with_reveal(turn_id, None, cx);
    }

    /// Opens a turn's diff scrolled to one file. The diff loads off the UI
    /// thread, so the path is held until that snapshot lands.
    pub(super) fn open_turn_diff_file(
        &mut self,
        turn_id: Uuid,
        path: String,
        cx: &mut Context<Self>,
    ) {
        self.open_turn_diff_with_reveal(turn_id, Some(path), cx);
    }

    fn open_turn_diff_with_reveal(
        &mut self,
        turn_id: Uuid,
        reveal_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, turn_count)) = self.selected_session().and_then(|session| {
            session
                .turns
                .iter()
                .find(|turn| turn.id == turn_id)
                .map(|turn| (session.id, turn.turn_count))
        }) else {
            return;
        };
        let host = self.right_panel_context();
        let effects = self.right_panel.update(cx, |panel, cx| {
            panel.open_turn_diff(session_id, turn_id, turn_count, reveal_path, &host, cx)
        });
        self.apply_right_panel_effects(effects, cx);
    }

    /// Show a pasted text attachment in the right panel.
    ///
    /// The snippet's text travels with its chip, so this opens without an I/O
    /// pass; the read-only viewer is created on the surface's first render and
    /// kept per attachment, which is what lets a reopened tab keep its scroll
    /// position and text selection.
    pub(super) fn open_pasted_text(
        &mut self,
        id: Uuid,
        name: SharedString,
        text: SharedString,
        cx: &mut Context<Self>,
    ) {
        self.open_right_panel_surface(RightPanelSurface::PastedText { id, name, text }, cx);
    }

    pub(super) fn open_attachment_file(
        &mut self,
        attachment: AttachmentFile,
        cx: &mut Context<Self>,
    ) {
        self.open_right_panel_surface(RightPanelSurface::AttachmentFile(attachment), cx);
    }

    pub(super) fn close_right_panel_surface(&mut self, index: usize, cx: &mut Context<Self>) {
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.close_surface(index, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn close_window_or_right_panel_tab_action(
        &mut self,
        _: &CloseWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.right_panel_visible
            && let Some(active) = self.right_panel.read(cx).active_surface_index()
        {
            self.close_right_panel_surface(active, cx);
            if self.right_panel.read(cx).is_empty() {
                let focus_handle = self.composer_focus(cx);
                window.focus(&focus_handle, cx);
            }
        } else {
            crate::platform::hide_window(window);
        }
    }

    pub(super) fn save_right_panel_file_action(
        &mut self,
        _: &SaveFile,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = self.right_panel_context();
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.save_visible_file(&host, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn refresh_workspace_surfaces(&mut self, cx: &mut Context<Self>) {
        let host = self.right_panel_context();
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.refresh_workspace_surfaces(&host, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn reload_clean_right_panel_file_editors(&mut self, cx: &mut Context<Self>) {
        let host = self.right_panel_context();
        self.right_panel
            .update(cx, |panel, cx| panel.reload_clean_file_editors(&host, cx));
    }

    pub(super) fn ensure_right_panel_terminals(&mut self, cx: &mut Context<Self>) {
        let workspace_path = self.selected_workspace_path().map(Path::to_path_buf);
        self.right_panel.update(cx, |panel, cx| {
            panel.ensure_terminals(workspace_path.as_deref(), cx)
        });
    }

    pub(super) fn sync_right_panel_files_filter(&mut self, cx: &mut Context<Self>) {
        let host = self.right_panel_context();
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.sync_files_filter(&host, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    pub(super) fn set_right_panel_diff_source(
        &mut self,
        source: ReviewDiffSource,
        cx: &mut Context<Self>,
    ) {
        let host = self.right_panel_context();
        let effects = self
            .right_panel
            .update(cx, |panel, cx| panel.set_diff_source(source, &host, cx));
        self.apply_right_panel_effects(effects, cx);
    }

    /// Whether any GPUI overlay that could float above the right panel is
    /// open. The native webview always draws over GPUI, so while this holds
    /// the live page swaps for a frozen snapshot.
    fn any_overlay_open(&self, cx: &App) -> bool {
        self.menus.borrow().values().any(ContextMenuHandle::is_open)
            || self.command_palette.is_open()
            || self.task_switcher.is_open()
            || self.commit_dialog.is_some()
            || self.goal_dialog.is_some()
            || self.automation_dialog.is_some()
            || self.image_preview.is_some()
            || self.composer.read(cx).context_menu_open(cx)
            || self.right_panel.read(cx).any_native_view_overlay_open(cx)
    }

    /// Once per frame, from the very top of the app's render: push down to
    /// every browser and simulator whether its native view belongs on screen. This is the
    /// single authority — tab switches, panel toggles, session switches and
    /// overlay menus all funnel through here, so a webview
    /// can never linger over unrelated UI.
    pub(super) fn sync_native_views(&mut self, cx: &mut Context<Self>) {
        let panel = self.right_panel.read(cx);
        if !panel.has_browsers() && !panel.has_simulators() {
            return;
        }
        // With the scene overlay compositing GPUI's deferred draws above
        // native views, open menus never occlude the webview — the snapshot
        // swap is purely the fallback for a window where enabling it failed.
        let overlay_open = !self.scene_overlay_enabled && self.any_overlay_open(cx);
        let right_panel_visible = self.right_panel_visible;
        let sliding = self.right_panel_slide.is_some();
        self.right_panel.update(cx, |panel, cx| {
            panel.sync_browser_webviews(right_panel_visible, sliding, overlay_open, cx);
            panel.sync_simulators(right_panel_visible, sliding, overlay_open, cx);
        });
    }
}

/// The browser, terminal, and simulator tabs `caller` opened.
fn agent_tabs(
    surfaces: &[RightPanelSurface],
    surface_meta: &HashMap<Uuid, host_tools::SurfaceMetadata>,
    caller: Uuid,
) -> Vec<(Uuid, host_tools::PanelSurfaceKind)> {
    surfaces
        .iter()
        .filter_map(RightPanelSurface::shareable)
        .filter(|(id, _)| {
            surface_meta
                .get(id)
                .is_some_and(|meta| meta.is_owned_by(caller))
        })
        .collect()
}

fn detach_agent_terminals_in(
    surfaces: &[RightPanelSurface],
    surface_meta: &mut HashMap<Uuid, host_tools::SurfaceMetadata>,
    caller_session_id: Uuid,
) -> bool {
    let matching_ids: Vec<Uuid> = agent_tabs(surfaces, surface_meta, caller_session_id)
        .into_iter()
        .filter(|(_, kind)| *kind == host_tools::PanelSurfaceKind::Terminal)
        .map(|(id, _)| id)
        .collect();
    if matching_ids.is_empty() {
        return false;
    }
    for id in matching_ids {
        surface_meta.insert(id, host_tools::SurfaceMetadata::user());
    }
    true
}
