//! Daemon-owned task storage plus desktop preference/state serialization.
//!
//! Sessions and projects live in SQLite (`app.db`), app-managed UI state in
//! `state.json`, desktop preferences in `temp/app.json` for Debug or
//! `~/.raku/app.json` for Release, daemon preferences in
//! `~/.raku/settings.json`, and binary payloads in [`crate::blob_store`].
//! Of the configuration documents, only the desktop file is written here;
//! daemon settings cross the RPC boundary and are persisted by `raku-daemon`.
//!
//! A save writes only the rows whose contents changed, so a streaming turn
//! costs a few kilobytes no matter how much history exists. Fields the sidebar
//! sorts on are promoted to columns so listing sessions never has to
//! deserialize a transcript. The schema is defined in `db/schema.ts` and
//! applied by [`apply_migrations`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::blob_store::BlobStore;
use crate::i18n::AppLanguage;
use crate::model::{
    AgentSession, FavoriteModel, Message, MessageAttachment, MessageRole, Project, ProviderKind,
    RuntimeMode, SessionWorkspace, message_fingerprint, transcript_block_fingerprint,
};
use crate::theme::ThemePreference;
use raku_protocol::persistence::from_persisted_json;
pub use raku_protocol::persistence::{
    ComposerDraft, ComposerDraftAttachment, ComposerDraftChange, ComposerDraftKey,
    ComposerDraftTarget, ComposerDrafts, MessageSearchFilters, PromptActivity, SessionMessageMatch,
};

const STATE_VERSION: u32 = 5;
const APP_STATE_VERSION: u32 = 1;
const COMPOSER_DRAFTS_FILENAME: &str = "composer-drafts.json";
/// Uploading a blob and committing the reference are separate operations. A
/// sweep may reclaim abandoned payloads, but never ones a client could still
/// be handing off to a draft or task save.
const ASSET_SWEEP_GRACE_PERIOD: Duration = Duration::from_secs(60 * 60);

pub const DEFAULT_SIDEBAR_WIDTH: f32 = 252.0;
pub const DEFAULT_RIGHT_PANEL_WIDTH: f32 = 460.0;

fn default_sidebar_visibility() -> bool {
    true
}

fn default_right_panel_visibility() -> bool {
    false
}

fn default_provider() -> ProviderKind {
    ProviderKind::Codex
}

fn default_sidebar_width() -> f32 {
    DEFAULT_SIDEBAR_WIDTH
}

fn default_right_panel_width() -> f32 {
    DEFAULT_RIGHT_PANEL_WIDTH
}

/// Explicit trait choices remembered for one provider model.
///
/// Reasoning effort and service tier are model capabilities, so their option
/// ids must not leak into another provider merely because that provider uses
/// the same strings. Keeping the key beside the values lets the model picker
/// restore them when the user returns to the model that owns them.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RememberedModelTraits {
    provider: ProviderKind,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window: Option<String>,
}

/// Small, independently persisted composer state.
///
/// Session storage intentionally excludes blank sessions. Keeping drafts in a
/// separate atomic JSON document preserves that lifecycle and also lets the
/// app debounce writes onto the background executor without cloning the
/// transcript database state.
#[derive(Clone)]
pub struct ComposerDraftStore {
    path: PathBuf,
    latest_write: Arc<Mutex<u64>>,
}

impl ComposerDraftStore {
    pub fn for_state_path(state_path: &Path) -> Self {
        let directory = state_path.parent().unwrap_or_else(|| Path::new("."));
        Self {
            path: directory.join(COMPOSER_DRAFTS_FILENAME),
            latest_write: Arc::new(Mutex::new(0)),
        }
    }

    pub fn load(&self) -> io::Result<ComposerDrafts> {
        cleanup_stale_temp_files(&self.path, Duration::from_secs(3600));
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(ComposerDrafts::default());
            }
            Err(error) => return Err(error),
        };
        from_persisted_json(&bytes).map_err(to_io_error)
    }

    /// Write a complete snapshot atomically. Older background jobs become
    /// no-ops if a newer generation reached the store first.
    pub fn save(&self, drafts: ComposerDrafts, generation: u64) -> io::Result<()> {
        let data = serde_json::to_vec_pretty(&drafts).map_err(to_io_error)?;
        let mut latest_write = self.latest_write.lock();
        if generation < *latest_write {
            return Ok(());
        }
        write_bytes_atomically(&self.path, &data, true)?;
        *latest_write = generation;
        Ok(())
    }

    /// Apply only the drafts a client actually changed. The mutation and
    /// atomic file replacement share the same lock as legacy snapshot writes,
    /// so concurrent clients cannot clobber unrelated draft keys.
    pub fn apply_changes(&self, changes: Vec<ComposerDraftChange>) -> io::Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let mut latest_write = self.latest_write.lock();
        let mut drafts = self.load()?;
        let mut changed = false;
        for change in changes {
            let key = ComposerDraftKey::from(change.target);
            changed |= match change.draft {
                Some(draft) => drafts.set(key, draft),
                None => drafts.remove(key),
            };
        }
        if !changed {
            return Ok(());
        }
        let data = serde_json::to_vec_pretty(&drafts).map_err(to_io_error)?;
        write_bytes_atomically(&self.path, &data, true)?;
        *latest_write = latest_write.saturating_add(1);
        Ok(())
    }
}

pub(crate) fn write_bytes_atomically(
    path: &Path,
    data: &[u8],
    restrict_permissions: bool,
) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent)?;
    }
    let mut temporary_name = std::ffi::OsString::from(".");
    if let Some(file_name) = path.file_name().filter(|name| !name.is_empty()) {
        temporary_name.push(file_name);
    } else {
        temporary_name.push("file");
    }
    temporary_name.push(format!(".{}.tmp", Uuid::new_v4().simple()));
    let temporary = match parent {
        Some(parent) => parent.join(temporary_name),
        None => PathBuf::from(temporary_name),
    };
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if restrict_permissions {
        options.mode(0o600);
    }
    let write_result = (|| -> io::Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        if restrict_permissions {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

pub(crate) fn cleanup_stale_temp_files(path: &Path, max_age: Duration) {
    let Some(cutoff) = SystemTime::now().checked_sub(max_age) else {
        return;
    };
    cleanup_stale_temp_files_before(path, cutoff);
}

fn cleanup_stale_temp_files_before(path: &Path, cutoff: SystemTime) {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("file");
    let prefix = format!(".{file_name}.");
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix)
            || !name.ends_with(".tmp")
            || name.len() <= prefix.len() + ".tmp".len()
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file() && metadata.modified().is_ok_and(|modified| modified < cutoff) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Desktop-owned, user-editable configuration.
///
/// This deliberately excludes navigation, panel geometry, and other values
/// that the app changes as a side effect of ordinary use. Both builds keep it
/// at `~/.raku/app.json` without exposing app-managed state or daemon-owned
/// provider policy.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct AppSettings {
    pub favorite_models: Vec<FavoriteModel>,
    pub theme: ThemePreference,
    pub language: AppLanguage,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            favorite_models: Vec::new(),
            theme: ThemePreference::System,
            language: AppLanguage::default(),
        }
    }
}

/// App-managed state that should never appear in the user settings file.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct AppState {
    app_state_version: u32,
    #[serde(default)]
    selected_project: Option<Uuid>,
    #[serde(default)]
    selected_session: Option<Uuid>,
    #[serde(default = "default_provider")]
    last_provider: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_context_window: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    remembered_model_traits: Vec<RememberedModelTraits>,
    #[serde(default = "default_sidebar_visibility")]
    sidebar_visible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    projects_visible: Option<bool>,
    #[serde(default = "default_right_panel_visibility")]
    right_panel_visible: bool,
    #[serde(default = "default_sidebar_width")]
    sidebar_width: f32,
    #[serde(default = "default_right_panel_width")]
    right_panel_width: f32,
}

/// The complete in-memory model hydrated from settings, app state, and SQLite.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PersistedState {
    pub version: u32,
    pub projects: Vec<Project>,
    pub sessions: Vec<AgentSession>,
    pub selected_project: Option<Uuid>,
    pub selected_session: Option<Uuid>,
    pub last_provider: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_window: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remembered_model_traits: Vec<RememberedModelTraits>,
    #[serde(default)]
    pub favorite_models: Vec<FavoriteModel>,
    #[serde(default)]
    pub theme: ThemePreference,
    #[serde(default)]
    pub language: AppLanguage,
    #[serde(default = "default_sidebar_visibility")]
    pub sidebar_visible: bool,
    /// None defaults to showing the project list until the user toggles it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects_visible: Option<bool>,
    #[serde(default = "default_right_panel_visibility")]
    pub right_panel_visible: bool,
    #[serde(default = "default_sidebar_width")]
    pub sidebar_width: f32,
    #[serde(default = "default_right_panel_width")]
    pub right_panel_width: f32,
    /// Providers switched off for new sessions in the Providers settings.
    #[serde(default)]
    pub disabled_providers: Vec<ProviderKind>,
    /// Per-provider binary overrides from the Providers settings; empty means
    /// detect from PATH.
    #[serde(default)]
    pub provider_binary_overrides: HashMap<ProviderKind, String>,
    /// Custom system prompts per provider and model from the Providers
    /// settings. Daemon-owned, like the binary overrides.
    #[serde(default)]
    pub provider_system_prompts: HashMap<ProviderKind, raku_protocol::ProviderSystemPrompt>,
    /// Unknown daemon settings survive edits made by this desktop version.
    #[serde(skip)]
    daemon_settings_extra: BTreeMap<String, serde_json::Value>,
    /// Sessions changed since the last save.
    ///
    /// The app knows what it touched, so it says so rather than making the
    /// store rediscover it. Every `&mut AgentSession` is handed out by
    /// [`Self::session_mut`], which records the id here; a save then writes
    /// exactly these rows instead of re-serializing the whole history to work
    /// out what moved.
    #[serde(skip)]
    dirty_sessions: HashSet<Uuid>,
}

impl PersistedState {
    /// The only way to get a mutable session. Marks it for the next save.
    pub fn session_mut(&mut self, id: Uuid) -> Option<&mut AgentSession> {
        let session = self.sessions.iter_mut().find(|session| session.id == id)?;
        self.dirty_sessions.insert(id);
        Some(session)
    }

    /// Records a session as changed without borrowing it, for the few paths
    /// that mutate through a slice or add a session outright.
    pub fn mark_session_dirty(&mut self, id: Uuid) {
        self.dirty_sessions.insert(id);
    }

    pub fn push_session(&mut self, session: AgentSession) {
        self.dirty_sessions.insert(session.id);
        self.sessions.push(session);
    }

    /// Frees the resident transcripts of hydrated sessions that are persisted,
    /// unmodified, and not among the newest `keep` by `updated_at`.
    ///
    /// A daemon serving a long-lived agent session may otherwise adopt the
    /// full transcript of every session its clients have ever touched and hold
    /// them all in memory until it restarts. Hydration is a pure cache — every
    /// consumer reloads from the store when `detail_loaded` is false — so the
    /// daemon keeps only a small recency window resident. Pinned sessions
    /// (live runtimes) and dirty sessions (unsaved work) are never released.
    ///
    /// Returns the number of transcripts released.
    pub fn trim_idle_transcripts(&mut self, pinned: &HashSet<Uuid>, keep: usize) -> usize {
        let mut candidates = self
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(index, session)| {
                let has_transcript = !(session.messages.is_empty()
                    && session.transcript_blocks.is_empty()
                    && session.turns.is_empty()
                    && session.queued_messages.is_empty());
                if session.detail_loaded
                    && has_transcript
                    && !self.dirty_sessions.contains(&session.id)
                    && !pinned.contains(&session.id)
                {
                    Some((index, session.updated_at))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        if candidates.len() <= keep {
            return 0;
        }
        // Newest by `updated_at` first; stable order keeps ties deterministic.
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let mut released = 0;
        for (index, _) in candidates.into_iter().skip(keep) {
            self.sessions[index].release_transcript();
            released += 1;
        }
        released
    }

    pub fn empty() -> Self {
        Self {
            version: STATE_VERSION,
            projects: Vec::new(),
            sessions: Vec::new(),
            selected_project: None,
            selected_session: None,
            last_provider: ProviderKind::Codex,
            last_model: None,
            last_reasoning_effort: None,
            last_service_tier: None,
            last_context_window: None,
            remembered_model_traits: Vec::new(),
            favorite_models: Vec::new(),
            theme: ThemePreference::System,
            language: AppLanguage::default(),
            sidebar_visible: true,
            projects_visible: None,
            right_panel_visible: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            right_panel_width: DEFAULT_RIGHT_PANEL_WIDTH,
            disabled_providers: Vec::new(),
            provider_binary_overrides: HashMap::new(),
            provider_system_prompts: HashMap::new(),
            daemon_settings_extra: BTreeMap::new(),
            dirty_sessions: HashSet::new(),
        }
    }

    pub fn fresh(cwd: PathBuf) -> Self {
        let project = Project::from_path(cwd);
        let session = AgentSession::new(project.id, ProviderKind::Codex);
        Self {
            selected_project: Some(project.id),
            selected_session: Some(session.id),
            projects: vec![project],
            sessions: vec![session],
            ..Self::empty()
        }
    }

    pub fn new_session(&self, project_id: Uuid, provider: ProviderKind) -> AgentSession {
        let mut session = AgentSession::new(project_id, provider);
        if provider == self.last_provider {
            session.model.clone_from(&self.last_model);
            session
                .reasoning_effort
                .clone_from(&self.last_reasoning_effort);
            session.service_tier.clone_from(&self.last_service_tier);
            session.context_window.clone_from(&self.last_context_window);
        }
        session
    }

    pub fn remember_model_traits(
        &mut self,
        provider: ProviderKind,
        model: &str,
        reasoning_effort: Option<String>,
        service_tier: Option<String>,
        context_window: Option<String>,
    ) {
        let existing = self
            .remembered_model_traits
            .iter()
            .position(|traits| traits.provider == provider && traits.model == model);
        if reasoning_effort.is_none() && service_tier.is_none() && context_window.is_none() {
            if let Some(index) = existing {
                self.remembered_model_traits.remove(index);
            }
            return;
        }
        if let Some(index) = existing {
            let traits = &mut self.remembered_model_traits[index];
            traits.reasoning_effort = reasoning_effort;
            traits.service_tier = service_tier;
            traits.context_window = context_window;
        } else {
            self.remembered_model_traits.push(RememberedModelTraits {
                provider,
                model: model.to_owned(),
                reasoning_effort,
                service_tier,
                context_window,
            });
        }
    }

    pub fn model_traits_for(
        &self,
        provider: ProviderKind,
        model: &str,
    ) -> (Option<String>, Option<String>, Option<String>) {
        self.remembered_model_traits
            .iter()
            .find(|traits| traits.provider == provider && traits.model == model)
            .map(|traits| {
                (
                    traits.reasoning_effort.clone(),
                    traits.service_tier.clone(),
                    traits.context_window.clone(),
                )
            })
            .unwrap_or_default()
    }

    fn app_settings(&self) -> AppSettings {
        AppSettings {
            favorite_models: self.favorite_models.clone(),
            theme: self.theme,
            language: self.language,
        }
    }

    pub fn daemon_settings(&self) -> crate::DaemonSettings {
        crate::DaemonSettings {
            disabled_providers: self.disabled_providers.clone(),
            provider_binary_overrides: self.provider_binary_overrides.clone(),
            provider_system_prompts: self.provider_system_prompts.clone(),
            composer_predictions_enabled: false,
            extra: self.daemon_settings_extra.clone(),
        }
    }

    fn app_state(&self) -> AppState {
        AppState {
            app_state_version: APP_STATE_VERSION,
            selected_project: self.selected_project,
            selected_session: self.persistable_selected_session(),
            last_provider: self.last_provider,
            last_model: self.last_model.clone(),
            last_reasoning_effort: self.last_reasoning_effort.clone(),
            last_service_tier: self.last_service_tier.clone(),
            last_context_window: self.last_context_window.clone(),
            remembered_model_traits: self.remembered_model_traits.clone(),
            sidebar_visible: self.sidebar_visible,
            projects_visible: self.projects_visible,
            right_panel_visible: self.right_panel_visible,
            sidebar_width: self.sidebar_width,
            right_panel_width: self.right_panel_width,
        }
    }

    fn apply_app_settings(&mut self, settings: AppSettings) {
        self.favorite_models = settings.favorite_models;
        self.theme = settings.theme;
        self.language = settings.language;
    }

    pub fn apply_daemon_settings(&mut self, settings: crate::DaemonSettings) {
        self.disabled_providers = settings.disabled_providers;
        self.provider_binary_overrides = settings.provider_binary_overrides;
        self.provider_system_prompts = settings.provider_system_prompts;
        self.daemon_settings_extra = settings.extra;
    }

    fn apply_app_state(&mut self, app_state: AppState) {
        self.selected_project = app_state.selected_project;
        self.selected_session = app_state.selected_session;
        self.last_provider = app_state.last_provider;
        self.last_model = app_state.last_model;
        self.last_reasoning_effort = app_state.last_reasoning_effort;
        self.last_service_tier = app_state.last_service_tier;
        self.last_context_window = app_state.last_context_window;
        self.remembered_model_traits = app_state.remembered_model_traits;
        self.sidebar_visible = app_state.sidebar_visible;
        self.projects_visible = app_state.projects_visible;
        self.right_panel_visible = app_state.right_panel_visible;
        self.sidebar_width = app_state.sidebar_width;
        self.right_panel_width = app_state.right_panel_width;
    }

    /// A session only earns a row once it has started; drafts stay in memory.
    /// A draft selection is stored as no selection at all, so relaunching
    /// recreates a draft and lands on the new-session page the user quit from.
    fn persistable_selected_session(&self) -> Option<Uuid> {
        self.selected_session.filter(|selected| {
            self.sessions
                .iter()
                .any(|session| session.id == *selected && session.has_started())
        })
    }

    fn ensure_runtime_session(&mut self) {
        if self.selected_session.is_some_and(|selected_session| {
            self.sessions
                .iter()
                .any(|session| session.id == selected_session)
        }) {
            return;
        }
        self.selected_session = None;
        let Some(project_id) = self.selected_project.filter(|selected_project| {
            self.projects
                .iter()
                .any(|project| project.id == *selected_project)
        }) else {
            return;
        };
        let session = self.new_session(project_id, self.last_provider);
        self.selected_session = Some(session.id);
        self.sessions.push(session);
    }

    fn migrate_loaded(&mut self) {
        for session in &mut self.sessions {
            let checkpoint_totals_current = session.turns.iter().all(|turn| {
                turn.checkpoint
                    .as_ref()
                    .is_none_or(crate::model::Checkpoint::totals_are_current)
            });
            let before = (
                session.turns.len(),
                session.last_reply_at,
                session.provider_cursor.is_some(),
            );
            let removed_placeholders =
                crate::pi_session::remove_deepseek_tool_placeholders(session);
            session.migrate_legacy_state();
            session.backfill_last_reply_at();
            // Migration rewrote this session, so the stored row is stale.
            if removed_placeholders
                || !checkpoint_totals_current
                || before
                    != (
                        session.turns.len(),
                        session.last_reply_at,
                        session.provider_cursor.is_some(),
                    )
            {
                self.dirty_sessions.insert(session.id);
            }
        }
        self.version = STATE_VERSION;
        self.backfill_remembered_selection();
    }

    fn backfill_remembered_selection(&mut self) {
        let Some(session) = self
            .selected_session
            .and_then(|selected| self.sessions.iter().find(|session| session.id == selected))
            .cloned()
        else {
            return;
        };
        if self.last_model.is_none() {
            self.last_model = session.model;
        }
        if self.last_reasoning_effort.is_none() {
            self.last_reasoning_effort = session.reasoning_effort;
        }
        if self.last_service_tier.is_none() {
            self.last_service_tier = session.service_tier;
        }
        if self.last_context_window.is_none() {
            self.last_context_window = session.context_window;
        }
    }
}

/// Rewrites inline `data:` payloads into blob references, in place.
///
/// Done on the way to disk so a screenshot is written once and then dropped
/// from memory: the transcript keeps a short reference, and rendering loads the
/// file through GPUI's image cache instead of base64-decoding on every frame.
fn externalize_block_blobs(block: &mut crate::model::TranscriptBlock, blobs: &BlobStore) {
    for activity in &mut block.activities {
        for image in &mut activity.image_urls {
            if crate::blob_store::is_blob_reference(image) {
                continue;
            }
            let stored = blobs.store_data_url(image);
            if stored.len() < image.len() {
                *image = stored;
            }
        }
    }
}

fn externalize_blobs_with_hints<'a>(
    sessions: impl IntoIterator<Item = &'a mut AgentSession>,
    blobs: &BlobStore,
    delta_hints: &HashMap<Uuid, SessionDeltaHint>,
) {
    for session in sessions {
        if let Some(hint) = delta_hints.get(&session.id) {
            for &position in &hint.block_positions {
                if let Some(block) = session.transcript_blocks.get_mut(position) {
                    externalize_block_blobs(block, blobs);
                }
            }
        } else {
            for block in &mut session.transcript_blocks {
                externalize_block_blobs(block, blobs);
            }
        }
    }
}

/// Every blob reference named by any stored session.
///
/// Read from the database rather than from memory: a session that has not been
/// hydrated has an empty transcript in memory, and treating that as "owns no
/// images" would delete screenshots that are still in use.
fn live_blob_references(connection: &Connection) -> io::Result<HashSet<String>> {
    live_references(connection, crate::blob_store::BLOB_SCHEME)
}

fn live_attachment_references(connection: &Connection) -> io::Result<HashSet<String>> {
    live_references(connection, crate::attachments::ATTACHMENT_SCHEME)
}

fn live_references(connection: &Connection, scheme: &str) -> io::Result<HashSet<String>> {
    let mut statement = connection
        .prepare(
            "SELECT data FROM session_details
             UNION ALL
             SELECT data FROM transcript_blocks
             UNION ALL
             SELECT attachments FROM messages WHERE attachments != '[]'",
        )
        .map_err(to_io_error)?;
    let mut references = HashSet::new();
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(to_io_error)?;
    for data in rows.filter_map(Result::ok) {
        collect_references(&data, scheme, &mut references);
    }
    Ok(references)
}

/// Scanning raw JSON keeps blob retention independent of how deeply a
/// reference is nested in transcript or composer-draft metadata.
fn collect_blob_references(data: &str, references: &mut HashSet<String>) {
    collect_references(data, crate::blob_store::BLOB_SCHEME, references);
}

fn collect_attachment_references(data: &str, references: &mut HashSet<String>) {
    collect_references(data, crate::attachments::ATTACHMENT_SCHEME, references);
}

fn collect_references(data: &str, scheme: &str, references: &mut HashSet<String>) {
    let mut rest = data;
    while let Some(start) = rest.find(scheme) {
        rest = &rest[start..];
        let end = rest.find('"').unwrap_or(rest.len());
        references.insert(rest[..end].to_owned());
        rest = &rest[end..];
    }
}

fn fingerprint(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn to_io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

const SESSION_SEARCH_SNIPPET_CHARS: usize = 240;
/// Display-column budget before the matched phrase so CJK snippets keep the
/// keyword inside the palette's single-line viewport instead of pushing it off
/// the right edge.
const SESSION_SEARCH_CONTEXT_BEFORE_COLUMNS: usize = 28;
const SESSION_SEARCH_MAX_TERMS: usize = 16;

pub(crate) fn session_search_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for term in query.split_whitespace() {
        if seen.insert(term.to_lowercase()) {
            terms.push(term.to_owned());
            if terms.len() >= SESSION_SEARCH_MAX_TERMS {
                break;
            }
        }
    }
    terms
}

fn char_display_width(ch: char) -> usize {
    match ch as u32 {
        0x1100..=0x115F
        | 0x2329..=0x232A
        | 0x2E80..=0x303E
        | 0x3040..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE10..=0xFE19
        | 0xFE30..=0xFE6F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1FAFF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

fn find_snippet_match_byte(normalized: &str, query: &str) -> usize {
    // ASCII folding preserves UTF-8 byte offsets while covering the provider
    // and source-code text people search most often. Non-ASCII queries still
    // match exactly, including Simplified Chinese.
    let lowered = normalized.to_ascii_lowercase();
    let terms = session_search_terms(query);
    if terms.is_empty() {
        return 0;
    }
    let phrase = terms.join(" ").to_ascii_lowercase();
    if let Some(pos) = lowered.find(&phrase) {
        return pos;
    }
    terms
        .iter()
        .filter_map(|term| lowered.find(&term.to_ascii_lowercase()))
        .min()
        .unwrap_or(0)
}

pub(crate) fn build_session_search_snippet(text: &str, query: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars = normalized.chars().collect::<Vec<_>>();
    let char_count = chars.len();
    let match_byte = find_snippet_match_byte(&normalized, query);
    let match_char = normalized[..match_byte].chars().count();

    let mut start = match_char;
    let mut columns_before = 0usize;
    while start > 0 {
        let width = char_display_width(chars[start - 1]);
        if columns_before + width > SESSION_SEARCH_CONTEXT_BEFORE_COLUMNS {
            break;
        }
        columns_before += width;
        start -= 1;
    }
    if start == 0 && char_count <= SESSION_SEARCH_SNIPPET_CHARS {
        return normalized;
    }
    // Avoid starting an ASCII excerpt mid-word when a word boundary is nearby.
    if start > 0 && chars[start].is_ascii_alphanumeric() && chars[start - 1].is_ascii_alphanumeric()
    {
        if let Some(offset) = chars[start..match_char]
            .iter()
            .take(8)
            .position(|ch| ch.is_whitespace())
        {
            let next_start = start + offset + 1;
            if next_start < match_char {
                start = next_start;
            }
        }
    }

    let leading_ellipsis = start > 0;
    let body_chars = SESSION_SEARCH_SNIPPET_CHARS.saturating_sub(usize::from(leading_ellipsis) + 1);
    let end = (start + body_chars).min(char_count);
    let body = chars[start..end].iter().collect::<String>();
    format!(
        "{}{}{}",
        if leading_ellipsis { "…" } else { "" },
        body,
        if end < char_count { "…" } else { "" }
    )
}

fn extract_pasted_texts(attachments_json: &str) -> Vec<String> {
    if attachments_json == "[]" || !attachments_json.contains("\"pasted_text\"") {
        return Vec::new();
    }
    serde_json::from_str::<Vec<MessageAttachment>>(attachments_json)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|attachment| attachment.pasted_text)
        .filter(|text| !text.is_empty())
        .collect()
}

fn text_matches_all_terms(text: &str, lowered_terms: &[String]) -> bool {
    if lowered_terms.is_empty() {
        return false;
    }
    let lowered = text.to_lowercase();
    lowered_terms.iter().all(|term| lowered.contains(term))
}

fn text_matches_phrase(text: &str, lowered_phrase: &str) -> bool {
    !lowered_phrase.is_empty() && text.to_lowercase().contains(lowered_phrase)
}

pub(crate) fn select_session_search_snippet_source(
    content: &str,
    display_content: Option<&str>,
    attachments_json: &str,
    query: &str,
) -> String {
    let terms = session_search_terms(query);
    let lowered_terms = terms
        .iter()
        .map(|term| term.to_lowercase())
        .collect::<Vec<_>>();
    let lowered_phrase = lowered_terms.join(" ");
    let visible_content = display_content.filter(|text| !text.trim().is_empty());
    let pasted_texts = extract_pasted_texts(attachments_json);

    if query.is_empty() {
        return visible_content
            .or_else(|| pasted_texts.first().map(String::as_str))
            .unwrap_or(content)
            .to_owned();
    }
    let single_pieces = visible_content
        .into_iter()
        .chain(pasted_texts.iter().map(String::as_str))
        .chain(std::iter::once(content));
    if let Some(piece) = single_pieces
        .clone()
        .find(|piece| text_matches_phrase(piece, &lowered_phrase))
    {
        return piece.to_owned();
    }
    if let Some(piece) = single_pieces
        .into_iter()
        .find(|piece| text_matches_all_terms(piece, &lowered_terms))
    {
        return piece.to_owned();
    }

    let clean_base = visible_content.or_else(|| {
        display_content
            .is_none()
            .then_some(content)
            .filter(|text| !text.is_empty())
    });
    let clean_combined = clean_base
        .into_iter()
        .chain(pasted_texts.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    if text_matches_all_terms(&clean_combined, &lowered_terms) {
        return clean_combined;
    }

    std::iter::once(content)
        .filter(|text| !text.is_empty())
        .chain(pasted_texts.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keep the first hit close to the top of a preview, even in a long paste.
/// Indices are byte positions, rounded outwards for multibyte characters.
fn preview_excerpt(text: &str, query: &str, target: bool) -> String {
    let hit = if target && !query.is_empty() {
        find_snippet_match_byte(text, query)
    } else {
        0
    };
    let start = if hit > 480 {
        let context = text.floor_char_boundary(hit - 180);
        text[context..hit]
            .rfind('\n')
            .map_or(context, |i| context + i + 1)
    } else {
        0
    };
    let budget = if target { 8192 } else { 1024 };
    let end = text.floor_char_boundary((start + budget).min(text.len()));
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        &text[start..end],
        if end < text.len() { "…" } else { "" }
    )
}

fn search_session_messages(
    path: &Path,
    filters: MessageSearchFilters,
    query: &str,
    limit: usize,
) -> io::Result<Vec<SessionMessageMatch>> {
    let terms = session_search_terms(query);
    let saved = filters.bookmarks.is_some();
    if (terms.is_empty() && !saved) || limit == 0 {
        return Ok(Vec::new());
    }
    let normalized_phrase = terms.join(" ");

    // The writer uses WAL, so an independent read-only connection can scan
    // history without taking the StateStore mutex or delaying a streaming save.
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(to_io_error)?;
    let mut values = vec![rusqlite::types::Value::Text(normalized_phrase)];
    let mut restriction = String::new();
    if let Some(since) = filters.since {
        values.push(since.into());
        restriction.push_str(&format!(" AND messages.created_at >= ?{}", values.len()));
    }
    if let Some(before) = filters.before {
        values.push(before.into());
        restriction.push_str(&format!(" AND messages.created_at < ?{}", values.len()));
    }
    for (column, ids) in [
        ("sessions.project_id", filters.projects),
        ("messages.id", filters.bookmarks),
    ] {
        if let Some(ids) = ids {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            values.push(serde_json::to_string(&ids).map_err(to_io_error)?.into());
            restriction.push_str(&format!(
                " AND {column} IN (SELECT value FROM json_each(?{}))",
                values.len()
            ));
        }
    }
    // Bookmarks are individual messages, even when several belong to one task.
    let partition = if saved { "message_id" } else { "session_id" };
    let ordering = if saved {
        "created_at DESC, message_id"
    } else {
        "source_rank, phrase_rank, session_updated_at DESC, session_id"
    };
    let mut sql = format!(
        "WITH candidates AS (
             SELECT messages.id AS message_id, messages.session_id,
                    messages.role,
                    messages.content,
                    messages.display_content,
                    messages.attachments,
                    messages.created_at,
                    messages.position,
                    sessions.updated_at AS session_updated_at,
                    CASE
                        WHEN messages.attachments != '[]'
                         AND instr(messages.attachments, '\"pasted_text\"') > 0
                         AND json_valid(messages.attachments)
                        THEN (
                            SELECT group_concat(json_extract(att.value, '$.pasted_text'), char(10))
                              FROM json_each(messages.attachments) AS att
                             WHERE json_type(att.value, '$.pasted_text') = 'text'
                        )
                        ELSE NULL
                    END AS pasted_text
               FROM messages
               INNER JOIN sessions ON sessions.id = messages.session_id
              WHERE messages.streaming = 0
                -- Side chats and subagents are never listed as tasks;
                -- excluding them here keeps their copies of a task's
                -- text from using up the LIMIT.
                AND sessions.side_chat IS NULL
                AND sessions.subagent IS NULL
                AND sessions.group_member IS NULL
                AND messages.role IN ('user', 'assistant') {restriction}
         ),
         searchable AS (
             SELECT message_id, session_id,
                    role,
                    content,
                    display_content,
                    attachments,
                    created_at,
                    position,
                    session_updated_at,
                    CASE
                        WHEN pasted_text IS NOT NULL AND pasted_text != ''
                        THEN content || char(10) || pasted_text
                        ELSE content
                    END AS search_text
               FROM candidates
         ),
         ranked AS (
             SELECT message_id, session_id,
                    role,
                    content,
                    display_content,
                    attachments,
                    created_at,
                    session_updated_at,
                    CASE role WHEN 'user' THEN 0 ELSE 1 END AS source_rank,
                    CASE WHEN instr(lower(search_text), lower(?1)) > 0 THEN 0 ELSE 1 END AS phrase_rank,
                    ROW_NUMBER() OVER (
                        PARTITION BY {partition}
                        ORDER BY CASE role WHEN 'user' THEN 0 ELSE 1 END,
                                 CASE WHEN instr(lower(search_text), lower(?1)) > 0 THEN 0 ELSE 1 END,
                                 created_at DESC,
                                 position DESC
                    ) AS session_match_rank
               FROM searchable
              WHERE 1 = 1",
    );
    if terms.len() == 1 {
        sql.push_str("\n                AND instr(lower(search_text), lower(?1)) > 0");
    } else {
        for term in &terms {
            let param_index = values.len() + 1;
            sql.push_str(&format!(
                "\n                AND instr(lower(search_text), lower(?{param_index})) > 0"
            ));
            values.push(rusqlite::types::Value::Text(term.clone()));
        }
    }
    let limit_param = values.len() + 1;
    values.push(rusqlite::types::Value::Integer(
        i64::try_from(limit).unwrap_or(i64::MAX),
    ));
    sql.push_str(&format!(
        "
         )
         SELECT message_id, session_id, role, content, display_content, attachments
           FROM ranked
          WHERE session_match_rank = 1
          ORDER BY {ordering}
          LIMIT ?{limit_param} OFFSET ?"
    ));

    values.push(i64::try_from(filters.offset).unwrap_or(i64::MAX).into());
    let mut statement = connection.prepare(&sql).map_err(to_io_error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(values), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(to_io_error)?;

    let mut matches = Vec::new();
    for row in rows {
        let (message_id, session_id, role, content, display_content, attachments) =
            row.map_err(to_io_error)?;
        let Ok(message_id) = Uuid::parse_str(&message_id) else {
            continue;
        };
        let Ok(session_id) = Uuid::parse_str(&session_id) else {
            continue;
        };
        let source = match role.as_str() {
            "user" => MessageRole::User,
            "assistant" => MessageRole::Assistant,
            _ => continue,
        };
        let snippet_source = select_session_search_snippet_source(
            &content,
            display_content.as_deref(),
            &attachments,
            query,
        );
        matches.push(SessionMessageMatch {
            message_id,
            session_id,
            source,
            snippet: build_session_search_snippet(&snippet_source, query),
        });
    }
    Ok(matches)
}

include!(concat!(env!("OUT_DIR"), "/migrations.rs"));

const MIGRATIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS migrations (
         tag        TEXT PRIMARY KEY,
         applied_at INTEGER NOT NULL
     )";

/// Reject snapshots written by a newer schema before replacing live data.
pub(crate) fn validate_backup_schema(connection: &Connection) -> io::Result<()> {
    // Older development schemas left these records behind after their
    // migrations were replaced. They do not indicate a newer database.
    const HISTORICAL_TAGS: &[&str] = &["0003_model_comparisons", "0006_lazy_enchantress"];
    let mut statement = connection
        .prepare("SELECT tag FROM migrations")
        .map_err(to_io_error)?;
    let tags = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(to_io_error)?;
    for tag in tags {
        let tag = tag.map_err(to_io_error)?;
        if !MIGRATIONS.iter().any(|(known, _)| *known == tag)
            && !HISTORICAL_TAGS.contains(&tag.as_str())
        {
            return Err(io::Error::other(format!(
                "this backup requires a newer version of Raku (unknown migration: {tag})"
            )));
        }
    }
    Ok(())
}

/// Brings a database up to the latest schema.
///
/// Migrations are authored in `db/schema.ts` and generated by
/// `bun run db:generate`; `build.rs` embeds the resulting SQL in filename
/// order. Each one that is not already named in `migrations` runs in its own
/// transaction and is recorded, so applying is idempotent.
pub fn apply_migrations(connection: &Connection) -> io::Result<usize> {
    connection
        .execute_batch(MIGRATIONS_TABLE)
        .map_err(to_io_error)?;
    let mut applied = 0;
    for (tag, sql) in MIGRATIONS {
        let already_applied: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM migrations WHERE tag = ?1)",
                params![tag],
                |row| row.get(0),
            )
            .map_err(to_io_error)?;
        if already_applied {
            continue;
        }
        let transaction = connection.unchecked_transaction().map_err(to_io_error)?;
        transaction
            .execute_batch(sql)
            .map_err(|error| io::Error::other(format!("migration {tag} failed: {error}")))?;
        transaction
            .execute(
                "INSERT INTO migrations(tag, applied_at) VALUES(?1, ?2)",
                params![tag, crate::model::unix_time() as i64],
            )
            .map_err(to_io_error)?;
        transaction.commit().map_err(to_io_error)?;
        applied += 1;
    }
    Ok(applied)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SessionDeltaHint {
    pub message_positions: Vec<usize>,
    pub block_positions: Vec<usize>,
}

struct Storage {
    connection: Connection,
    /// Sessions known to have a row. Used to spot deletions and to catch a
    /// session that became persistable without being marked dirty.
    persisted_sessions: HashSet<Uuid>,
    /// Per session, the `(message id, fingerprint)` of each message row by
    /// position as this connection last wrote it, so saves write only changed
    /// rows and delta saves touch only modified positions.
    /// See [`write_messages`].
    written_messages: HashMap<Uuid, Vec<(Uuid, u64)>>,
    /// Per session, the fingerprint of each transcript-block row by position,
    /// as this connection last wrote it. See [`write_transcript_blocks`].
    written_blocks: HashMap<Uuid, Vec<u64>>,
    saved_projects: u64,
    saved_app_settings: u64,
    saved_app_state: u64,
}

pub struct StateStore {
    path: PathBuf,
    /// Client-local navigation and layout state stored beside the preview
    /// cache. It is never read by the daemon.
    app_state_path: PathBuf,
    /// Desktop-owned preferences. Debug stays isolated in the checkout while
    /// Release uses the explicit cross-client Raku configuration directory.
    app_settings_path: PathBuf,
    /// Read-only migration sources for the former combined settings document.
    legacy_settings_paths: Vec<PathBuf>,
    storage: Mutex<Option<Storage>>,
    blobs: Arc<BlobStore>,
    desktop_files: bool,
}

impl StateStore {
    /// Where the database lives.
    pub fn default_path() -> PathBuf {
        raku_protocol::identity::data_directory().join("app.db")
    }

    pub fn new(path: PathBuf) -> Self {
        let directory = path.parent().unwrap_or_else(|| Path::new(".")).to_owned();
        let configuration_directory = dirs::home_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(".raku");
        let (app_settings_path, legacy_settings_paths) = if cfg!(debug_assertions) {
            (
                directory.join("app.json"),
                vec![directory.join("settings.json")],
            )
        } else {
            (
                configuration_directory.join("app.json"),
                vec![configuration_directory.join("settings.json")],
            )
        };
        Self::with_settings_paths(path, app_settings_path, legacy_settings_paths)
    }

    /// Local database owner used inside `raku-daemon`. It never reads or
    /// writes desktop-only `app.json` or client navigation state.
    pub fn daemon(path: PathBuf) -> Self {
        let mut store = Self::new(path);
        store.desktop_files = false;
        store
    }

    fn with_settings_paths(
        path: PathBuf,
        app_settings_path: PathBuf,
        legacy_settings_paths: Vec<PathBuf>,
    ) -> Self {
        let directory = path.parent().unwrap_or_else(|| Path::new(".")).to_owned();
        let root = directory.join("blobs");
        let blobs = Arc::new(BlobStore::new(root));
        Self {
            app_state_path: directory.join("state.json"),
            app_settings_path,
            legacy_settings_paths,
            path,
            storage: Mutex::new(None),
            blobs,
            desktop_files: true,
        }
    }

    /// Fetch the matching row and its neighbors via messages_by_session.
    /// A title-only result previews the latest exchange. Missing anchors
    /// never silently redirect to the end of the conversation.
    pub fn session_preview(
        &self,
        session_id: Uuid,
        message_id: Option<Uuid>,
        query: &str,
    ) -> io::Result<Vec<raku_protocol::persistence::SessionPreviewMessage>> {
        let db = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(to_io_error)?;
        let mut statement = db
            .prepare(
                "WITH anchor AS (
                SELECT CASE WHEN ?2 IS NULL THEN
                    (SELECT max(position) FROM messages WHERE session_id = ?1
                     AND role IN ('user','assistant') AND streaming = 0)
                ELSE (SELECT position FROM messages WHERE id = ?2 AND session_id = ?1)
                END AS pos
            )
            SELECT id, role, created_at, coalesce(display_content, content), attachments
            FROM messages
            WHERE session_id = ?1 AND streaming = 0 AND role IN ('user','assistant')
              AND position BETWEEN (SELECT pos - 1 FROM anchor) AND (SELECT pos + 1 FROM anchor)
            ORDER BY position LIMIT 3",
            )
            .map_err(to_io_error)?;
        let mut rows = statement
            .query(params![
                session_id.to_string(),
                message_id.map(|id| id.to_string())
            ])
            .map_err(to_io_error)?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next().map_err(to_io_error)? {
            let id = Uuid::parse_str(&row.get::<_, String>(0).map_err(to_io_error)?)
                .map_err(to_io_error)?;
            let role = match row.get::<_, String>(1).map_err(to_io_error)?.as_str() {
                "user" => MessageRole::User,
                _ => MessageRole::Assistant,
            };
            let mut content = row.get::<_, String>(3).map_err(to_io_error)?;
            for paste in extract_pasted_texts(&row.get::<_, String>(4).map_err(to_io_error)?) {
                if !content.is_empty() {
                    content.push_str("\n\n");
                }
                content.push_str(&paste);
            }
            messages.push(raku_protocol::persistence::SessionPreviewMessage {
                id,
                role,
                created_at: row.get(2).map_err(to_io_error)?,
                text: preview_excerpt(
                    content.trim(),
                    query,
                    message_id.is_none_or(|target| target == id),
                ),
            });
        }
        if message_id.is_some_and(|target| !messages.iter().any(|m| m.id == target)) {
            messages.clear();
        }
        Ok(messages)
    }

    /// Builds a transcript-search job for the background executor.
    ///
    /// Constructing the job only clones the database path; opening SQLite and
    /// scanning message text happen when the returned closure runs off-thread.
    pub fn session_message_search(
        &self,
        filters: MessageSearchFilters,
        query: String,
        limit: usize,
    ) -> impl FnOnce() -> io::Result<Vec<SessionMessageMatch>> + Send + 'static {
        let path = self.path.clone();
        move || search_session_messages(&path, filters, &query, limit)
    }

    /// Count each session's prompts by time, for the activity calendar.
    ///
    /// A fork copies its source's messages, so prompts older than the session
    /// itself are left to the session they were sent in. Like message search,
    /// this reads through its own connection and never delays a save.
    pub fn prompt_activity(&self) -> io::Result<Vec<PromptActivity>> {
        let connection = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(to_io_error)?;
        let mut statement = connection
            .prepare(
                "SELECT messages.session_id, messages.created_at / ?1 * ?1 AS slice, COUNT(*)
                   FROM messages
                   INNER JOIN sessions ON sessions.id = messages.session_id
                  WHERE messages.role = 'user'
                    AND messages.created_at >= sessions.created_at
                  GROUP BY messages.session_id, slice",
            )
            .map_err(to_io_error)?;
        let rows = statement
            .query_map([PromptActivity::SLICE_SECONDS], |row| {
                Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(to_io_error)?;
        rows.map(|row| {
            let (session_id, at, prompts) = row.map_err(to_io_error)?;
            Ok(PromptActivity {
                session_id: Uuid::parse_str(&session_id).map_err(to_io_error)?,
                at,
                prompts,
            })
        })
        .collect()
    }

    pub fn blobs(&self) -> Arc<BlobStore> {
        Arc::clone(&self.blobs)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn open_connection(&self) -> io::Result<Connection> {
        self.open()
    }

    fn open(&self) -> io::Result<Connection> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(&self.path).map_err(to_io_error)?;
        // WAL keeps a streaming save from blocking on readers, and NORMAL
        // sync is the right durability trade for per-second UI state.
        connection
            .execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
            .map_err(to_io_error)?;
        apply_migrations(&connection)?;
        Ok(connection)
    }

    pub fn load_or_fresh(&self, cwd: PathBuf) -> PersistedState {
        let mut state = self.load().unwrap_or_else(|_| {
            if cwd.parent().is_none() {
                PersistedState::empty()
            } else {
                PersistedState::fresh(cwd)
            }
        });
        state.ensure_runtime_session();
        // The session that opens on launch is the one session whose transcript
        // is needed immediately; the rest stay as list rows until selected.
        if let Some(selected) = state.selected_session
            && let Some(session) = state
                .sessions
                .iter_mut()
                .find(|session| session.id == selected)
        {
            let _ = self.hydrate(session);
        }
        state
    }

    fn read_app_settings(&self) -> io::Result<Option<AppSettings>> {
        let source = match fs::read(&self.app_settings_path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut migrated = None;
                for path in &self.legacy_settings_paths {
                    match fs::read(path) {
                        Ok(bytes) => {
                            migrated = Some(bytes);
                            break;
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                migrated
            }
            Err(error) => return Err(error),
        };
        let Some(bytes) = source else {
            return Ok(None);
        };
        from_persisted_json(&bytes).map(Some).map_err(to_io_error)
    }

    fn read_app_state(&self) -> io::Result<Option<AppState>> {
        let Ok(bytes) = fs::read(&self.app_state_path) else {
            return Ok(None);
        };
        // `state.json` used to be the pre-SQLite all-in-one store. Requiring a
        // format-specific version key makes that document (and malformed
        // app-managed state) safely reset instead of being migrated.
        let Ok(app_state) = from_persisted_json::<AppState>(&bytes) else {
            return Ok(None);
        };
        if app_state.app_state_version != APP_STATE_VERSION {
            return Ok(None);
        }
        Ok(Some(app_state))
    }

    fn write_app_settings(&self, settings: &AppSettings) -> io::Result<()> {
        if let Some(parent) = self.app_settings_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_vec_pretty(settings).map_err(to_io_error)?;
        let temporary = self.app_settings_path.with_extension("json.tmp");
        fs::write(&temporary, data)?;
        fs::rename(temporary, &self.app_settings_path)
    }

    fn write_app_state(&self, app_state: &AppState) -> io::Result<()> {
        if let Some(parent) = self.app_state_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_vec_pretty(app_state).map_err(to_io_error)?;
        let temporary = self.app_state_path.with_extension("json.tmp");
        fs::write(&temporary, data)?;
        fs::rename(temporary, &self.app_state_path)
    }

    pub fn load(&self) -> io::Result<PersistedState> {
        let connection = self.open()?;
        let mut state = PersistedState::empty();

        // Missing JSON files mean defaults; the database remains the source of
        // truth for projects and sessions.
        let app_settings_missing = self.desktop_files && !self.app_settings_path.is_file();
        let app_settings = if self.desktop_files {
            self.read_app_settings()?
        } else {
            None
        };
        if let Some(settings) = app_settings {
            state.apply_app_settings(settings);
        }
        let app_state = if self.desktop_files {
            self.read_app_state()?
        } else {
            None
        };
        let app_state_missing = app_state.is_none();
        if let Some(app_state) = app_state {
            state.apply_app_state(app_state);
        }

        let mut projects = connection
            .prepare("SELECT id, name, path, created_at FROM projects ORDER BY position")
            .map_err(to_io_error)?;
        state.projects = projects
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(to_io_error)?
            .filter_map(Result::ok)
            .filter_map(|(id, name, path, created_at)| {
                Some(Project {
                    id: Uuid::parse_str(&id).ok()?,
                    name,
                    path: PathBuf::from(path),
                    created_at: created_at as u64,
                })
            })
            .collect();
        drop(projects);

        // Only the columns the session list needs. Transcripts and messages are
        // fetched per session by `hydrate`, so startup cost does not grow with
        // how much history exists.
        let mut sessions = connection
            .prepare(
                "SELECT id, project_id, title, auto_title, provider, model, status,
                        created_at, updated_at, last_reply_at, active_compaction, side_chat,
                        subagent, automation, group_chat, group_member
                 FROM sessions ORDER BY updated_at",
            )
            .map_err(to_io_error)?;
        let mut persisted_sessions = HashSet::new();
        state.sessions = sessions
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                    row.get::<_, Option<String>>(13)?,
                    row.get::<_, Option<String>>(14)?,
                    row.get::<_, Option<String>>(15)?,
                ))
            })
            .map_err(to_io_error)?
            .filter_map(Result::ok)
            .filter_map(|row| {
                let session = session_skeleton(row)?;
                persisted_sessions.insert(session.id);
                Some(session)
            })
            .collect();
        drop(sessions);

        state.migrate_loaded();
        let app_settings = state.app_settings();
        let app_settings_are_saved = !self.desktop_files
            || !app_settings_missing
            || self.write_app_settings(&app_settings).is_ok();
        let app_state = state.app_state();
        let app_state_is_saved = if !self.desktop_files {
            true
        } else if app_state_missing {
            // Create the app state file on first load. Failure must not
            // discard valid database state.
            self.write_app_state(&app_state).is_ok()
        } else {
            true
        };

        *self.storage.lock() = Some(Storage {
            connection,
            persisted_sessions,
            // A fresh connection has written nothing yet. Sessions loaded here
            // are skeletons anyway, so the first save of one is a full write.
            written_messages: HashMap::new(),
            written_blocks: HashMap::new(),
            saved_projects: 0,
            saved_app_settings: if app_settings_are_saved {
                fingerprint(&serde_json::to_string(&app_settings).map_err(to_io_error)?)
            } else {
                0
            },
            saved_app_state: if app_state_is_saved {
                fingerprint(&serde_json::to_string(&app_state).map_err(to_io_error)?)
            } else {
                0
            },
        });
        Ok(state)
    }

    /// Fills in a session's transcript, turns and messages.
    ///
    /// Startup loads only list columns, so this runs when a session is first
    /// selected. It reads one row plus that session's messages — cheap enough
    /// to do inline, and a no-op once the session is already loaded.
    pub fn hydrate(&self, session: &mut AgentSession) -> io::Result<()> {
        if session.detail_loaded {
            return Ok(());
        }
        let mut guard = self.storage.lock();
        if guard.is_none() {
            *guard = Some(Storage {
                connection: self.open()?,
                persisted_sessions: HashSet::new(),
                written_messages: HashMap::new(),
                written_blocks: HashMap::new(),
                saved_projects: 0,
                saved_app_settings: 0,
                saved_app_state: 0,
            });
        }
        let storage = guard.as_mut().expect("storage opened above");
        let id = session.id.to_string();

        let data: Option<String> = storage
            .connection
            .query_row(
                "SELECT data FROM session_details WHERE session_id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()
            .map_err(to_io_error)?;
        // A session with no row has nothing stored to load; it is already whole.
        let Some(data) = data else {
            storage.written_messages.remove(&session.id);
            storage.written_blocks.remove(&session.id);
            session.detail_loaded = true;
            return Ok(());
        };
        let stored = from_persisted_json::<AgentSession>(data.as_bytes()).map_err(to_io_error)?;
        // Blocks are rows now. A detail row that still carries them was last
        // written before that table existed (or by an older build since), so
        // its copy is the newer one; the next save moves it into rows.
        session.transcript_blocks = if stored.transcript_blocks.is_empty() {
            read_transcript_blocks(&storage.connection, &id)?
        } else {
            stored.transcript_blocks
        };
        session.turns = stored.turns;
        session.queued_messages = stored.queued_messages;
        session.workspace = stored.workspace;
        session.provider_cursor = stored.provider_cursor;
        session.runtime_mode = stored.runtime_mode;
        session.plan_mode = stored.plan_mode;
        session.reasoning_effort = stored.reasoning_effort;
        session.service_tier = stored.service_tier;
        session.context_window = stored.context_window;
        session.agent_preset = stored.agent_preset;
        session.available_commands = stored.available_commands;
        session.thread_goal = stored.thread_goal;
        session.context_usage = stored.context_usage;
        session.session_cost = stored.session_cost;
        session.context_usage_pending = stored.context_usage_pending;
        session.runtime_event_cursor = stored.runtime_event_cursor;
        // `active_compaction` and `automation` are list columns: the skeleton
        // already carries the current value, and a skeleton save never rewrites
        // this detail row, so the stored copy may be stale.

        let mut statement = storage
            .connection
            .prepare(
                "SELECT id, turn_id, role, content, display_content, attachments,
                        created_at, streaming, error, tokens, speaker, reply_to
                 FROM messages WHERE session_id = ?1 ORDER BY position",
            )
            .map_err(to_io_error)?;
        session.messages = statement
            .query_map(params![id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<String>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                ))
            })
            .map_err(to_io_error)?
            .filter_map(Result::ok)
            .filter_map(message_from_row)
            .collect();
        drop(statement);

        // Hydrate can skip unparseable rows or strip DeepSeek placeholders,
        // shifting in-memory positions relative to SQLite. Clear cached row
        // fingerprints so the next save performs a full reconciliation.
        storage.written_messages.remove(&session.id);
        storage.written_blocks.remove(&session.id);
        crate::pi_session::remove_deepseek_tool_placeholders(session);
        session.detail_loaded = true;
        Ok(())
    }

    /// Where a stored session works, without loading its transcript. `None`
    /// when nothing is stored for it.
    pub fn stored_workspace(&self, session_id: Uuid) -> io::Result<Option<SessionWorkspace>> {
        #[derive(serde::Deserialize)]
        struct Stored {
            #[serde(default)]
            workspace: SessionWorkspace,
        }
        let mut guard = self.storage.lock();
        if guard.is_none() {
            *guard = Some(Storage {
                connection: self.open()?,
                persisted_sessions: HashSet::new(),
                written_messages: HashMap::new(),
                written_blocks: HashMap::new(),
                saved_projects: 0,
                saved_app_settings: 0,
                saved_app_state: 0,
            });
        }
        let data: Option<String> = guard
            .as_ref()
            .expect("storage opened above")
            .connection
            .query_row(
                "SELECT data FROM session_details WHERE session_id = ?1",
                params![session_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(to_io_error)?;
        data.map(|data| from_persisted_json::<Stored>(data.as_bytes()))
            .transpose()
            .map(|stored| stored.map(|stored| stored.workspace))
            .map_err(to_io_error)
    }

    /// Returns `(provider, native_id)` pairs for every persisted session that
    /// holds a stored resume cursor, including unhydrated or evicted sessions.
    pub fn imported_provider_cursors(
        &self,
    ) -> io::Result<HashSet<(crate::model::ProviderKind, String)>> {
        let mut guard = self.storage.lock();
        if guard.is_none() {
            *guard = Some(Storage {
                connection: self.open()?,
                persisted_sessions: HashSet::new(),
                written_messages: HashMap::new(),
                written_blocks: HashMap::new(),
                saved_projects: 0,
                saved_app_settings: 0,
                saved_app_state: 0,
            });
        }
        let connection = &guard.as_ref().expect("storage opened above").connection;
        let mut statement = connection
            .prepare(
                "SELECT json_extract(data, '$.provider_cursor')
                 FROM session_details
                 WHERE json_extract(data, '$.provider_cursor') IS NOT NULL",
            )
            .map_err(to_io_error)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(to_io_error)?;
        let mut cursors = HashSet::new();
        for row in rows {
            let Ok(raw) = row else {
                continue;
            };
            if raw.is_empty() {
                continue;
            }
            if let Ok(cursor) =
                from_persisted_json::<crate::model::ProviderResumeCursor>(raw.as_bytes())
            {
                cursors.insert((cursor.provider(), cursor.native_id().to_owned()));
            }
        }
        Ok(cursors)
    }

    /// Persists whatever the app marked as changed, so a streaming turn writes
    /// one session row and a selection change writes no rows at all.
    pub fn save(&self, state: &mut PersistedState) -> io::Result<()> {
        self.save_with_hints(state, &HashMap::new())
    }

    /// Persists changed state using optional per-session modified positions so
    /// validated delta saves avoid re-hashing unchanged messages and blocks.
    pub(crate) fn save_with_hints(
        &self,
        state: &mut PersistedState,
        delta_hints: &HashMap<Uuid, SessionDeltaHint>,
    ) -> io::Result<()> {
        // Only changed sessions can hold a new inline payload, so the blob walk
        // follows the same set rather than every transcript on every save.
        let dirty = state.dirty_sessions.clone();
        externalize_blobs_with_hints(
            state
                .sessions
                .iter_mut()
                .filter(|session| dirty.contains(&session.id)),
            &self.blobs,
            delta_hints,
        );

        let mut guard = self.storage.lock();
        if guard.is_none() {
            *guard = Some(Storage {
                connection: self.open()?,
                persisted_sessions: HashSet::new(),
                written_messages: HashMap::new(),
                written_blocks: HashMap::new(),
                saved_projects: 0,
                saved_app_settings: 0,
                saved_app_state: 0,
            });
        }
        let storage = guard.as_mut().expect("storage opened above");

        if self.desktop_files {
            let app_settings = state.app_settings();
            let app_settings_fingerprint =
                fingerprint(&serde_json::to_string(&app_settings).map_err(to_io_error)?);
            if app_settings_fingerprint != storage.saved_app_settings {
                self.write_app_settings(&app_settings)?;
                storage.saved_app_settings = app_settings_fingerprint;
            }

            let app_state = state.app_state();
            let app_state_fingerprint =
                fingerprint(&serde_json::to_string(&app_state).map_err(to_io_error)?);
            if app_state_fingerprint != storage.saved_app_state {
                self.write_app_state(&app_state)?;
                storage.saved_app_state = app_state_fingerprint;
            }
        }

        let transaction = storage
            .connection
            .unchecked_transaction()
            .map_err(to_io_error)?;

        let projects = serde_json::to_string(&state.projects).map_err(to_io_error)?;
        let projects_fingerprint = fingerprint(&projects);
        let mut next_saved_projects = None;
        if projects_fingerprint != storage.saved_projects {
            transaction
                .execute("DELETE FROM projects", [])
                .map_err(to_io_error)?;
            for (position, project) in state.projects.iter().enumerate() {
                transaction
                    .execute(
                        INSERT_PROJECT,
                        params![
                            project.id.to_string(),
                            project.name,
                            project.path.to_string_lossy(),
                            position as i64,
                            project.created_at as i64
                        ],
                    )
                    .map_err(to_io_error)?;
            }
            next_saved_projects = Some(projects_fingerprint);
        }

        // Only sessions the app reported as changed are written. A draft that
        // has not started yet owns no row, so it counts as removed until it does.
        let mut live = HashSet::with_capacity(state.sessions.len());
        // Applied only after the commit below, so a transaction that rolls back
        // does not leave this connection believing rows it never wrote are on
        // disk — which would make the next save skip them for good.
        let mut newly_persisted = Vec::new();
        let mut written_messages = Vec::new();
        let mut written_blocks = Vec::new();
        for session in state
            .sessions
            .iter_mut()
            .filter(|session| session.has_started())
        {
            live.insert(session.id);
            // A skeleton's empty transcript means "not fetched", not "empty".
            // Its promoted list columns may still have changed (for example,
            // an inactive sidebar row was renamed), so update only those and
            // leave the detail and message rows untouched.
            if !session.detail_loaded {
                if state.dirty_sessions.contains(&session.id) {
                    transaction
                        .execute(
                            UPSERT_SESSION,
                            rusqlite::params_from_iter(session_params(session)),
                        )
                        .map_err(to_io_error)?;
                    newly_persisted.push(session.id);
                }
                continue;
            }
            if !state.dirty_sessions.contains(&session.id)
                && storage.persisted_sessions.contains(&session.id)
            {
                continue;
            }
            let data = session_data(session)?;
            transaction
                .execute(
                    UPSERT_SESSION,
                    rusqlite::params_from_iter(session_params(session)),
                )
                .map_err(to_io_error)?;
            transaction
                .execute(UPSERT_SESSION_DETAIL, params![session.id.to_string(), data])
                .map_err(to_io_error)?;
            let hint = delta_hints.get(&session.id);
            written_messages.push((
                session.id,
                write_messages(
                    &transaction,
                    session,
                    storage.written_messages.get(&session.id).map(Vec::as_slice),
                    hint,
                )?,
            ));
            written_blocks.push((
                session.id,
                write_transcript_blocks(
                    &transaction,
                    session,
                    storage.written_blocks.get(&session.id).map(Vec::as_slice),
                    hint,
                )?,
            ));
            newly_persisted.push(session.id);
        }

        let removed = storage
            .persisted_sessions
            .iter()
            .copied()
            .filter(|id| !live.contains(id))
            .collect::<Vec<_>>();
        for &id in &removed {
            let key = id.to_string();
            transaction
                .execute("DELETE FROM sessions WHERE id = ?1", params![key])
                .map_err(to_io_error)?;
            transaction
                .execute(
                    "DELETE FROM session_details WHERE session_id = ?1",
                    params![key],
                )
                .map_err(to_io_error)?;
            transaction
                .execute("DELETE FROM messages WHERE session_id = ?1", params![key])
                .map_err(to_io_error)?;
            transaction
                .execute(
                    "DELETE FROM transcript_blocks WHERE session_id = ?1",
                    params![key],
                )
                .map_err(to_io_error)?;
        }

        transaction.commit().map_err(to_io_error)?;
        // Now that the rows are durable, and not before.
        if let Some(projects_fingerprint) = next_saved_projects {
            storage.saved_projects = projects_fingerprint;
        }
        for session_id in newly_persisted {
            storage.persisted_sessions.insert(session_id);
        }
        for id in removed {
            storage.persisted_sessions.remove(&id);
            storage.written_messages.remove(&id);
            storage.written_blocks.remove(&id);
        }
        for (session_id, fingerprints) in written_messages {
            storage.written_messages.insert(session_id, fingerprints);
        }
        for (session_id, fingerprints) in written_blocks {
            storage.written_blocks.insert(session_id, fingerprints);
        }
        state.dirty_sessions.clear();
        Ok(())
    }

    /// Builds a blob sweep.
    ///
    /// Both halves are filesystem and database work, so the whole thing runs on
    /// a background executor; it opens its own connection rather than borrowing
    /// the store's.
    pub fn blob_sweep(&self) -> impl FnOnce() + Send + 'static {
        let blobs = Arc::clone(&self.blobs);
        let path = self.path.clone();
        let attachments_root = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("attachments");
        let drafts_path = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(COMPOSER_DRAFTS_FILENAME);
        move || {
            let cutoff = SystemTime::now()
                .checked_sub(ASSET_SWEEP_GRACE_PERIOD)
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let Ok(connection) = Connection::open(&path) else {
                return;
            };
            let Ok(mut live) = live_blob_references(&connection) else {
                return;
            };
            if let Ok(drafts) = fs::read_to_string(drafts_path) {
                collect_blob_references(&drafts, &mut live);
            }
            let _ = blobs.retain_unreferenced_older_than(&live, cutoff);
            let Ok(mut live_attachments) = live_attachment_references(&connection) else {
                return;
            };
            if let Ok(drafts) = fs::read_to_string(
                path.parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(COMPOSER_DRAFTS_FILENAME),
            ) {
                collect_attachment_references(&drafts, &mut live_attachments);
            }
            let _ = crate::attachments::AttachmentStore::new(attachments_root)
                .retain_unreferenced_older_than(&live_attachments, cutoff);
        }
    }
}

type SessionColumns = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    String,
    i64,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Builds a list-only session from its columns. `messages`,
/// `transcript_blocks` and `turns` stay empty until [`StateStore::hydrate`].
///
/// Built field by field rather than through `AgentSession::new`, which would
/// spend a random-number syscall per row on an id that is then overwritten.
fn session_skeleton(row: SessionColumns) -> Option<AgentSession> {
    let (
        id,
        project_id,
        title,
        auto_title,
        provider,
        model,
        status,
        created_at,
        updated_at,
        last_reply_at,
        active_compaction,
        side_chat,
        subagent,
        automation,
        group_chat,
        group_member,
    ) = row;
    Some(AgentSession {
        id: Uuid::parse_str(&id).ok()?,
        title,
        auto_title,
        project_id: Uuid::parse_str(&project_id).ok()?,
        workspace: SessionWorkspace::Local,
        provider: serde_json::from_value(serde_json::Value::String(provider)).ok()?,
        model,
        // Hydration replaces these; the list never reads them.
        runtime_mode: RuntimeMode::default(),
        plan_mode: false,
        reasoning_effort: None,
        service_tier: None,
        context_window: None,
        agent_preset: None,
        status: serde_json::from_value(serde_json::Value::String(status)).ok()?,
        created_at: created_at as u64,
        updated_at: updated_at as u64,
        last_reply_at: last_reply_at.map(|at| at as u64),
        provider_cursor: None,
        available_commands: Vec::new(),
        thread_goal: None,
        context_usage: None,
        session_cost: None,
        active_compaction,
        context_usage_pending: false,
        runtime_event_cursor: None,
        side_chat: side_chat.and_then(|json| serde_json::from_str(&json).ok()),
        subagent: subagent.and_then(|json| serde_json::from_str(&json).ok()),
        automation: automation.and_then(|json| serde_json::from_str(&json).ok()),
        group_chat: group_chat.and_then(|json| serde_json::from_str(&json).ok()),
        group_member: group_member.and_then(|json| serde_json::from_str(&json).ok()),
        provider_session_id: None,
        messages: Vec::new(),
        transcript_blocks: Vec::new(),
        turns: Vec::new(),
        queued_messages: Vec::new(),
        detail_loaded: false,
    })
}

type MessageColumns = (
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    i64,
    i64,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
);

fn message_from_row(row: MessageColumns) -> Option<Message> {
    let (
        id,
        turn_id,
        role,
        content,
        display_content,
        attachments,
        created_at,
        streaming,
        error,
        tokens,
        speaker,
        reply_to,
    ) = row;
    Some(Message {
        id: Uuid::parse_str(&id).ok()?,
        turn_id: turn_id.as_deref().and_then(|id| Uuid::parse_str(id).ok()),
        role: serde_json::from_value(serde_json::Value::String(role)).ok()?,
        content,
        display_content,
        attachments: serde_json::from_str::<Vec<MessageAttachment>>(&attachments)
            .unwrap_or_default(),
        tokens: serde_json::from_str(&tokens).unwrap_or_default(),
        created_at: created_at as u64,
        streaming: streaming != 0,
        error: error.and_then(|error| serde_json::from_str(&error).ok()),
        speaker: speaker.and_then(|speaker| serde_json::from_str(&speaker).ok()),
        reply_to: reply_to.and_then(|reply| serde_json::from_str(&reply).ok()),
    })
}

/// The session as JSON, without its messages and transcript blocks.
///
/// Those are rows in `messages` and `transcript_blocks` instead, so there is
/// no copy in `data` that could go stale — and no transcript-sized document to
/// rewrite on every save. Both lists are lifted out before serializing rather
/// than stripped afterwards, so the cost follows what is left, not the history.
fn session_data(session: &mut AgentSession) -> io::Result<String> {
    let messages = std::mem::take(&mut session.messages);
    let transcript_blocks = std::mem::take(&mut session.transcript_blocks);
    let value = serde_json::to_value(&*session);
    session.messages = messages;
    session.transcript_blocks = transcript_blocks;
    let mut value = value.map_err(to_io_error)?;
    if let Some(object) = value.as_object_mut() {
        object.remove("messages");
        object.remove("transcript_blocks");
    }
    serde_json::to_string(&value).map_err(to_io_error)
}

const UPSERT_TRANSCRIPT_BLOCK: &str = "INSERT INTO transcript_blocks(session_id, position, data)
     VALUES(?1, ?2, ?3)
     ON CONFLICT(session_id, position) DO UPDATE SET data = excluded.data";

/// Writes the transcript blocks whose stored row would actually differ.
///
/// Blocks are nearly all of a long session's bytes — megabytes of tool output
/// and diffs — and a streaming turn only ever changes the last one or two.
/// `written` is what this connection last stored for the session, by
/// position; `None` means nothing yet, which makes the save a full
/// replacement so rows from an earlier layout or connection cannot linger.
/// Returns the fingerprints to remember, which the caller installs only once
/// the transaction commits.
fn upsert_transcript_block_row(
    transaction: &Connection,
    session_id: &str,
    position: usize,
    block: &crate::model::TranscriptBlock,
) -> io::Result<()> {
    let data = serde_json::to_string(block).map_err(to_io_error)?;
    transaction
        .execute(
            UPSERT_TRANSCRIPT_BLOCK,
            params![session_id, position as i64, data],
        )
        .map_err(to_io_error)?;
    Ok(())
}

fn write_transcript_blocks(
    transaction: &Connection,
    session: &AgentSession,
    written: Option<&[u64]>,
    hint: Option<&SessionDeltaHint>,
) -> io::Result<Vec<u64>> {
    let session_id = session.id.to_string();
    if let (Some(prev), Some(hint)) = (written, hint) {
        let len = session.transcript_blocks.len();
        let mut current = prev.to_vec();
        current.truncate(len);
        current.resize(len, 0);
        for &position in &hint.block_positions {
            let Some(block) = session.transcript_blocks.get(position) else {
                continue;
            };
            let fingerprint = transcript_block_fingerprint(block);
            current[position] = fingerprint;
            if prev.get(position) == Some(&fingerprint) {
                continue;
            }
            upsert_transcript_block_row(transaction, &session_id, position, block)?;
        }
        if prev.len() > len {
            transaction
                .execute(
                    "DELETE FROM transcript_blocks WHERE session_id = ?1 AND position >= ?2",
                    params![session_id, len as i64],
                )
                .map_err(to_io_error)?;
        }
        return Ok(current);
    }

    if written.is_none() {
        transaction
            .execute(
                "DELETE FROM transcript_blocks WHERE session_id = ?1",
                params![session_id],
            )
            .map_err(to_io_error)?;
    }
    let prev = written.unwrap_or_default();
    let mut current = Vec::with_capacity(session.transcript_blocks.len());
    for (position, block) in session.transcript_blocks.iter().enumerate() {
        let fingerprint = transcript_block_fingerprint(block);
        current.push(fingerprint);
        if prev.get(position) == Some(&fingerprint) {
            continue;
        }
        upsert_transcript_block_row(transaction, &session_id, position, block)?;
    }
    if prev.len() > current.len() {
        transaction
            .execute(
                "DELETE FROM transcript_blocks WHERE session_id = ?1 AND position >= ?2",
                params![session_id, current.len() as i64],
            )
            .map_err(to_io_error)?;
    }
    Ok(current)
}

fn read_transcript_blocks(
    connection: &Connection,
    session_id: &str,
) -> io::Result<Vec<crate::model::TranscriptBlock>> {
    let mut statement = connection
        .prepare("SELECT data FROM transcript_blocks WHERE session_id = ?1 ORDER BY position")
        .map_err(to_io_error)?;
    let rows = statement
        .query_map(params![session_id], |row| row.get::<_, String>(0))
        .map_err(to_io_error)?;
    let mut blocks = Vec::new();
    for data in rows {
        let data = data.map_err(to_io_error)?;
        blocks.push(from_persisted_json(data.as_bytes()).map_err(to_io_error)?);
    }
    Ok(blocks)
}

const UPSERT_MESSAGE: &str = "INSERT INTO messages(
         id, session_id, turn_id, position, role, content, display_content,
         attachments, created_at, streaming, error, tokens, speaker, reply_to
     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
     ON CONFLICT(id) DO UPDATE SET
         session_id = excluded.session_id,
         turn_id    = excluded.turn_id,
         position   = excluded.position,
         role       = excluded.role,
         content    = excluded.content,
         display_content = excluded.display_content,
         attachments = excluded.attachments,
         created_at = excluded.created_at,
         streaming  = excluded.streaming,
         error      = excluded.error,
         tokens     = excluded.tokens,
         speaker    = excluded.speaker,
         reply_to   = excluded.reply_to";

fn upsert_message_row(
    transaction: &Connection,
    session_id: &str,
    position: usize,
    message: &Message,
) -> io::Result<()> {
    use rusqlite::types::Value;
    let attachments = if message.attachments.is_empty() {
        "[]".to_owned()
    } else {
        serde_json::to_string(&message.attachments).map_err(to_io_error)?
    };
    transaction
        .execute(
            UPSERT_MESSAGE,
            rusqlite::params_from_iter([
                Value::Text(message.id.to_string()),
                Value::Text(session_id.to_owned()),
                message
                    .turn_id
                    .map_or(Value::Null, |id| Value::Text(id.to_string())),
                Value::Integer(position as i64),
                Value::Text(tag_of(message.role)),
                Value::Text(message.content.clone()),
                message
                    .display_content
                    .clone()
                    .map_or(Value::Null, Value::Text),
                Value::Text(attachments),
                Value::Integer(message.created_at as i64),
                Value::Integer(i64::from(message.streaming)),
                message
                    .error
                    .as_ref()
                    .and_then(|error| serde_json::to_string(error).ok())
                    .map_or(Value::Null, Value::Text),
                Value::Text(serde_json::to_string(&message.tokens).map_err(to_io_error)?),
                message
                    .speaker
                    .as_ref()
                    .and_then(|speaker| serde_json::to_string(speaker).ok())
                    .map_or(Value::Null, Value::Text),
                message
                    .reply_to
                    .as_ref()
                    .and_then(|reply| serde_json::to_string(reply).ok())
                    .map_or(Value::Null, Value::Text),
            ]),
        )
        .map_err(to_io_error)?;
    Ok(())
}

/// Writes only the message rows whose content or position changed.
///
/// With a validated `hint` and prior connection state `written`, skips scanning
/// unchanged history altogether; replaced message IDs at modified positions are
/// removed so primary-key rows cannot linger beside their replacements.
fn write_messages(
    transaction: &Connection,
    session: &AgentSession,
    written: Option<&[(Uuid, u64)]>,
    hint: Option<&SessionDeltaHint>,
) -> io::Result<Vec<(Uuid, u64)>> {
    let session_id = session.id.to_string();
    if let (Some(prev), Some(hint)) = (written, hint) {
        let len = session.messages.len();
        let mut current = prev.to_vec();
        current.truncate(len);
        current.resize(len, (Uuid::nil(), 0));
        for &position in &hint.message_positions {
            let Some(message) = session.messages.get(position) else {
                continue;
            };
            if let Some(&(old_id, _)) = prev.get(position)
                && !old_id.is_nil()
                && old_id != message.id
                && !session
                    .messages
                    .iter()
                    .any(|candidate| candidate.id == old_id)
            {
                transaction
                    .execute(
                        "DELETE FROM messages WHERE id = ?1",
                        params![old_id.to_string()],
                    )
                    .map_err(to_io_error)?;
            }
            let fp = message_fingerprint(message, position);
            current[position] = (message.id, fp);
            if prev.get(position) == Some(&(message.id, fp)) {
                continue;
            }
            upsert_message_row(transaction, &session_id, position, message)?;
        }
        if prev.len() > len {
            transaction
                .execute(
                    "DELETE FROM messages WHERE session_id = ?1 AND position >= ?2",
                    params![session_id, len as i64],
                )
                .map_err(to_io_error)?;
        }
        return Ok(current);
    }

    match written {
        None => {
            // The first save on this connection is a full replacement. Loading
            // may have removed provider filler from the middle of the transcript;
            // deleting only the old tail would leave those rows at reused positions.
            transaction
                .execute(
                    "DELETE FROM messages WHERE session_id = ?1",
                    params![session_id],
                )
                .map_err(to_io_error)?;
        }
        Some(prev) => {
            let live_ids: HashSet<Uuid> = session.messages.iter().map(|m| m.id).collect();
            for &(old_id, _) in prev {
                if !old_id.is_nil() && !live_ids.contains(&old_id) {
                    transaction
                        .execute(
                            "DELETE FROM messages WHERE id = ?1",
                            params![old_id.to_string()],
                        )
                        .map_err(to_io_error)?;
                }
            }
        }
    }
    let prev = written.unwrap_or_default();
    let mut current = Vec::with_capacity(session.messages.len());
    for (position, message) in session.messages.iter().enumerate() {
        let fp = message_fingerprint(message, position);
        current.push((message.id, fp));
        if prev.get(position) == Some(&(message.id, fp)) {
            continue;
        }
        upsert_message_row(transaction, &session_id, position, message)?;
    }
    if prev.len() > current.len() {
        transaction
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND position >= ?2",
                params![session_id, session.messages.len() as i64],
            )
            .map_err(to_io_error)?;
    }
    Ok(current)
}

/// Columns the sidebar sorts and filters on are stored alongside the JSON so
/// listing sessions never has to deserialize a transcript.
const UPSERT_SESSION: &str = "INSERT INTO sessions(
         id, project_id, title, auto_title, provider, model, status,
         created_at, updated_at, last_reply_at, active_compaction, side_chat, subagent, automation,
         group_chat, group_member
     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
     ON CONFLICT(id) DO UPDATE SET
         project_id    = excluded.project_id,
         title         = excluded.title,
         auto_title    = excluded.auto_title,
         provider      = excluded.provider,
         model         = excluded.model,
         status        = excluded.status,
         created_at    = excluded.created_at,
         updated_at    = excluded.updated_at,
         last_reply_at = excluded.last_reply_at,
         active_compaction = excluded.active_compaction,
         side_chat     = excluded.side_chat,
         subagent      = excluded.subagent,
         automation    = excluded.automation,
         group_chat    = excluded.group_chat,
         group_member  = excluded.group_member";

const INSERT_PROJECT: &str = "INSERT INTO projects(id, name, path, position, created_at)
     VALUES(?1, ?2, ?3, ?4, ?5)
     ON CONFLICT(id) DO UPDATE SET
         name       = excluded.name,
         path       = excluded.path,
         position   = excluded.position,
         created_at = excluded.created_at";

/// The transcript, written alongside the list row it belongs to.
const UPSERT_SESSION_DETAIL: &str = "INSERT INTO session_details(session_id, data)
     VALUES(?1, ?2)
     ON CONFLICT(session_id) DO UPDATE SET data = excluded.data";

/// Serializes an enum to the same string the JSON blob uses, so a column and
/// its JSON counterpart can never disagree about spelling.
fn tag_of(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn session_params(session: &AgentSession) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value;
    vec![
        Value::Text(session.id.to_string()),
        Value::Text(session.project_id.to_string()),
        Value::Text(session.title.clone()),
        session.auto_title.clone().map_or(Value::Null, Value::Text),
        Value::Text(tag_of(session.provider)),
        session.model.clone().map_or(Value::Null, Value::Text),
        Value::Text(tag_of(session.status)),
        Value::Integer(session.created_at as i64),
        Value::Integer(session.updated_at as i64),
        session
            .last_reply_at
            .map_or(Value::Null, |at| Value::Integer(at as i64)),
        session
            .active_compaction
            .clone()
            .map_or(Value::Null, Value::Text),
        session
            .side_chat
            .as_ref()
            .and_then(|origin| serde_json::to_string(origin).ok())
            .map_or(Value::Null, Value::Text),
        session
            .subagent
            .as_ref()
            .and_then(|origin| serde_json::to_string(origin).ok())
            .map_or(Value::Null, Value::Text),
        session
            .automation
            .as_ref()
            .and_then(|automation| serde_json::to_string(automation).ok())
            .map_or(Value::Null, Value::Text),
        session
            .group_chat
            .as_ref()
            .and_then(|group| serde_json::to_string(group).ok())
            .map_or(Value::Null, Value::Text),
        session
            .group_member
            .as_ref()
            .and_then(|origin| serde_json::to_string(origin).ok())
            .map_or(Value::Null, Value::Text),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        ActivityItem, ActivityKind, FavoriteModel, MessageRole, ReasoningBlock, SessionStatus,
        TranscriptBlock,
    };
    use base64::Engine as _;

    fn temporary_directory() -> PathBuf {
        std::env::temp_dir().join(format!("raku-state-{}", Uuid::new_v4()))
    }

    fn store_in(directory: &Path) -> StateStore {
        StateStore::with_settings_paths(
            directory.join("app.db"),
            directory.join("app.json"),
            vec![directory.join("settings.json")],
        )
    }

    /// `load` returns list-only sessions by design; tests that assert on
    /// transcripts fetch them the way the app does when a session is opened.
    fn load_hydrated(store: &StateStore) -> PersistedState {
        let mut state = store.load().unwrap();
        for session in &mut state.sessions {
            store.hydrate(session).unwrap();
        }
        state
    }

    #[test]
    fn retired_provider_sessions_stay_on_disk_without_blocking_active_sessions() {
        for provider in ["deepSeek", "ohMyPi", "agy"] {
            let directory = temporary_directory();
            let store = store_in(&directory);
            let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
            state.sessions[0].begin_turn("Keep this supported task");
            state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
            let active_id = state.sessions[0].id;
            let mut retired = state.new_session(state.projects[0].id, ProviderKind::Codex);
            retired.begin_turn("Keep this retired task's history");
            retired.finish_active_turn(crate::model::TurnStatus::Completed);
            let retired_id = retired.id;
            state.sessions.push(retired);
            store.save(&mut state).unwrap();
            let connection = Connection::open(directory.join("app.db")).unwrap();
            connection
                .execute(
                    "UPDATE sessions SET provider = ?1 WHERE id = ?2",
                    params![provider, retired_id.to_string()],
                )
                .unwrap();
            fs::write(
                directory.join("app.json"),
                serde_json::to_vec(&serde_json::json!({
                    "theme": "dark",
                    "favorite_models": [
                        {"provider": provider, "model": "retired"},
                        {"provider": "pi", "model": "deepseek/deepseek-flash"}
                    ]
                }))
                .unwrap(),
            )
            .unwrap();

            let reopened = store_in(&directory);
            let mut restored = reopened.load().unwrap();
            assert_eq!(
                restored
                    .sessions
                    .iter()
                    .map(|session| session.id)
                    .collect::<Vec<_>>(),
                vec![active_id]
            );
            assert_eq!(restored.theme, ThemePreference::Dark);
            assert_eq!(
                restored.favorite_models,
                vec![FavoriteModel {
                    provider: ProviderKind::Pi,
                    model: "deepseek/deepseek-flash".into(),
                }]
            );
            reopened
                .hydrate(restored.session_mut(active_id).unwrap())
                .unwrap();
            assert_eq!(
                restored.sessions[0].messages[0].content,
                "Keep this supported task"
            );
            reopened.save(&mut restored).unwrap();
            let stored_provider: String = connection
                .query_row(
                    "SELECT provider FROM sessions WHERE id = ?1",
                    params![retired_id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored_provider, provider);
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn sessions_from_the_earlier_antigravity_provider_load_again() {
        // Raku's first Antigravity integration stored the same `antigravity`
        // tag before it was removed. With the provider back, those rows are
        // ordinary sessions again rather than hidden retired ones.
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Keep this supported task");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let active_id = state.sessions[0].id;
        let mut earlier = state.new_session(state.projects[0].id, ProviderKind::Codex);
        earlier.begin_turn("Earlier Antigravity task");
        earlier.finish_active_turn(crate::model::TurnStatus::Completed);
        let earlier_id = earlier.id;
        state.sessions.push(earlier);
        store.save(&mut state).unwrap();
        let connection = Connection::open(directory.join("app.db")).unwrap();
        connection
            .execute(
                "UPDATE sessions SET provider = 'antigravity' WHERE id = ?1",
                params![earlier_id.to_string()],
            )
            .unwrap();

        let reopened = store_in(&directory);
        let restored = reopened.load().unwrap();
        let mut ids = restored
            .sessions
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>();
        ids.sort();
        let mut expected = vec![active_id, earlier_id];
        expected.sort();
        assert_eq!(ids, expected);
        assert_eq!(
            restored
                .sessions
                .iter()
                .find(|session| session.id == earlier_id)
                .unwrap()
                .provider,
            ProviderKind::Antigravity
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn error_replies_keep_their_detail_through_a_reload() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let session = &mut state.sessions[0];
        session.begin_turn("question");
        session.push_error_message(
            "Pi could not complete this turn",
            Some("429: overloaded".into()),
        );
        session.finish_active_turn(crate::model::TurnStatus::Failed);
        session.status = SessionStatus::Failed;
        let id = session.id;
        store.save(&mut state).unwrap();
        let reopened = store_in(&directory);
        let mut loaded = reopened.load().unwrap();
        let session = loaded.session_mut(id).unwrap();
        reopened.hydrate(session).unwrap();
        let reply = session.messages.last().unwrap();
        assert_eq!(reply.content, "Pi could not complete this turn");
        assert_eq!(
            reply
                .error
                .as_ref()
                .and_then(|error| error.detail.as_deref()),
            Some("429: overloaded")
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn side_chat_origin_survives_a_list_only_reload() {
        use raku_protocol::model::{SideChatAnchor, SideChatAnchorSpan, SideChatOrigin};
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let parent = state.sessions[0].id;
        let message_id = Uuid::new_v4();
        let session = &mut state.sessions[0];
        session.begin_turn("side question");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        session.status = SessionStatus::Idle;
        let origin = SideChatOrigin {
            parent_session_id: parent,
            anchor: Some(SideChatAnchor {
                message_id,
                quote: "the quoted text".into(),
                spans: vec![SideChatAnchorSpan {
                    index: 2,
                    start: 4,
                    end: 19,
                }],
                source_path: None,
            }),
        };
        session.side_chat = Some(origin.clone());
        let id = session.id;
        store.save(&mut state).unwrap();
        let loaded = store_in(&directory).load().unwrap();
        let session = loaded.sessions.iter().find(|s| s.id == id).unwrap();
        assert!(!session.detail_loaded);
        assert_eq!(session.side_chat.as_ref(), Some(&origin));
        assert_eq!(session.list_projection().side_chat.as_ref(), Some(&origin));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_group_and_its_members_survive_a_reload_before_anyone_speaks() {
        use raku_protocol::model::{
            GroupMember, GroupMemberOrigin, GroupSpec, MessageSpeaker, SubagentDefinition,
        };
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.projects[0].id;
        let mut member = AgentSession::new(project_id, ProviderKind::Pi);
        let origin = GroupMemberOrigin {
            group_session_id: Uuid::new_v4(),
            name: "explore".into(),
            read_only: true,
            seen_through: None,
            needs_preamble: false,
        };
        member.group_member = Some(origin.clone());
        let mut group = AgentSession::new(project_id, ProviderKind::Pi);
        let spec = GroupSpec {
            members: vec![GroupMember {
                session_id: member.id,
                agent: SubagentDefinition::builtins().remove(0),
                writer: false,
                removed: false,
                instructions_updated: false,
            }],
            ..GroupSpec::default()
        };
        group.group_chat = Some(spec.clone());
        let (group_id, member_id) = (group.id, member.id);
        state.sessions.push(group);
        state.sessions.push(member);
        store.save(&mut state).unwrap();

        let loaded = store_in(&directory).load().unwrap();
        let group = loaded.sessions.iter().find(|s| s.id == group_id).unwrap();
        let member = loaded.sessions.iter().find(|s| s.id == member_id).unwrap();
        assert_eq!(group.group_chat.as_ref(), Some(&spec));
        assert!(group.is_listed_task() && !group.is_task_draft());
        assert_eq!(member.group_member.as_ref(), Some(&origin));
        assert!(member.is_child() && !member.is_listed_task());

        // A member's reply keeps its speaker through a hydrate.
        let mut state = loaded;
        let reopened = store_in(&directory);
        reopened
            .hydrate(
                state
                    .sessions
                    .iter_mut()
                    .find(|s| s.id == group_id)
                    .unwrap(),
            )
            .unwrap();
        let group = state.session_mut(group_id).unwrap();
        group.begin_turn("hello");
        let reply = group.push_message(MessageRole::Assistant, "hi");
        let speaker = MessageSpeaker::member(member_id, "explore");
        group.messages.last_mut().unwrap().speaker = Some(speaker.clone());
        group.finish_active_turn(crate::model::TurnStatus::Completed);
        // A message answering that reply keeps its reference too.
        let answered = crate::model::MessageReply::to(group.messages.last().unwrap());
        assert!(answered.is_some());
        group.begin_turn("and you?");
        let answer = group.messages.last().unwrap().id;
        group.messages.last_mut().unwrap().reply_to = answered.clone();
        // So does a round's choice of who answers it.
        let route = Some(crate::model::GroupRoute {
            answer: Some(crate::model::GroupDefaultReply::Member(member_id)),
            order: None,
        });
        group.turns.last_mut().unwrap().group_route = route;
        group.finish_active_turn(crate::model::TurnStatus::Completed);
        reopened.save(&mut state).unwrap();
        let mut loaded = store_in(&directory).load().unwrap();
        let group = loaded
            .sessions
            .iter_mut()
            .find(|s| s.id == group_id)
            .unwrap();
        store_in(&directory).hydrate(group).unwrap();
        let message = group.messages.iter().find(|m| m.id == reply).unwrap();
        assert_eq!(message.speaker.as_ref(), Some(&speaker));
        let message = group.messages.iter().find(|m| m.id == answer).unwrap();
        assert_eq!(message.reply_to, answered);
        assert_eq!(group.turns.last().unwrap().group_route, route);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn standalone_compaction_survives_list_only_reload_and_terminal_save() {
        use raku_protocol::compaction::{CompactionStatus, ContextCompaction};
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let session = &mut state.sessions[0];
        session.begin_turn("existing history");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        session.status = SessionStatus::Idle;
        session.active_compaction = Some("pending".into());
        session.transcript_blocks.push(TranscriptBlock {
            after_message: session.messages.len(),
            turn_id: None,
            activities: vec![ActivityItem::from_compaction(ContextCompaction::new(
                "pending", None, 1,
            ))],
        });
        let id = session.id;
        store.save(&mut state).unwrap();
        let reopened = store_in(&directory);
        let mut loaded = reopened.load().unwrap();
        let session = loaded.session_mut(id).unwrap();
        assert!(!session.detail_loaded);
        assert!(session.is_busy());
        assert_eq!(
            session.list_projection().active_compaction.as_deref(),
            Some("pending")
        );
        reopened.hydrate(session).unwrap();
        session.interrupt_compactions(5);
        loaded.mark_session_dirty(id);
        reopened.save(&mut loaded).unwrap();
        let mut loaded = reopened.load().unwrap();
        let session = loaded.session_mut(id).unwrap();
        assert!(!session.is_busy());
        reopened.hydrate(session).unwrap();
        assert_eq!(
            session.transcript_blocks[0].activities[0]
                .compaction
                .as_ref()
                .unwrap()
                .status,
            CompactionStatus::Interrupted
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn active_compaction_migration_backfills_previously_saved_detail() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(MIGRATIONS_TABLE).unwrap();
        let index = MIGRATIONS
            .iter()
            .position(|(tag, _)| *tag == "0005_active_compaction")
            .unwrap();
        for (tag, sql) in &MIGRATIONS[..index] {
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO migrations(tag, applied_at) VALUES(?1, 0)",
                    params![tag],
                )
                .unwrap();
        }
        connection.execute("INSERT INTO sessions(id,project_id,title,provider,status,created_at,updated_at) VALUES('s','p','New task','pi','idle',1,1)", []).unwrap();
        connection
            .execute(
                "INSERT INTO session_details(session_id,data) VALUES('s',?1)",
                params![r#"{"active_compaction":"pending"}"#],
            )
            .unwrap();
        apply_migrations(&connection).unwrap();
        assert_eq!(
            connection
                .query_row::<String, _, _>(
                    "SELECT active_compaction FROM sessions WHERE id='s'",
                    [],
                    |row| row.get(0)
                )
                .unwrap(),
            "pending"
        );
    }

    fn text_draft(text: &str) -> ComposerDraft {
        ComposerDraft {
            text: text.to_owned(),
            attachments: Vec::new(),
            ..Default::default()
        }
    }

    #[test]
    fn panel_visibility_defaults_keep_only_the_sidebar_open() {
        let state = PersistedState::empty();
        assert!(state.sidebar_visible);
        assert!(!state.right_panel_visible);

        let mut app_state = serde_json::to_value(state.app_state()).unwrap();
        let app_state = app_state.as_object_mut().unwrap();
        app_state.remove("sidebar_visible");
        app_state.remove("right_panel_visible");
        let restored: AppState = serde_json::from_value(app_state.clone().into()).unwrap();

        assert!(restored.sidebar_visible);
        assert!(!restored.right_panel_visible);
    }

    #[test]
    fn missing_settings_and_app_state_are_created_during_load() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let restored = store.load().unwrap();
        let settings_path = directory.join("app.json");
        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        let app_state: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("state.json")).unwrap()).unwrap();

        assert_eq!(settings["theme"], "system");
        assert_eq!(app_state["app_state_version"], APP_STATE_VERSION);
        assert_eq!(restored.version, STATE_VERSION);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn legacy_combined_settings_migrate_app_fields_without_claiming_daemon_fields() {
        let directory = temporary_directory();
        fs::create_dir_all(&directory).unwrap();
        let legacy_path = directory.join("settings.json");
        let legacy = r#"{
            "theme": "dark",
            "analytics_enabled": false,
            "disabled_providers": ["claude"]
        }"#;
        fs::write(&legacy_path, legacy).unwrap();

        let restored = store_in(&directory).load().unwrap();
        assert_eq!(restored.theme, ThemePreference::Dark);

        let app: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("app.json")).unwrap()).unwrap();
        assert_eq!(app["theme"], "dark");
        assert!(app.get("disabled_providers").is_none());
        assert_eq!(fs::read_to_string(legacy_path).unwrap(), legacy);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn settings_accept_a_partial_user_authored_document() {
        let settings: AppSettings = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();

        assert_eq!(settings.theme, ThemePreference::Dark);
        assert_eq!(settings.language, AppLanguage::System);
    }

    #[test]
    fn legacy_all_in_one_state_is_not_migrated() {
        let directory = temporary_directory();
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("state.json"),
            r#"{"version":1,"sidebar_width":333.0,"right_panel_visible":true}"#,
        )
        .unwrap();

        let restored = store_in(&directory).load().unwrap();
        assert_eq!(restored.sidebar_width, DEFAULT_SIDEBAR_WIDTH);
        assert!(!restored.right_panel_visible);

        let rewritten: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("state.json")).unwrap()).unwrap();
        assert_eq!(rewritten["app_state_version"], APP_STATE_VERSION);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn new_session_drafts_follow_the_project_across_runtime_session_ids() {
        let project_id = Uuid::new_v4();
        let first_runtime_session = AgentSession::new(project_id, ProviderKind::Codex);
        let relaunched_runtime_session = AgentSession::new(project_id, ProviderKind::Codex);
        assert_ne!(first_runtime_session.id, relaunched_runtime_session.id);

        let mut drafts = ComposerDrafts::default();
        let draft = text_draft("unfinished new task");
        assert!(drafts.set(
            ComposerDraftKey::for_session(&first_runtime_session),
            draft.clone()
        ));
        assert_eq!(
            drafts.get_for(&relaunched_runtime_session),
            Some(&draft),
            "the blank session's transient UUID must not own its draft"
        );
    }

    #[test]
    fn existing_session_drafts_are_isolated_by_session_id() {
        let project_id = Uuid::new_v4();
        let mut first = AgentSession::new(project_id, ProviderKind::Codex);
        let mut second = AgentSession::new(project_id, ProviderKind::Codex);
        first.begin_turn("first task");
        second.begin_turn("second task");

        let mut drafts = ComposerDrafts::default();
        let first_draft = text_draft("follow up one");
        let second_draft = text_draft("follow up two");
        drafts.set(ComposerDraftKey::for_session(&first), first_draft.clone());
        drafts.set(ComposerDraftKey::for_session(&second), second_draft.clone());

        assert_eq!(drafts.get_for(&first), Some(&first_draft));
        assert_eq!(drafts.get_for(&second), Some(&second_draft));
    }

    #[test]
    fn composer_project_change_moves_a_draft_only_to_an_empty_destination() {
        let source = ComposerDraftKey::NewSession(Uuid::new_v4());
        let destination = ComposerDraftKey::NewSession(Uuid::new_v4());
        let draft = text_draft("keep this prompt");
        let mut drafts = ComposerDrafts::default();
        drafts.set(source, draft.clone());

        assert!(drafts.move_to_empty(source, destination));
        assert!(drafts.get(source).is_none());
        assert_eq!(drafts.get(destination), Some(&draft));

        let occupied = ComposerDraftKey::NewSession(Uuid::new_v4());
        let parked = text_draft("already parked here");
        drafts.set(occupied, parked.clone());
        assert!(!drafts.move_to_empty(destination, occupied));
        assert_eq!(drafts.get(destination), Some(&draft));
        assert_eq!(drafts.get(occupied), Some(&parked));
    }

    #[test]
    fn composer_drafts_round_trip_text_and_attachment_metadata() {
        let directory = temporary_directory();
        let store = ComposerDraftStore::for_state_path(&directory.join("app.db"));
        let project_id = Uuid::new_v4();
        let draft = ComposerDraft {
            tokens: vec![raku_protocol::composer::PromptToken {
                start: 8,
                end: 15,
                kind: raku_protocol::composer::PromptTokenKind::Skill,
                name: "deploy".into(),
            }],
            text: "compare @deploy".to_owned(),
            attachments: vec![ComposerDraftAttachment {
                path: PathBuf::from("/tmp/reference image.png"),
                mention: "/tmp/reference image.png".to_owned(),
                name: "reference image.png".to_owned(),
                is_dir: false,
                is_image: true,
                blob_reference: None,
                pasted_text: None,
                session_id: None,
            }],
        };
        let mut drafts = ComposerDrafts::default();
        drafts.set(ComposerDraftKey::NewSession(project_id), draft.clone());

        store.save(drafts, 1).unwrap();
        let restored = store.load().unwrap();
        assert_eq!(
            restored.get(ComposerDraftKey::NewSession(project_id)),
            Some(&draft)
        );
    }

    #[test]
    fn composer_draft_changes_preserve_unrelated_client_keys() {
        let directory = temporary_directory();
        let store = ComposerDraftStore::for_state_path(&directory.join("app.db"));
        let desktop_session_id = Uuid::new_v4();
        let web_project_id = Uuid::new_v4();
        let desktop_draft = text_draft("desktop follow-up");
        let web_draft = text_draft("web new task");
        let mut initial = ComposerDrafts::default();
        initial.set(
            ComposerDraftKey::Session(desktop_session_id),
            desktop_draft.clone(),
        );
        store.save(initial, 1).unwrap();

        store
            .apply_changes(vec![ComposerDraftChange {
                target: ComposerDraftTarget::NewSession {
                    project_id: web_project_id,
                },
                draft: Some(web_draft.clone()),
            }])
            .unwrap();

        let restored = store.load().unwrap();
        assert_eq!(
            restored.get(ComposerDraftKey::Session(desktop_session_id)),
            Some(&desktop_draft)
        );
        assert_eq!(
            restored.get(ComposerDraftKey::NewSession(web_project_id)),
            Some(&web_draft)
        );
    }

    #[test]
    fn empty_and_older_composer_drafts_cannot_resurface() {
        let directory = temporary_directory();
        let store = ComposerDraftStore::for_state_path(&directory.join("app.db"));
        let session_id = Uuid::new_v4();
        let key = ComposerDraftKey::Session(session_id);
        let mut latest = ComposerDrafts::default();
        latest.set(key, text_draft("latest"));
        store.save(latest, 2).unwrap();

        let mut stale = ComposerDrafts::default();
        stale.set(key, text_draft("stale"));
        store.save(stale, 1).unwrap();
        assert_eq!(store.load().unwrap().get(key), Some(&text_draft("latest")));

        let mut removed = store.load().unwrap();
        assert!(removed.set(key, ComposerDraft::default()));
        assert!(!removed.set(key, ComposerDraft::default()));
        store.save(removed, 3).unwrap();
        assert!(store.load().unwrap().get(key).is_none());
    }

    #[test]
    fn projects_round_trip_as_columns_with_created_at() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/some project"));
        let project = state.projects[0].clone();
        assert!(project.created_at > 0, "a new project is dated");
        store.save(&mut state).unwrap();

        // Stored as columns, not as a JSON blob.
        let connection = Connection::open(directory.join("app.db")).unwrap();
        let (name, path, created_at): (String, String, i64) = connection
            .query_row(
                "SELECT name, path, created_at FROM projects WHERE id = ?1",
                params![project.id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(name, project.name);
        assert_eq!(path, project.path.to_string_lossy());
        assert_eq!(created_at as u64, project.created_at);
        drop(connection);

        let restored = store_in(&directory).load().unwrap();
        assert_eq!(restored.projects[0].name, project.name);
        assert_eq!(restored.projects[0].path, project.path);
        assert_eq!(restored.projects[0].created_at, project.created_at);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn load_returns_list_columns_and_hydrate_fills_the_transcript() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        state.sessions[0].auto_title = Some("Investigate".into());
        state.sessions[0].workspace = SessionWorkspace::Worktree {
            path: PathBuf::from("/tmp/worktrees/investigate"),
            branch: "raku/investigate".into(),
        };
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].push_message(MessageRole::Assistant, "an answer");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        let session = &restored.sessions[0];
        // The list has everything it renders...
        assert_eq!(session.title, AgentSession::DEFAULT_TITLE);
        assert_eq!(session.auto_title.as_deref(), Some("Investigate"));
        assert_eq!(session.display_title(), "Investigate");
        assert_eq!(session.id, id);
        assert!(session.last_reply_at.is_some());
        // ...and none of what it does not.
        assert!(!session.detail_loaded);
        assert!(session.messages.is_empty());
        assert!(session.turns.is_empty());
        assert_eq!(session.workspace, SessionWorkspace::Local);
        // A skeleton still counts as started, since only started sessions
        // are stored at all.
        assert!(session.has_started());

        reopened.hydrate(&mut restored.sessions[0]).unwrap();
        let session = &restored.sessions[0];
        assert!(session.detail_loaded);
        assert_eq!(session.turns.len(), 1);
        assert_eq!(
            session.workspace,
            SessionWorkspace::Worktree {
                path: PathBuf::from("/tmp/worktrees/investigate"),
                branch: "raku/investigate".into(),
            }
        );
        assert!(
            session
                .messages
                .iter()
                .any(|message| message.content == "an answer")
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn trim_idle_transcripts_releases_only_clean_unpinned_sessions_and_keeps_them_reloadable() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.sessions[0].project_id;
        let started = 1_700_000_000_u64;
        let ids = (0..5)
            .map(|index| {
                let mut session = AgentSession::new(project_id, ProviderKind::Codex);
                session.updated_at = started + index;
                session.begin_turn(format!("prompt {index}"));
                session.push_message(
                    crate::model::MessageRole::Assistant,
                    format!("answer {index}"),
                );
                session.finish_active_turn(crate::model::TurnStatus::Completed);
                let id = session.id;
                state.push_session(session);
                id
            })
            .collect::<Vec<_>>();
        let [
            dirty_id,
            pinned_id,
            oldest_releasable_id,
            middle_releasable_id,
            newest_id,
        ] = ids[..]
        else {
            panic!("expected five sessions");
        };
        store.save(&mut state).unwrap();

        // A pinned (live runtime) and a dirty (unsaved work) session are
        // never released; of the remaining three clean residents only the
        // newest survives a keep-one trim.
        let pinned: HashSet<Uuid> = HashSet::from([pinned_id]);
        state.mark_session_dirty(dirty_id);
        let released = state.trim_idle_transcripts(&pinned, 1);
        assert_eq!(released, 2);
        for session in state.sessions.iter().filter(|session| {
            session.id == oldest_releasable_id || session.id == middle_releasable_id
        }) {
            assert!(!session.detail_loaded);
            assert!(session.messages.is_empty());
            assert!(session.turns.is_empty());
            assert!(session.transcript_blocks.is_empty());
        }
        let newest = state
            .sessions
            .iter()
            .find(|session| session.id == newest_id)
            .unwrap();
        assert!(newest.detail_loaded);
        assert_eq!(newest.turns.len(), 1);

        // Released transcripts are still fully persisted: hydrating restores
        // one, and saving its skeleton later cannot erase the detail row.
        let releasable_index = state
            .sessions
            .iter()
            .position(|session| session.id == oldest_releasable_id)
            .unwrap();
        store
            .hydrate(&mut state.sessions[releasable_index])
            .unwrap();
        assert!(
            state.sessions[releasable_index]
                .messages
                .iter()
                .any(|message| message.content == "answer 2")
        );
        state.mark_session_dirty(oldest_releasable_id);
        store.save(&mut state).unwrap();
        let reopened = store_in(&directory);
        let mut reloaded = reopened.load().unwrap();
        let reloaded_index = reloaded
            .sessions
            .iter()
            .position(|session| session.id == oldest_releasable_id)
            .expect("released session still has a row");
        reopened
            .hydrate(&mut reloaded.sessions[reloaded_index])
            .unwrap();
        assert!(
            reloaded.sessions[reloaded_index]
                .messages
                .iter()
                .any(|message| message.content == "answer 2")
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn sent_attachment_presentation_round_trips_with_message_rows() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let attachment = MessageAttachment {
            path: PathBuf::from("/tmp/reference.png"),
            mention: "/tmp/reference.png".to_owned(),
            name: "reference.png".to_owned(),
            is_dir: false,
            is_image: true,
            blob_reference: Some("waku-blob:abcdef.png".to_owned()),
            pasted_text: None,
            session_id: None,
        };
        state.sessions[0].begin_turn_with_presentation(
            "compare @/tmp/reference.png",
            Some("compare".to_owned()),
            vec![attachment.clone()],
        );
        store.save(&mut state).unwrap();

        let restored = load_hydrated(&store);
        let message = &restored.sessions[0].messages[0];
        assert_eq!(message.content, "compare @/tmp/reference.png");
        assert_eq!(message.visible_content(), "compare");
        assert_eq!(message.attachments, vec![attachment]);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn session_link_attachments_persist_and_changes_invalidate_the_message_row() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let source = Uuid::new_v4();
        let attachment = MessageAttachment {
            path: "/attachments/session.md".into(),
            mention: "/attachments/session.md".into(),
            name: "Earlier conversation".into(),
            is_dir: false,
            is_image: false,
            blob_reference: Some(format!("waku-attachment:{}", Uuid::new_v4())),
            pasted_text: None,
            session_id: Some(source),
        };
        state.sessions[0].begin_turn_with_presentation(
            "Continue @/attachments/session.md",
            Some("Continue".into()),
            vec![attachment.clone()],
        );
        store.save(&mut state).unwrap();
        let restored = load_hydrated(&store);
        assert_eq!(
            restored.sessions[0].messages[0].attachments,
            vec![attachment]
        );

        let replacement = Uuid::new_v4();
        state.sessions[0].messages[0].attachments[0].session_id = Some(replacement);
        state.mark_session_dirty(state.sessions[0].id);
        store.save(&mut state).unwrap();
        let restored = load_hydrated(&store);
        let message = &restored.sessions[0].messages[0];
        assert_eq!(message.visible_content(), "Continue");
        assert_eq!(message.attachments[0].session_id, Some(replacement));
        fs::remove_dir_all(directory).ok();
    }

    /// Rows this store's connection has inserted, updated or deleted.
    fn rows_written(store: &StateStore) -> u64 {
        store
            .storage
            .lock()
            .as_ref()
            .expect("the store has saved at least once")
            .connection
            .total_changes()
    }

    /// A streaming turn saves once a second, and every one of those saves used
    /// to rewrite the entire transcript — measurably several frames of work at
    /// a couple of thousand messages. Counted in rows, because rows written is
    /// exactly what used to grow with history.
    #[test]
    fn a_save_only_writes_the_messages_that_changed() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        for turn in 0..20 {
            state.sessions[0].begin_turn(format!("prompt {turn}"));
            state.sessions[0].push_message(MessageRole::Assistant, format!("reply {turn}"));
            state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        }
        store.save(&mut state).unwrap();
        assert!(state.sessions[0].messages.len() >= 40);

        // A dirty session always rewrites its own two rows; that is the floor
        // the message count is measured against.
        let before = rows_written(&store);
        state.mark_session_dirty(id);
        store.save(&mut state).unwrap();
        let floor = rows_written(&store) - before;

        let before = rows_written(&store);
        state
            .session_mut(id)
            .unwrap()
            .push_message(MessageRole::Assistant, "one more");
        store.save(&mut state).unwrap();
        assert_eq!(
            rows_written(&store) - before,
            floor + 1,
            "a new message costs one row, not the whole transcript"
        );

        // Length is not enough to tell rows apart: a typo fix keeps it.
        let before = rows_written(&store);
        let session = state.session_mut(id).unwrap();
        let original = session.messages[3].content.clone();
        let edited = original.chars().rev().collect::<String>();
        assert_eq!(edited.len(), original.len());
        assert_ne!(edited, original);
        session.messages[3].content = edited.clone();
        store.save(&mut state).unwrap();
        assert_eq!(
            rows_written(&store) - before,
            floor + 1,
            "an edit that preserves length is still written"
        );

        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        reopened.hydrate(&mut restored.sessions[0]).unwrap();
        let messages = &restored.sessions[0].messages;
        assert_eq!(messages[3].content, edited, "the edit reached disk");
        assert_eq!(
            messages.last().unwrap().content,
            "one more",
            "and so did the append"
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_skeleton_is_never_written_back_over_stored_history() {
        // The failure this guards against is silent and total: saving a session
        // whose transcript was never fetched would replace it with nothing.
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].push_message(MessageRole::User, "keep me");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        assert!(!restored.sessions[0].detail_loaded);
        // Mark it dirty anyway, the worst case.
        let id = restored.sessions[0].id;
        restored.mark_session_dirty(id);
        reopened.save(&mut restored).unwrap();

        let checked = load_hydrated(&store_in(&directory));
        assert_eq!(checked.sessions[0].turns.len(), 1, "turns survived");
        assert!(
            checked.sessions[0]
                .messages
                .iter()
                .any(|message| message.content == "keep me"),
            "messages survived"
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn blob_sweep_keeps_images_of_sessions_that_are_not_loaded() {
        // Sweeping from memory would treat an unhydrated session as owning no
        // images and delete screenshots that are still referenced.
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let payload = vec![4u8; 32 * 1024];
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&payload)
        );
        let id = state.sessions[0].id;
        state.sessions[0].begin_turn("Screenshot");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        state
            .session_mut(id)
            .unwrap()
            .transcript_blocks
            .push(TranscriptBlock {
                after_message: 0,
                turn_id: None,
                activities: vec![
                    ActivityItem::new(None, ActivityKind::Tool, "Screenshot", None, true)
                        .with_image_urls(vec![data_url]),
                ],
            });
        store.save(&mut state).unwrap();

        // Reopen without hydrating anything, then sweep.
        let reopened = store_in(&directory);
        let restored = reopened.load().unwrap();
        assert!(!restored.sessions[0].detail_loaded);
        reopened.blob_sweep()();

        let checked = load_hydrated(&store_in(&directory));
        let activities = &checked.sessions[0].transcript_blocks[0].activities;
        let path = store
            .blobs()
            .path_for(&activities[0].image_urls[0])
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), payload, "the image survived");

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn blob_sweep_keeps_clipboard_attachments_in_composer_drafts() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        // Open the database so the sweep has a migrated source to scan.
        store.load().unwrap();
        let payload = vec![9u8; 1024];
        let reference = store
            .blobs()
            .store_image_bytes("image/png", &payload)
            .unwrap();
        let path = store.blobs().path_for(&reference).unwrap();

        let project_id = Uuid::new_v4();
        let mut drafts = ComposerDrafts::default();
        drafts.set(
            ComposerDraftKey::NewSession(project_id),
            ComposerDraft {
                tokens: Vec::new(),
                text: String::new(),
                attachments: vec![ComposerDraftAttachment {
                    path: path.clone(),
                    mention: path.display().to_string(),
                    name: "image.png".to_owned(),
                    is_dir: false,
                    is_image: true,
                    blob_reference: Some(reference),
                    pasted_text: None,
                    session_id: None,
                }],
            },
        );
        ComposerDraftStore::for_state_path(&directory.join("app.db"))
            .save(drafts, 1)
            .unwrap();

        store.blob_sweep()();

        assert_eq!(fs::read(path).unwrap(), payload);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn default_path_is_build_specific() {
        let path = StateStore::default_path();
        assert_eq!(path.file_name(), Some(std::ffi::OsStr::new("app.db")));
        let directory = path.parent().and_then(Path::file_name);
        let store = StateStore::new(path.clone());
        assert_eq!(store.app_state_path, path.with_file_name("state.json"));

        // Debug files stay inside the checkout so development cannot read or
        // write the installed app's settings.
        #[cfg(debug_assertions)]
        {
            assert_eq!(directory, Some(std::ffi::OsStr::new("temp")));
            let checkout = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .unwrap();
            assert!(path.starts_with(checkout));
            assert_eq!(store.app_settings_path, path.with_file_name("app.json"));
            assert_eq!(
                store.legacy_settings_paths,
                [path.with_file_name("settings.json")]
            );
        }
        #[cfg(not(debug_assertions))]
        {
            assert_eq!(directory, Some(std::ffi::OsStr::new("Raku")));
            let configuration_directory = dirs::home_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join(".raku");
            assert_eq!(
                store.app_settings_path,
                configuration_directory.join("app.json")
            );
            assert_eq!(
                store.legacy_settings_paths,
                [configuration_directory.join("settings.json")]
            );
        }
    }

    #[test]
    fn state_round_trips() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].model = Some("gpt-5.6-luna".into());
        state.last_model = Some("gpt-5.6-luna".into());
        state.sessions[0].reasoning_effort = Some("xhigh".into());
        state.last_reasoning_effort = Some("xhigh".into());
        state.sessions[0].service_tier = Some("fast".into());
        state.last_service_tier = Some("fast".into());
        state.sessions[0].context_window = Some("1m".into());
        state.last_context_window = Some("1m".into());
        state.remember_model_traits(
            ProviderKind::Codex,
            "gpt-5.6-luna",
            Some("xhigh".into()),
            Some("fast".into()),
            Some("1m".into()),
        );
        state.sessions[0].runtime_mode = crate::model::RuntimeMode::Auto;
        state.favorite_models.push(FavoriteModel {
            provider: ProviderKind::Codex,
            model: "gpt-5.6-luna".into(),
        });
        state.theme = ThemePreference::Light;
        state.language = AppLanguage::SimplifiedChinese;
        state.sidebar_visible = false;
        state.projects_visible = Some(true);
        state.right_panel_visible = false;
        state.sidebar_width = 318.0;
        state.right_panel_width = 612.0;
        state.sessions[0].begin_turn("Persist this session");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        state.sessions[0].transcript_blocks.push(TranscriptBlock {
            after_message: 1,
            turn_id: None,
            activities: vec![
                ActivityItem::from_reasoning(
                    ReasoningBlock {
                        content: "Checking the source".into(),
                        started_at_ms: 1_000,
                        finished_at_ms: 2_500,
                        headline: None,
                    },
                    true,
                ),
                ActivityItem::new(
                    Some("tool-1".into()),
                    ActivityKind::Search,
                    "Read src/main.rs",
                    Some("{\"path\":\"src/main.rs\"}".into()),
                    true,
                ),
            ],
        });
        let daemon_settings = state.daemon_settings();
        store.save(&mut state).unwrap();

        let mut restored = load_hydrated(&store_in(&directory));
        restored.apply_daemon_settings(daemon_settings);
        assert_eq!(restored.projects[0].name, "project");
        assert_eq!(restored.sessions.len(), 1);
        assert_eq!(restored.sessions[0].model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(restored.last_model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(restored.last_reasoning_effort.as_deref(), Some("xhigh"));
        assert_eq!(restored.last_service_tier.as_deref(), Some("fast"));
        assert_eq!(
            restored.sessions[0].reasoning_effort.as_deref(),
            Some("xhigh")
        );
        assert_eq!(restored.sessions[0].service_tier.as_deref(), Some("fast"));
        assert_eq!(restored.last_context_window.as_deref(), Some("1m"));
        assert_eq!(restored.sessions[0].context_window.as_deref(), Some("1m"));
        assert_eq!(
            restored.model_traits_for(ProviderKind::Codex, "gpt-5.6-luna"),
            (Some("xhigh".into()), Some("fast".into()), Some("1m".into()))
        );
        assert_eq!(
            restored.sessions[0].runtime_mode,
            crate::model::RuntimeMode::Auto
        );
        assert_eq!(restored.favorite_models, state.favorite_models);
        assert_eq!(restored.theme, ThemePreference::Light);
        assert_eq!(restored.language, AppLanguage::SimplifiedChinese);
        assert!(!restored.sidebar_visible);
        assert_eq!(restored.projects_visible, Some(true));
        assert!(!restored.right_panel_visible);
        assert_eq!(restored.sidebar_width, 318.0);
        assert_eq!(restored.right_panel_width, 612.0);
        assert_eq!(restored.sessions[0].transcript_blocks.len(), 1);
        assert_eq!(
            restored.sessions[0].transcript_blocks[0].activities.len(),
            2
        );
        assert_eq!(
            restored.sessions[0].transcript_blocks[0].activities[0]
                .reasoning
                .as_ref()
                .map(|reasoning| reasoning.content.as_str()),
            Some("Checking the source")
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn hydration_removes_deepseek_tool_periods_and_preserves_activity_order() {
        for (provider, model, removes_periods) in [
            (ProviderKind::Pi, "deepseek/deepseek-flash", true),
            (
                ProviderKind::Pi,
                "openrouter/deepseek/deepseek-v4-flash",
                true,
            ),
            (ProviderKind::Pi, "other/model", false),
            (ProviderKind::Codex, "deepseek/deepseek-flash", false),
        ] {
            let directory = temporary_directory();
            let store = store_in(&directory);
            let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
            let session = &mut state.sessions[0];
            session.provider = provider;
            session.model = Some(model.into());
            let first_turn = session.begin_turn(".");
            session.messages.extend(
                (0..3).map(|_| Message::new_for_turn(MessageRole::Assistant, ".", first_turn)),
            );
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            let second_turn = session.begin_turn("Next task");
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            let reasoning = ActivityItem::from_reasoning(
                ReasoningBlock {
                    content: "Inspect the project".into(),
                    started_at_ms: 1,
                    finished_at_ms: 2,
                    headline: None,
                },
                true,
            );
            let command = ActivityItem::new(
                Some("tool-1".into()),
                ActivityKind::Command,
                "Run pwd",
                None,
                true,
            );
            let read = ActivityItem::new(
                Some("tool-2".into()),
                ActivityKind::FileRead,
                "Read README.md",
                None,
                true,
            );
            let next = ActivityItem::new(
                Some("tool-3".into()),
                ActivityKind::Command,
                "Run ls",
                None,
                true,
            );
            let activity_ids = [reasoning.id, command.id, read.id, next.id];
            session.transcript_blocks = vec![
                TranscriptBlock {
                    after_message: 1,
                    turn_id: Some(first_turn),
                    activities: vec![reasoning],
                },
                TranscriptBlock {
                    after_message: 2,
                    turn_id: Some(first_turn),
                    activities: vec![command],
                },
                TranscriptBlock {
                    after_message: 3,
                    turn_id: Some(first_turn),
                    activities: vec![read],
                },
                TranscriptBlock {
                    after_message: 5,
                    turn_id: Some(second_turn),
                    activities: vec![next],
                },
            ];
            let original = session.clone();
            store.save(&mut state).unwrap();
            let reopened = store_in(&directory);
            let mut restored = load_hydrated(&reopened);
            let session = &restored.sessions[0];
            let actual_ids = session
                .transcript_blocks
                .iter()
                .flat_map(|block| block.activities.iter().map(|activity| activity.id))
                .collect::<Vec<_>>();
            assert_eq!(actual_ids, activity_ids);
            if removes_periods {
                assert_eq!(
                    session
                        .messages
                        .iter()
                        .map(|message| message.content.as_str())
                        .collect::<Vec<_>>(),
                    [".", ".", "Next task"]
                );
                assert_eq!(session.messages[0].id, original.messages[0].id);
                assert_eq!(
                    session.messages[1].id, original.messages[3].id,
                    "a final period-only answer must survive"
                );
                assert_eq!(session.transcript_blocks.len(), 2);
                assert_eq!(session.transcript_blocks[0].after_message, 1);
                assert_eq!(session.transcript_blocks[0].activities.len(), 3);
                assert_eq!(session.transcript_blocks[1].after_message, 3);
                assert_eq!(session.transcript_blocks[1].turn_id, Some(second_turn));
            } else {
                assert_eq!(session.messages.len(), 5);
                assert_eq!(session.transcript_blocks.len(), 4);
            }
            let session_id = session.id;
            restored.mark_session_dirty(session_id);
            reopened.save(&mut restored).unwrap();
            let reloaded = load_hydrated(&store_in(&directory));
            assert_eq!(
                reloaded.sessions[0].messages.len(),
                restored.sessions[0].messages.len()
            );
            assert_eq!(
                reloaded.sessions[0].transcript_blocks.len(),
                restored.sessions[0].transcript_blocks.len()
            );
            fs::remove_dir_all(directory).ok();
        }
    }

    #[test]
    fn unchanged_sessions_are_not_rewritten() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("First");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let quiet = {
            let mut session = state.new_session(state.projects[0].id, ProviderKind::Codex);
            session.begin_turn("Quiet");
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            session
        };
        let quiet_id = quiet.id;
        state.sessions.push(quiet);
        store.save(&mut state).unwrap();

        // Stamp the quiet session's row so any write would overwrite the mark.
        let connection = Connection::open(directory.join("app.db")).unwrap();
        connection
            .execute(
                "UPDATE sessions SET title = 'untouched' WHERE id = ?1",
                params![quiet_id.to_string()],
            )
            .unwrap();

        // Change the other session, through the accessor that marks it dirty.
        let active_id = state.sessions[0].id;
        let session = state.session_mut(active_id).unwrap();
        session.begin_turn("Second");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        let quiet_title: String = connection
            .query_row(
                "SELECT title FROM sessions WHERE id = ?1",
                params![quiet_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            quiet_title, "untouched",
            "a session nobody touched was not rewritten"
        );
        drop(connection);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_session_changed_without_the_accessor_is_not_written() {
        // The dirty set is the contract: bypassing `session_mut` means the
        // change does not reach disk. This pins that so the invariant is
        // visible rather than discovered later as data loss.
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        state.sessions[0].begin_turn("First");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        state.sessions[0].title = "bypassed".into();
        store.save(&mut state).unwrap();
        assert_eq!(
            store_in(&directory).load().unwrap().sessions[0].title,
            "New task",
            "an unmarked change stays in memory"
        );

        // Going through the accessor persists it.
        state.session_mut(id).unwrap().title = "marked".into();
        store.save(&mut state).unwrap();
        assert_eq!(
            store_in(&directory).load().unwrap().sessions[0].title,
            "marked"
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn renaming_a_skeleton_updates_metadata_without_erasing_its_transcript() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        state.sessions[0].begin_turn("Keep this transcript");
        state.sessions[0].push_message(MessageRole::Assistant, "still here");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        assert!(!restored.sessions[0].detail_loaded);
        assert!(restored.session_mut(id).unwrap().set_title("Renamed task"));
        reopened.save(&mut restored).unwrap();

        let checked = load_hydrated(&store_in(&directory));
        assert_eq!(checked.sessions[0].title, "Renamed task");
        assert!(
            checked.sessions[0]
                .messages
                .iter()
                .any(|message| message.content == "still here")
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_new_session_is_written_even_without_being_marked() {
        // Safety net: a session with no row yet is always written, so a missed
        // mark can never lose a whole session.
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Unmarked");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        state.dirty_sessions.clear();

        store.save(&mut state).unwrap();

        assert_eq!(store_in(&directory).load().unwrap().sessions.len(), 1);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn app_settings_and_app_managed_state_live_in_separate_json_files() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.theme = ThemePreference::Light;
        state.language = AppLanguage::SimplifiedChinese;
        state.sidebar_width = 301.0;
        store.save(&mut state).unwrap();

        let settings = directory.join("app.json");
        let text = fs::read_to_string(&settings).unwrap();
        assert!(
            text.contains('\n'),
            "settings are pretty-printed for editing"
        );
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["theme"], "light");
        assert_eq!(value["language"], "simplified-chinese");
        for daemon_key in [
            "disabled_providers",
            "provider_binary_overrides",
            "provider_system_prompts",
        ] {
            assert!(
                value.get(daemon_key).is_none(),
                "{daemon_key} leaked into app.json"
            );
        }
        for app_managed_key in [
            "version",
            "app_state_version",
            "selected_project",
            "selected_session",
            "last_provider",
            "last_model",
            "last_reasoning_effort",
            "last_service_tier",
            "last_context_window",
            "remembered_model_traits",
            "sidebar_visible",
            "projects_visible",
            "right_panel_visible",
            "sidebar_width",
            "right_panel_width",
        ] {
            assert!(
                value.get(app_managed_key).is_none(),
                "{app_managed_key} leaked into app.json"
            );
        }

        let app_state: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("state.json")).unwrap()).unwrap();
        assert_eq!(app_state["sidebar_width"], 301.0);
        assert_eq!(app_state["app_state_version"], APP_STATE_VERSION);
        for setting_key in [
            "favorite_models",
            "theme",
            "language",
            "disabled_providers",
            "provider_binary_overrides",
            "provider_system_prompts",
        ] {
            assert!(
                app_state.get(setting_key).is_none(),
                "{setting_key} leaked into state.json"
            );
        }

        // A hand edit is picked up on the next load.
        let edited = text.replace("simplified-chinese", "english");
        fs::write(&settings, edited).unwrap();
        let restored = store_in(&directory).load().unwrap();
        assert_eq!(restored.language, AppLanguage::English);
        assert_eq!(restored.sidebar_width, 301.0);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn app_state_changes_do_not_rewrite_app_settings() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        store.save(&mut state).unwrap();

        let settings_path = directory.join("app.json");
        let mut user_document: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        user_document["future_setting"] = serde_json::Value::Bool(true);
        let user_document = serde_json::to_vec(&user_document).unwrap();
        fs::write(&settings_path, &user_document).unwrap();

        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        restored.sidebar_width = 333.0;
        reopened.save(&mut restored).unwrap();

        assert_eq!(fs::read(&settings_path).unwrap(), user_document);
        let app_state: serde_json::Value =
            serde_json::from_slice(&fs::read(directory.join("state.json")).unwrap()).unwrap();
        assert_eq!(app_state["sidebar_width"], 333.0);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn migrations_run_once_and_are_recorded() {
        let connection = Connection::open_in_memory().unwrap();

        assert_eq!(
            apply_migrations(&connection).unwrap(),
            MIGRATIONS.len(),
            "all run on a fresh database"
        );

        let recorded: Vec<String> = connection
            .prepare("SELECT tag FROM migrations ORDER BY tag")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(
            recorded,
            MIGRATIONS
                .iter()
                .map(|(tag, _)| tag.to_string())
                .collect::<Vec<_>>()
        );

        // Re-running is a no-op; a second CREATE TABLE would otherwise error.
        assert_eq!(apply_migrations(&connection).unwrap(), 0);
    }

    #[test]
    fn recorded_migrations_are_skipped() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(MIGRATIONS_TABLE).unwrap();
        // Claim every migration already ran. The tables do not exist, so
        // anything that did run would fail loudly.
        for (tag, _) in MIGRATIONS {
            connection
                .execute(
                    "INSERT INTO migrations(tag, applied_at) VALUES(?1, 0)",
                    params![tag],
                )
                .unwrap();
        }

        assert_eq!(apply_migrations(&connection).unwrap(), 0);
        assert!(
            connection
                .query_row::<i64, _, _>("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
                .is_err(),
            "nothing ran, so the schema was never created"
        );
    }

    #[test]
    fn backup_schema_rejects_unknown_tags_even_with_an_old_numeric_prefix() {
        let connection = Connection::open_in_memory().unwrap();
        apply_migrations(&connection).unwrap();
        validate_backup_schema(&connection).unwrap();
        for tag in ["0003_unknown_branch", "0014_future", "future-unknown"] {
            connection
                .execute(
                    "INSERT INTO migrations(tag, applied_at) VALUES(?1, 0)",
                    params![tag],
                )
                .unwrap();
            let error = validate_backup_schema(&connection).unwrap_err();
            assert!(error.to_string().contains(tag));
            connection
                .execute("DELETE FROM migrations WHERE tag = ?1", params![tag])
                .unwrap();
        }
    }

    #[test]
    fn an_unrecorded_non_idempotent_migration_reports_its_tag() {
        let connection = Connection::open_in_memory().unwrap();
        apply_migrations(&connection).unwrap();

        // A missing record is an inconsistent database, not a recoverable
        // interrupted transaction. Use the stable, non-idempotent baseline.
        let (tag, _) = MIGRATIONS[0];
        connection
            .execute("DELETE FROM migrations WHERE tag = ?1", params![tag])
            .unwrap();
        let error = apply_migrations(&connection).unwrap_err();
        assert!(
            error.to_string().contains(tag),
            "the failure names the migration: {error}"
        );
    }

    #[test]
    fn a_failed_migration_record_rolls_back_schema_and_resumes_after_reopening() {
        let directory = temporary_directory();
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("app.db");
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(MIGRATIONS_TABLE).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_migration_record BEFORE INSERT ON migrations
                 WHEN (SELECT COUNT(*) FROM migrations) = 1
                 BEGIN SELECT RAISE(ABORT, 'simulated migration record failure'); END;",
            )
            .unwrap();

        // The baseline commits, then the next migration's SQL succeeds but
        // recording it fails. Its schema changes must roll back with its tag.
        let error = apply_migrations(&connection).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("simulated migration record failure")
        );
        assert_eq!(
            connection
                .query_row::<String, _, _>("SELECT tag FROM migrations", [], |row| row.get(0))
                .unwrap(),
            MIGRATIONS[0].0
        );
        assert_eq!(
            connection
                .query_row::<i64, _, _>("SELECT COUNT(*) FROM migrations", [], |row| row.get(0))
                .unwrap(),
            1
        );
        assert!(
            connection
                .prepare("SELECT auto_title FROM sessions")
                .is_err()
        );
        drop(connection);

        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch("DROP TRIGGER fail_migration_record")
            .unwrap();
        assert_eq!(apply_migrations(&connection).unwrap(), MIGRATIONS.len() - 1);
        connection
            .prepare("SELECT auto_title FROM sessions")
            .unwrap();
        assert_eq!(apply_migrations(&connection).unwrap(), 0);
        drop(connection);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn auto_title_migration_preserves_existing_generated_titles_as_fallbacks() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(MIGRATIONS_TABLE).unwrap();
        connection.execute_batch(MIGRATIONS[0].1).unwrap();
        connection
            .execute(
                "INSERT INTO migrations(tag, applied_at) VALUES(?1, 0)",
                params![MIGRATIONS[0].0],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO sessions(
                    id, project_id, title, provider, model, status,
                    created_at, updated_at, last_reply_at
                 ) VALUES('session-1', 'project-1', 'Investigate the parser',
                          'codex', NULL, 'idle', 1, 1, NULL)",
                [],
            )
            .unwrap();

        assert_eq!(apply_migrations(&connection).unwrap(), MIGRATIONS.len() - 1);
        let (title, auto_title): (String, Option<String>) = connection
            .query_row(
                "SELECT title, auto_title FROM sessions WHERE id = 'session-1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, AgentSession::DEFAULT_TITLE);
        assert_eq!(auto_title.as_deref(), Some("Investigate the parser"));
    }

    fn tool_block(title: &str, output: &str) -> TranscriptBlock {
        let mut activity =
            ActivityItem::new(Some(title.into()), ActivityKind::Command, title, None, true);
        activity.output = Some(output.into());
        TranscriptBlock {
            after_message: 1,
            turn_id: None,
            activities: vec![activity],
        }
    }

    fn block_rows(directory: &Path) -> Vec<(i64, String)> {
        let connection = Connection::open(directory.join("app.db")).unwrap();
        let mut statement = connection
            .prepare("SELECT position, data FROM transcript_blocks ORDER BY position")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn block_outputs(session: &AgentSession) -> Vec<Option<&str>> {
        session
            .transcript_blocks
            .iter()
            .map(|block| block.activities[0].output.as_deref())
            .collect()
    }

    #[test]
    fn transcript_blocks_round_trip_through_their_own_table() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].transcript_blocks = vec![tool_block("ls", "a"), tool_block("cat", "b")];
        store.save(&mut state).unwrap();
        // Saving must hand the session back whole.
        assert_eq!(state.sessions[0].transcript_blocks.len(), 2);
        assert!(!state.sessions[0].messages.is_empty());

        let connection = Connection::open(directory.join("app.db")).unwrap();
        let data: String = connection
            .query_row("SELECT data FROM session_details LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            !serde_json::from_str::<serde_json::Value>(&data)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("transcript_blocks"),
            "blocks live only in their own table"
        );
        drop(connection);
        assert_eq!(block_rows(&directory).len(), 2);

        let restored = load_hydrated(&store_in(&directory));
        assert_eq!(
            block_outputs(&restored.sessions[0]),
            vec![Some("a"), Some("b")]
        );
        fs::remove_dir_all(directory).unwrap();
    }

    /// The point of the table: a streaming save rewrites the block that grew,
    /// not the megabytes of settled history before it.
    #[test]
    fn a_streaming_save_writes_only_the_blocks_that_changed() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].transcript_blocks = vec![
            tool_block("one", "1"),
            tool_block("two", "2"),
            tool_block("three", "3"),
        ];
        store.save(&mut state).unwrap();

        let changes = |store: &StateStore| {
            store
                .storage
                .lock()
                .as_ref()
                .unwrap()
                .connection
                .query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };

        // Nothing but the session row and its small detail row.
        state.mark_session_dirty(id);
        let before = changes(&store);
        store.save(&mut state).unwrap();
        assert_eq!(changes(&store) - before, 2);

        // The tail grows and a new block arrives: two block rows.
        let session = state.session_mut(id).unwrap();
        session.transcript_blocks[2].activities[0].output = Some("3 and more".into());
        session.transcript_blocks.push(tool_block("four", "4"));
        let before = changes(&store);
        store.save(&mut state).unwrap();
        assert_eq!(changes(&store) - before, 4);

        // A rewind drops the tail rows too.
        state.session_mut(id).unwrap().transcript_blocks.truncate(1);
        store.save(&mut state).unwrap();
        assert_eq!(block_rows(&directory).len(), 1);

        let restored = load_hydrated(&store_in(&directory));
        assert_eq!(block_outputs(&restored.sessions[0]), vec![Some("1")]);
        fs::remove_dir_all(directory).unwrap();
    }

    /// Sessions saved before the table existed keep their blocks in the detail
    /// JSON. They must still open, and the next save must move them — over any
    /// rows a different connection left behind.
    #[test]
    fn blocks_stored_in_the_detail_row_are_read_and_moved_on_the_next_save() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].transcript_blocks = vec![tool_block("stale", "stale")];
        store.save(&mut state).unwrap();
        drop(store);

        // Rewrite the row the way an older build would have.
        let mut legacy = state.sessions[0].clone();
        legacy.transcript_blocks = vec![tool_block("old", "x"), tool_block("old", "y")];
        legacy.messages.clear();
        let connection = Connection::open(directory.join("app.db")).unwrap();
        connection
            .execute(
                "UPDATE session_details SET data = ?1",
                params![serde_json::to_string(&legacy).unwrap()],
            )
            .unwrap();
        drop(connection);

        let store = store_in(&directory);
        let mut restored = load_hydrated(&store);
        assert_eq!(
            block_outputs(&restored.sessions[0]),
            vec![Some("x"), Some("y")]
        );

        restored.mark_session_dirty(id);
        store.save(&mut restored).unwrap();
        let rows = block_rows(&directory);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].1.contains("\"x\"") && rows[1].1.contains("\"y\""));
        let reopened = load_hydrated(&store_in(&directory));
        assert_eq!(
            block_outputs(&reopened.sessions[0]),
            vec![Some("x"), Some("y")]
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn messages_round_trip_through_their_own_table() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].push_message(MessageRole::User, "how do I center a div");
        state.sessions[0].push_message(MessageRole::Assistant, "flexbox");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let expected = state.sessions[0].messages.clone();
        store.save(&mut state).unwrap();

        // The JSON column must not carry a second copy that could drift.
        let connection = Connection::open(directory.join("app.db")).unwrap();
        let data: String = connection
            .query_row("SELECT data FROM session_details LIMIT 1", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(
            !serde_json::from_str::<serde_json::Value>(&data)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("messages"),
            "messages live only in their own table"
        );
        drop(connection);

        let restored = load_hydrated(&store_in(&directory));
        let messages = &restored.sessions[0].messages;
        assert_eq!(messages.len(), expected.len());
        assert!(expected.len() >= 2, "the turn and both replies are present");
        for (restored, expected) in messages.iter().zip(&expected) {
            assert_eq!(restored.id, expected.id);
            assert_eq!(restored.role, expected.role);
            assert_eq!(restored.content, expected.content);
            assert_eq!(restored.turn_id, expected.turn_id);
            assert_eq!(restored.created_at, expected.created_at);
            assert_eq!(restored.streaming, expected.streaming);
        }

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn token_metadata_survives_storage_queueing_and_metadata_only_edits() {
        use raku_protocol::composer::{PromptToken, PromptTokenKind};
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let tokens = vec![PromptToken {
            start: 4,
            end: 11,
            kind: PromptTokenKind::Skill,
            name: "deploy".into(),
        }];
        let session = &mut state.sessions[0];
        session.begin_turn_with_tokens(
            "use @deploy @attachment",
            Some("use @deploy".into()),
            Vec::new(),
            tokens.clone(),
        );
        session
            .queued_messages
            .push(crate::model::QueuedMessage::new("use @deploy").with_tokens(tokens.clone()));
        store.save(&mut state).unwrap();
        let restored = load_hydrated(&store_in(&directory));
        assert_eq!(restored.sessions[0].messages[0].tokens, tokens);
        assert_eq!(restored.sessions[0].queued_messages[0].tokens, tokens);
        let session_id = state.sessions[0].id;
        state.session_mut(session_id).unwrap().messages[0].tokens[0].kind = PromptTokenKind::File;
        store.save(&mut state).unwrap();
        let restored = load_hydrated(&store_in(&directory));
        assert_eq!(
            restored.sessions[0].messages[0].tokens[0].kind,
            PromptTokenKind::File
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn preview_keeps_unicode_hits_visible_and_bounds_long_pastes() {
        let text = format!("{}变化 Raku{}", "的🦀".repeat(4000), "后".repeat(4000));
        let excerpt = preview_excerpt(&text, "变化 raku", true);
        assert!(excerpt.starts_with('…') && excerpt.ends_with('…'));
        assert!(excerpt.find("变化 Raku").unwrap() < 200);
        assert!(excerpt.len() <= 8192 + 6);
        assert!(preview_excerpt(&text, "", false).len() <= 1024 + 3);
        assert_eq!(preview_excerpt("短消息", "", true), "短消息");
    }

    #[test]
    fn preview_loads_only_the_requested_exchange_and_rejects_stale_anchors() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let session = &mut state.sessions[0];
        let id = session.id;
        session.begin_turn("First");
        session.push_message(MessageRole::Assistant, "Previous");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        session.begin_turn("变化");
        session.push_message(MessageRole::Assistant, "Next");
        session.push_message(MessageRole::System, "Hidden");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        let target = session.messages[2].id;
        let hidden = session.messages[4].id;
        store.save(&mut state).unwrap();
        let rows = store.session_preview(id, Some(target), "变化").unwrap();
        assert_eq!(
            rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            ["Previous", "变化", "Next"]
        );
        assert_eq!(rows[1].id, target);
        assert_eq!(rows[1].role, MessageRole::User);
        let latest = store.session_preview(id, None, "").unwrap();
        assert_eq!(latest.len(), 2);
        assert_eq!(latest[0].id, target);
        assert!(
            store
                .session_preview(id, Some(hidden), "")
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .session_preview(id, Some(Uuid::new_v4()), "")
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .session_preview(Uuid::new_v4(), Some(target), "")
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn scoped_search_restricts_before_ranking_and_retains_each_bookmark() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project = state.projects[0].id;
        let session = &mut state.sessions[0];
        session.begin_turn("user 搜索 needle");
        session.push_message(MessageRole::Assistant, "assistant 搜索 needle");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        session.messages[0].created_at = 200;
        session.messages[1].created_at = 100;
        let user = session.messages[0].id;
        let reply = session.messages[1].id;

        let other = Project::from_path("/tmp/other".into());
        let mut task = AgentSession::new(other.id, ProviderKind::Codex);
        task.begin_turn("other 搜索 needle");
        task.messages[0].created_at = 50;
        task.finish_active_turn(crate::model::TurnStatus::Completed);
        state.projects.push(other);
        state.sessions.push(task);
        store.save(&mut state).unwrap();
        let mut filter = MessageSearchFilters {
            projects: Some(vec![project]),
            since: Some(100),
            before: Some(200),
            bookmarks: None,
            offset: 0,
        };
        let hits = store.session_message_search(filter.clone(), "搜索 needle".into(), 1)().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, reply);
        filter.before = None;
        filter.since = Some(200);
        let hits = store.session_message_search(filter.clone(), "搜索 needle".into(), 1)().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, user);
        filter.bookmarks = Some(vec![user, reply]);
        assert_eq!(
            store.session_message_search(filter.clone(), String::new(), 10)()
                .unwrap()
                .len(),
            1
        );
        filter.since = None;
        filter.bookmarks = Some(vec![reply, user, Uuid::new_v4()]);
        let hits = store.session_message_search(filter.clone(), String::new(), 10)().unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.message_id).collect::<Vec<_>>(),
            vec![user, reply]
        );
        assert!(hits[0].snippet.starts_with("user"));
        filter.offset = 1;
        let page = store.session_message_search(filter.clone(), String::new(), 1)().unwrap();
        assert_eq!(page, hits[1..]);
        filter.offset = 0;
        let hits = store.session_message_search(filter.clone(), "assistant".into(), 10)().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, reply);
        filter.projects = Some(vec![]);
        assert!(
            store.session_message_search(filter, "needle".into(), 10)()
                .unwrap()
                .is_empty()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn message_search_reads_skeleton_history_and_prefers_user_matches() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.projects[0].id;
        let user_match_id = state.sessions[0].id;
        state.sessions[0].begin_turn("Older user needle at 100%_literal");
        state.sessions[0].push_message(MessageRole::Assistant, "Newer assistant needle");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);

        let mut assistant_match = AgentSession::new(project_id, ProviderKind::Codex);
        let assistant_match_id = assistant_match.id;
        assistant_match.begin_turn("Ordinary prompt");
        assistant_match.push_message(MessageRole::System, "System needle is private");
        assistant_match.push_message(MessageRole::Assistant, "Streaming needle");
        assistant_match.messages.last_mut().unwrap().streaming = true;
        assistant_match.push_message(MessageRole::Assistant, "Final assistant needle");
        assistant_match.finish_active_turn(crate::model::TurnStatus::Completed);
        state.sessions.push(assistant_match);
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let skeletons = reopened.load().unwrap();
        assert!(
            skeletons
                .sessions
                .iter()
                .all(|session| !session.detail_loaded)
        );
        assert!(
            skeletons
                .sessions
                .iter()
                .all(|session| session.messages.is_empty())
        );

        let matches =
            reopened.session_message_search(Default::default(), "needle".into(), 50)().unwrap();
        assert_eq!(
            matches
                .iter()
                .map(|matched| (matched.session_id, matched.source))
                .collect::<Vec<_>>(),
            vec![
                (user_match_id, MessageRole::User),
                (assistant_match_id, MessageRole::Assistant),
            ]
        );
        assert!(matches[0].snippet.contains("user needle"));
        assert!(matches[1].snippet.contains("Final assistant needle"));
        assert!(!matches[1].snippet.contains("Streaming"));
        assert!(!matches[1].snippet.contains("System"));
        assert_eq!(
            reopened.session_message_search(Default::default(), "100%_literal".into(), 50)()
                .unwrap()
                .iter()
                .map(|matched| matched.session_id)
                .collect::<Vec<_>>(),
            vec![user_match_id],
            "SQL wildcard characters are searched literally"
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn message_search_leaves_out_side_chats_and_subagents() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.projects[0].id;
        let task_id = state.sessions[0].id;
        state.sessions[0].begin_turn("Task needle");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);

        // Children carry newer copies of the same text; they must not use up
        // the limit ahead of the task that is actually listed.
        let mut side_chat = AgentSession::new(project_id, ProviderKind::Pi);
        side_chat.side_chat = Some(crate::model::SideChatOrigin {
            parent_session_id: task_id,
            anchor: None,
        });
        side_chat.begin_turn("Side chat needle");
        side_chat.finish_active_turn(crate::model::TurnStatus::Completed);
        let mut subagent = AgentSession::new(project_id, ProviderKind::Pi);
        subagent.subagent = Some(crate::model::SubagentOrigin {
            parent_session_id: task_id,
            call_id: None,
            agent: "explore".into(),
            description: "Find needle".into(),
            read_only: true,
            background: false,
            delivered: true,
            worked_seconds: None,
            resumed_calls: Vec::new(),
            scheduled_run: None,
        });
        subagent.begin_turn("Subagent needle");
        subagent.finish_active_turn(crate::model::TurnStatus::Completed);
        state.sessions.push(side_chat);
        state.sessions.push(subagent);
        store.save(&mut state).unwrap();

        let matches =
            store_in(&directory).session_message_search(Default::default(), "needle".into(), 1)()
                .unwrap();
        assert_eq!(
            matches
                .iter()
                .map(|matched| matched.session_id)
                .collect::<Vec<_>>(),
            vec![task_id]
        );

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn message_search_snippets_center_the_literal_query_and_stay_bounded() {
        let text = format!("{}100%_needle{}", "before ".repeat(80), " after".repeat(80));
        let snippet = build_session_search_snippet(&text, "100%_needle");
        assert!(snippet.starts_with('…'));
        assert!(snippet.ends_with('…'));
        assert!(snippet.contains("100%_needle"));
        assert!(snippet.chars().count() <= SESSION_SEARCH_SNIPPET_CHARS);
    }

    #[test]
    fn message_search_snippets_keep_cjk_matches_near_the_visible_start() {
        let prefix = "英伟达资本开支周期与市场情绪分析".repeat(5); // 80 CJK chars (160 columns)
        let text = format!("{prefix}此时丑闻尚未爆发，后来才发布道歉声明。");
        assert!(text.chars().count() < SESSION_SEARCH_SNIPPET_CHARS);
        let snippet = build_session_search_snippet(&text, "道歉");
        assert!(snippet.starts_with('…'));
        let match_byte = snippet.find("道歉").expect("keyword must stay in snippet");
        let cols_before: usize = snippet[..match_byte]
            .chars()
            .skip(1) // leading ellipsis
            .map(char_display_width)
            .sum();
        assert!(
            cols_before <= SESSION_SEARCH_CONTEXT_BEFORE_COLUMNS,
            "expected at most {SESSION_SEARCH_CONTEXT_BEFORE_COLUMNS} columns before match, got {cols_before} in {snippet:?}"
        );
    }

    #[test]
    fn message_search_supports_multi_term_queries_and_prefers_exact_phrase() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.projects[0].id;

        let scattered_id = state.sessions[0].id;
        state.sessions[0].begin_turn("英伟达股价大跌后，高管回应并发表道歉声明");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        state.sessions[0].updated_at = 200;

        let mut phrase = AgentSession::new(project_id, ProviderKind::Codex);
        let phrase_id = phrase.id;
        phrase.begin_turn("讨论英伟达 道歉事件的后续影响");
        phrase.finish_active_turn(crate::model::TurnStatus::Completed);
        phrase.updated_at = 100;

        let mut partial = AgentSession::new(project_id, ProviderKind::Codex);
        partial.begin_turn("只提到了英伟达财报");
        partial.finish_active_turn(crate::model::TurnStatus::Completed);
        partial.updated_at = 300;

        state.sessions.push(phrase);
        state.sessions.push(partial);
        store.save(&mut state).unwrap();

        let matches = store_in(&directory).session_message_search(
            Default::default(),
            "英伟达 道歉".into(),
            50,
        )()
        .unwrap();
        assert_eq!(
            matches
                .iter()
                .map(|matched| matched.session_id)
                .collect::<Vec<_>>(),
            vec![phrase_id, scattered_id]
        );
        assert!(matches[0].snippet.contains("英伟达 道歉"));
        assert!(matches[1].snippet.contains("英伟达"));

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn message_search_finds_pasted_text_attachments_without_matching_json_keys() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.projects[0].id;

        let paste_only_id = state.sessions[0].id;
        state.sessions[0].begin_turn_with_presentation(
            "@/attachments/pasted-text-1234.txt",
            Some(String::new()),
            vec![MessageAttachment {
                path: PathBuf::from("/attachments/pasted-text-1234.txt"),
                mention: "/attachments/pasted-text-1234.txt".into(),
                name: "第一段背景".into(),
                is_dir: false,
                is_image: false,
                blob_reference: Some("waku-attachment:11111111-1111-4111-8111-111111111111".into()),
                pasted_text: Some("第一段背景\n关键引语：\"公开道歉\" 与 C:\\logs\\app.log".into()),
                session_id: None,
            }],
        );
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);

        let mut prompt_and_paste = AgentSession::new(project_id, ProviderKind::Codex);
        let prompt_and_paste_id = prompt_and_paste.id;
        prompt_and_paste.begin_turn_with_presentation(
            "帮我分析 @/attachments/pasted-text-5678.txt",
            Some("帮我分析".into()),
            vec![
                MessageAttachment {
                    path: PathBuf::from("/attachments/pasted-text-5678.txt"),
                    mention: "/attachments/pasted-text-5678.txt".into(),
                    name: "财报摘要".into(),
                    is_dir: false,
                    is_image: false,
                    blob_reference: Some(
                        "waku-attachment:22222222-2222-4222-8222-222222222222".into(),
                    ),
                    pasted_text: Some("财报摘要：英伟达营收超预期".into()),
                    session_id: None,
                },
                MessageAttachment {
                    path: PathBuf::from("/attachments/chart.png"),
                    mention: "/attachments/chart.png".into(),
                    name: "chart.png".into(),
                    is_dir: false,
                    is_image: true,
                    blob_reference: Some("waku-blob:abc".into()),
                    pasted_text: None,
                    session_id: None,
                },
            ],
        );
        prompt_and_paste.finish_active_turn(crate::model::TurnStatus::Completed);

        state.sessions.push(prompt_and_paste);
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);

        let preview = reopened
            .session_preview(paste_only_id, None, "公开道歉")
            .unwrap();
        assert!(preview[0].text.contains("公开道歉"));
        assert!(!preview[0].text.contains("/attachments/"));
        let preview = reopened
            .session_preview(prompt_and_paste_id, None, "英伟达")
            .unwrap();
        assert_eq!(preview[0].text, "帮我分析\n\n财报摘要：英伟达营收超预期");

        let quote_matches =
            reopened.session_message_search(Default::default(), "\"公开道歉\"".into(), 50)()
                .unwrap();
        assert_eq!(
            quote_matches
                .iter()
                .map(|matched| matched.session_id)
                .collect::<Vec<_>>(),
            vec![paste_only_id]
        );
        assert!(quote_matches[0].snippet.contains("\"公开道歉\""));
        assert!(!quote_matches[0].snippet.contains("pasted-text-1234.txt"));

        let path_matches =
            reopened.session_message_search(Default::default(), "C:\\logs\\app.log".into(), 50)()
                .unwrap();
        assert_eq!(
            path_matches
                .iter()
                .map(|matched| matched.session_id)
                .collect::<Vec<_>>(),
            vec![paste_only_id]
        );

        let cross_field_matches =
            reopened.session_message_search(Default::default(), "分析 英伟达".into(), 50)()
                .unwrap();
        assert_eq!(
            cross_field_matches
                .iter()
                .map(|matched| matched.session_id)
                .collect::<Vec<_>>(),
            vec![prompt_and_paste_id]
        );
        assert!(cross_field_matches[0].snippet.contains("帮我分析"));
        assert!(cross_field_matches[0].snippet.contains("英伟达"));
        assert!(
            !cross_field_matches[0]
                .snippet
                .contains("pasted-text-5678.txt")
        );

        for metadata_only in ["pasted_text", "is_image", "waku-blob"] {
            assert!(
                reopened.session_message_search(Default::default(), metadata_only.into(), 50)()
                    .unwrap()
                    .is_empty(),
                "attachment metadata key `{metadata_only}` must not match"
            );
        }

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn prompt_activity_counts_each_prompt_once_in_the_session_it_was_sent_in() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let project_id = state.sessions[0].project_id;
        let slice = PromptActivity::SLICE_SECONDS as u64;

        let source = &mut state.sessions[0];
        let source_id = source.id;
        source.created_at = slice * 10;
        for (prompt, at) in [
            ("one", slice * 10),
            ("two", slice * 11 - 1),
            ("three", slice * 11),
        ] {
            source.begin_turn(prompt);
            source.messages.last_mut().unwrap().created_at = at;
            source.push_message(MessageRole::Assistant, "Reply");
            source.messages.last_mut().unwrap().created_at = at;
            source.finish_active_turn(crate::model::TurnStatus::Completed);
        }

        // A fork carries prompts from before it existed.
        let mut fork = AgentSession::new(project_id, ProviderKind::Codex);
        let fork_id = fork.id;
        fork.created_at = slice * 20;
        for (prompt, at) in [("one", slice * 10), ("continue", slice * 20)] {
            fork.begin_turn(prompt);
            fork.messages.last_mut().unwrap().created_at = at;
            fork.finish_active_turn(crate::model::TurnStatus::Completed);
        }
        state.sessions.push(fork);
        store.save(&mut state).unwrap();

        let mut activity = store.prompt_activity().unwrap();
        activity.sort_by_key(|slice| slice.at);
        let slice = slice as i64;
        assert_eq!(
            activity,
            [
                (source_id, slice * 10, 2),
                (source_id, slice * 11, 1),
                (fork_id, slice * 20, 1),
            ]
            .map(|(session_id, at, prompts)| PromptActivity {
                session_id,
                at,
                prompts,
            })
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn message_search_handles_multiple_pasted_attachments_in_one_message() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let session_id = state.sessions[0].id;

        state.sessions[0].begin_turn_with_presentation(
            "@/attachments/pasted-1.txt @/attachments/pasted-2.txt",
            Some(String::new()),
            vec![
                MessageAttachment {
                    path: PathBuf::from("/attachments/pasted-1.txt"),
                    mention: "/attachments/pasted-1.txt".into(),
                    name: "第一份资料".into(),
                    is_dir: false,
                    is_image: false,
                    blob_reference: None,
                    pasted_text: Some("第一份资料：苹果供应链".into()),
                    session_id: None,
                },
                MessageAttachment {
                    path: PathBuf::from("/attachments/pasted-2.txt"),
                    mention: "/attachments/pasted-2.txt".into(),
                    name: "第二份资料".into(),
                    is_dir: false,
                    is_image: false,
                    blob_reference: None,
                    pasted_text: Some("第二份资料：台积电产能".into()),
                    session_id: None,
                },
            ],
        );
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);

        let second_only =
            reopened.session_message_search(Default::default(), "台积电".into(), 50)().unwrap();
        assert_eq!(second_only.len(), 1);
        assert_eq!(second_only[0].session_id, session_id);
        assert!(second_only[0].snippet.contains("台积电"));
        assert!(!second_only[0].snippet.contains("苹果供应链"));

        let cross_attachment =
            reopened.session_message_search(Default::default(), "苹果 台积电".into(), 50)()
                .unwrap();
        assert_eq!(cross_attachment.len(), 1);
        assert_eq!(cross_attachment[0].session_id, session_id);
        assert!(cross_attachment[0].snippet.contains("苹果供应链"));
        assert!(cross_attachment[0].snippet.contains("台积电"));

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn truncating_a_conversation_drops_the_orphaned_message_rows() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("First");
        state.sessions[0].push_message(MessageRole::User, "one");
        state.sessions[0].push_message(MessageRole::Assistant, "two");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        let id = state.sessions[0].id;
        state.session_mut(id).unwrap().messages.truncate(1);
        store.save(&mut state).unwrap();

        let connection = Connection::open(directory.join("app.db")).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "the tail row was deleted, not left behind");
        drop(connection);

        assert_eq!(
            load_hydrated(&store_in(&directory)).sessions[0]
                .messages
                .len(),
            1
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn deleting_a_session_removes_its_messages() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Keep");
        state.sessions[0].push_message(MessageRole::User, "keep me");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let mut extra = state.new_session(state.projects[0].id, ProviderKind::Codex);
        extra.begin_turn("Remove");
        extra.push_message(MessageRole::User, "delete me");
        extra.finish_active_turn(crate::model::TurnStatus::Completed);
        let removed_id = extra.id;
        state.sessions.push(extra);
        store.save(&mut state).unwrap();

        state.sessions.retain(|session| session.id != removed_id);
        store.save(&mut state).unwrap();

        let connection = Connection::open(directory.join("app.db")).unwrap();
        let orphans: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
                params![removed_id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_message_edit_alone_marks_the_session_dirty() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Ask");
        state.sessions[0].push_message(MessageRole::User, "before");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store.save(&mut state).unwrap();

        // Nothing outside the message list changes, so the session JSON is
        // identical; only the message row differs.
        let id = state.sessions[0].id;
        state.session_mut(id).unwrap().messages[0].content = "after".into();
        store.save(&mut state).unwrap();

        assert_eq!(
            load_hydrated(&store_in(&directory)).sessions[0].messages[0].content,
            "after"
        );
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn promoted_columns_match_the_json_payload() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].title = "Investigate the parser".into();
        state.sessions[0].auto_title = Some("Provider fallback".into());
        state.sessions[0].model = Some("gpt-5.6-luna".into());
        state.sessions[0].begin_turn("Go");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let session = state.sessions[0].clone();
        store.save(&mut state).unwrap();

        let connection = Connection::open(directory.join("app.db")).unwrap();
        let columns = connection
            .query_row(
                "SELECT title, auto_title, provider, model, status,
                        created_at, updated_at, last_reply_at
                 FROM sessions WHERE id = ?1",
                params![session.id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                    ))
                },
            )
            .unwrap();
        let (title, auto_title, provider, model, status, created, updated, last_reply) = columns;

        assert_eq!(title, "Investigate the parser");
        assert_eq!(auto_title.as_deref(), Some("Provider fallback"));
        assert_eq!(provider, tag_of(session.provider));
        assert_eq!(model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(status, tag_of(session.status));
        assert_eq!(created as u64, session.created_at);
        assert_eq!(updated as u64, session.updated_at);
        assert_eq!(last_reply.map(|at| at as u64), session.last_reply_at);
        assert!(last_reply.is_some(), "a submitted turn sets last_reply_at");

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn last_reply_at_tracks_turn_activity_not_every_edit() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        assert!(session.last_reply_at.is_none(), "no turn yet");

        session.begin_turn("Ask");
        let submitted_at = session.last_reply_at.expect("submission recorded");
        assert_eq!(submitted_at, session.turns.last().unwrap().started_at);
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        let replied_at = session.last_reply_at.expect("reply recorded");
        assert!(replied_at >= submitted_at);

        // A later edit moves updated_at but must not look like a new reply.
        session.title = "Renamed".into();
        session.updated_at = replied_at + 500;
        assert_eq!(session.last_reply_at, Some(replied_at));

        // A second turn moves it immediately, before that turn finishes.
        session.begin_turn("Again");
        assert!(session.last_reply_at >= Some(replied_at));
        session.finish_active_turn(crate::model::TurnStatus::Failed);
        assert!(session.last_reply_at >= Some(replied_at));
    }

    #[test]
    fn last_reply_at_is_derived_for_sessions_stored_without_it() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("Ask");
        session.finish_active_turn(crate::model::TurnStatus::Completed);
        let completed_at = session.turns.last().unwrap().completed_at.unwrap();

        // Drop the field, as a session written before it existed would be.
        session.last_reply_at = None;
        session.backfill_last_reply_at();
        assert_eq!(session.last_reply_at, Some(completed_at));

        // A session that never ran has nothing to derive.
        let mut fresh = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        fresh.backfill_last_reply_at();
        assert!(fresh.last_reply_at.is_none());

        // A running legacy turn still has submission activity to recover.
        fresh.begin_turn("Ask");
        let started_at = fresh.turns.last().unwrap().started_at;
        fresh.last_reply_at = None;
        fresh.backfill_last_reply_at();
        assert_eq!(fresh.last_reply_at, Some(started_at));
    }

    #[test]
    fn sessions_can_be_listed_without_deserializing_transcripts() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("First");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let mut second = state.new_session(state.projects[0].id, ProviderKind::Codex);
        second.title = "Newer".into();
        second.begin_turn("Second");
        second.finish_active_turn(crate::model::TurnStatus::Completed);
        second.updated_at = state.sessions[0].updated_at + 100;
        state.sessions.push(second);
        store.save(&mut state).unwrap();

        let connection = Connection::open(directory.join("app.db")).unwrap();
        let mut statement = connection
            .prepare("SELECT title FROM sessions ORDER BY updated_at DESC")
            .unwrap();
        let titles: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect();

        assert_eq!(titles.first().map(String::as_str), Some("Newer"));
        assert_eq!(titles.len(), 2);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn reopening_does_not_rewrite_untouched_sessions() {
        let directory = temporary_directory();
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Stored");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        store_in(&directory).save(&mut state).unwrap();

        // A fresh store reloads and then saves without any edits in between.
        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        assert!(
            restored.dirty_sessions.is_empty(),
            "loading marks nothing dirty"
        );

        let connection = Connection::open(directory.join("app.db")).unwrap();
        connection
            .execute_batch("UPDATE sessions SET title = 'untouched'")
            .unwrap();
        reopened.save(&mut restored).unwrap();

        let title: String = connection
            .query_row("SELECT title FROM sessions LIMIT 1", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            title, "untouched",
            "no row was rewritten after a plain load"
        );
        drop(connection);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn large_images_are_externalized_and_referenced() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let payload = vec![9u8; 64 * 1024];
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&payload)
        );
        state.sessions[0].begin_turn("Screenshot");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let id = state.sessions[0].id;
        state
            .session_mut(id)
            .unwrap()
            .transcript_blocks
            .push(TranscriptBlock {
                after_message: 0,
                turn_id: None,
                activities: vec![
                    ActivityItem::new(None, ActivityKind::Tool, "Screenshot", None, true)
                        .with_image_urls(vec![data_url]),
                ],
            });

        store.save(&mut state).unwrap();

        let restored = load_hydrated(&store_in(&directory));
        let activities = &restored.sessions[0].transcript_blocks[0].activities;
        let reference = &activities[0].image_urls[0];
        assert!(crate::blob_store::is_blob_reference(reference));
        let path = store.blobs().path_for(reference).unwrap();
        assert_eq!(fs::read(path).unwrap(), payload);

        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn blank_sessions_stay_runtime_only() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));

        store.save(&mut state).unwrap();
        let restored = store_in(&directory).load().unwrap();

        assert!(restored.sessions.is_empty());
        assert!(restored.selected_session.is_none());
        assert_eq!(restored.selected_project, state.selected_project);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn quitting_on_a_draft_relaunches_to_the_new_session_page() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let started_id = state.sessions[0].id;
        state.sessions[0].begin_turn("Persist this session");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let draft = state.new_session(state.projects[0].id, ProviderKind::Codex);
        state.selected_session = Some(draft.id);
        state.sessions.push(draft);

        store.save(&mut state).unwrap();
        let restored = store_in(&directory).load().unwrap();

        // Only the started session earned a row, and the draft selection was
        // stored as no selection so launch recreates the new-session page.
        assert_eq!(restored.sessions.len(), 1);
        assert_eq!(restored.sessions[0].id, started_id);
        assert_eq!(restored.selected_session, None);

        let relaunched = store_in(&directory).load_or_fresh(PathBuf::from("/tmp/project"));
        let selected = relaunched.selected_session.expect("draft selected");
        assert_ne!(selected, started_id);
        let session = relaunched
            .sessions
            .iter()
            .find(|session| session.id == selected)
            .expect("draft exists");
        assert!(!session.has_started());
        assert_eq!(session.project_id, relaunched.selected_project.unwrap());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn deleted_sessions_lose_their_row() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.sessions[0].begin_turn("Keep");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let mut extra = state.new_session(state.projects[0].id, ProviderKind::Codex);
        extra.begin_turn("Remove");
        extra.finish_active_turn(crate::model::TurnStatus::Completed);
        let removed_id = extra.id;
        state.sessions.push(extra);
        store.save(&mut state).unwrap();

        state.sessions.retain(|session| session.id != removed_id);
        store.save(&mut state).unwrap();

        let restored = store_in(&directory).load().unwrap();
        assert_eq!(restored.sessions.len(), 1);
        assert!(restored.sessions.iter().all(|s| s.id != removed_id));
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn sessions_without_transcript_blocks_remain_compatible() {
        let session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
        let mut value = serde_json::to_value(session).unwrap();
        value.as_object_mut().unwrap().remove("transcript_blocks");

        let restored = serde_json::from_value::<AgentSession>(value).unwrap();
        assert!(restored.transcript_blocks.is_empty());
    }

    #[test]
    fn selected_model_and_traits_are_used_for_new_sessions() {
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.last_provider = ProviderKind::Claude;
        state.last_model = Some("claude-sonnet-5".into());
        state.last_reasoning_effort = Some("high".into());
        state.last_service_tier = Some("fast".into());

        let remembered = state.new_session(state.projects[0].id, ProviderKind::Claude);
        let other_provider = state.new_session(state.projects[0].id, ProviderKind::Codex);

        assert_eq!(remembered.model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(remembered.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(remembered.service_tier.as_deref(), Some("fast"));
        assert!(other_provider.model.is_none());
        assert!(other_provider.reasoning_effort.is_none());
        assert!(other_provider.service_tier.is_none());
    }

    #[test]
    fn model_traits_are_remembered_by_provider_and_model() {
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        state.remember_model_traits(
            ProviderKind::Codex,
            "gpt-5.6-sol",
            Some("max".into()),
            Some("fast".into()),
            None,
        );

        assert_eq!(
            state.model_traits_for(ProviderKind::Claude, "claude-opus-5"),
            (None, None, None),
            "a different provider starts from its own defaults"
        );
        assert_eq!(
            state.model_traits_for(ProviderKind::Codex, "gpt-5.6-terra"),
            (None, None, None),
            "a different model starts from its own defaults"
        );
        assert_eq!(
            state.model_traits_for(ProviderKind::Codex, "gpt-5.6-sol"),
            (Some("max".into()), Some("fast".into()), None),
            "switching back restores both explicit choices"
        );
    }

    #[test]
    fn missing_remembered_selection_is_backfilled_from_selected_session() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        state.sessions[0].begin_turn("Started");
        state.sessions[0].finish_active_turn(crate::model::TurnStatus::Completed);
        let session = state.session_mut(id).unwrap();
        session.model = Some("gpt-5.6-luna".into());
        session.reasoning_effort = Some("xhigh".into());
        session.service_tier = Some("fast".into());
        store.save(&mut state).unwrap();

        // Drop the remembered selection from app state, as a file written
        // before those fields existed would have.
        let app_state_path = directory.join("state.json");
        let mut app_state: serde_json::Value =
            serde_json::from_slice(&fs::read(&app_state_path).unwrap()).unwrap();
        for key in ["last_model", "last_reasoning_effort", "last_service_tier"] {
            app_state.as_object_mut().unwrap().remove(key);
        }
        fs::write(&app_state_path, serde_json::to_vec(&app_state).unwrap()).unwrap();

        let reopened = store_in(&directory);
        let mut restored = reopened.load().unwrap();
        reopened.hydrate(&mut restored.sessions[0]).unwrap();
        restored.backfill_remembered_selection();

        assert_eq!(restored.last_model.as_deref(), Some("gpt-5.6-luna"));
        assert_eq!(restored.last_reasoning_effort.as_deref(), Some("xhigh"));
        assert_eq!(restored.last_service_tier.as_deref(), Some("fast"));
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn app_bundle_root_directory_starts_with_onboarding() {
        let directory = temporary_directory();
        let state = store_in(&directory).load_or_fresh(PathBuf::from("/"));
        assert!(state.projects.is_empty());
        assert!(state.selected_session.is_none());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn session_automation_survives_list_only_reload_and_skeleton_update() {
        use crate::model::{
            AutomationAccessMode, AutomationDeliveryMode, AutomationRunOutcome, AutomationRunStep,
            AutomationSchedule, AutomationStepOutcome, ProviderKind, SessionAutomation,
        };

        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        let steps = vec![AutomationRunStep {
            action: "Run".into(),
            detail: "gh release list".into(),
            started_at: 1_700_001_790,
            duration_ms: Some(400),
            outcome: AutomationStepOutcome::Failed,
        }];
        {
            let session = state.session_mut(id).unwrap();
            session.begin_turn("Track release");
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            session.automation = Some(SessionAutomation::new(
                "Check latest release".into(),
                AutomationSchedule::EveryMinutes { minutes: 30 },
                AutomationDeliveryMode::OnlyWhenChanged,
                ProviderKind::Codex,
                Some("gpt-5".into()),
                None,
                AutomationAccessMode::ReadOnly,
                1_700_000_000,
            ));
        }
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let mut loaded = reopened.load().unwrap();
        assert!(!loaded.sessions[0].detail_loaded);
        assert_eq!(
            loaded.sessions[0]
                .automation
                .as_ref()
                .map(|r| r.prompt.as_str()),
            Some("Check latest release")
        );

        // Update automation metadata on the unhydrated skeleton and save.
        {
            let session = loaded.session_mut(id).unwrap();
            let automation = session.automation.as_mut().unwrap();
            automation.record_run(
                1_700_001_800,
                420,
                AutomationRunOutcome::NoUpdate,
                Some("Still v1.0".into()),
                Some("v1.0".into()),
                None,
            );
            automation.record_steps(steps.clone());
            session.updated_at = 1_700_001_800;
        }
        reopened.save(&mut loaded).unwrap();

        // Reload and hydrate: both the updated automation AND original messages remain intact.
        let verify = store_in(&directory);
        let mut restored = verify.load().unwrap();
        assert_eq!(
            restored.sessions[0]
                .automation
                .as_ref()
                .and_then(|r| r.last_snapshot.as_deref()),
            Some("v1.0")
        );
        verify.hydrate(&mut restored.sessions[0]).unwrap();
        assert_eq!(restored.sessions[0].messages.len(), 1);
        let automation = restored.sessions[0].automation.as_ref().unwrap();
        assert_eq!(automation.last_snapshot.as_deref(), Some("v1.0"));
        assert_eq!(automation.recent_runs[0].steps, steps);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn automation_removed_from_a_skeleton_stays_removed_after_hydration() {
        use crate::model::{
            AutomationAccessMode, AutomationDeliveryMode, AutomationSchedule, ProviderKind,
            SessionAutomation,
        };

        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        {
            let session = state.session_mut(id).unwrap();
            session.begin_turn("Track release");
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            session.automation = Some(SessionAutomation::new(
                "Check latest release".into(),
                AutomationSchedule::EveryMinutes { minutes: 30 },
                AutomationDeliveryMode::Always,
                ProviderKind::Codex,
                None,
                None,
                AutomationAccessMode::ReadOnly,
                1_700_000_000,
            ));
        }
        // A hydrated save also writes the automation into the detail row.
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let mut loaded = reopened.load().unwrap();
        assert!(!loaded.sessions[0].detail_loaded);
        {
            let session = loaded.session_mut(id).unwrap();
            assert!(session.automation.take().is_some());
            session.updated_at = 1_700_001_800;
        }
        reopened.save(&mut loaded).unwrap();

        let verify = store_in(&directory);
        let mut restored = verify.load().unwrap();
        assert!(restored.sessions[0].automation.is_none());
        verify.hydrate(&mut restored.sessions[0]).unwrap();
        assert!(restored.sessions[0].automation.is_none());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn migration_0014_drops_legacy_routine_column_and_keeps_session_data() {
        let directory = temporary_directory();
        fs::create_dir_all(&directory).unwrap();
        let db_path = directory.join("app.db");
        let connection = Connection::open(&db_path).unwrap();
        connection.execute_batch(MIGRATIONS_TABLE).unwrap();
        for (tag, sql) in MIGRATIONS {
            if *tag == "0014_session_automation" {
                break;
            }
            connection.execute_batch(sql).unwrap();
            connection
                .execute(
                    "INSERT INTO migrations(tag, applied_at) VALUES(?1, ?2)",
                    params![tag, 1_700_000_000i64],
                )
                .unwrap();
        }
        let project_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let msg_id = Uuid::new_v4();
        connection
            .execute(
                "INSERT INTO projects(id, name, path, position, created_at)
                 VALUES(?1, 'proj', '/tmp/proj', 0, 1700000000)",
                params![project_id.to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO sessions(
                    id, project_id, title, provider, status, created_at, updated_at, routine
                 ) VALUES(?1, ?2, 'Legacy chat', 'codex', 'idle', 1700000000, 1700000010, ?3)",
                params![
                    session_id.to_string(),
                    project_id.to_string(),
                    r#"{"enabled":true,"prompt":"old check","schedule":{"kind":"everyMinutes","minutes":60},"createdAt":1700000000,"updatedAt":1700000000}"#,
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO messages(id, session_id, position, role, content, attachments, tokens, created_at, streaming)
                 VALUES(?1, ?2, 0, 'user', 'Hello', '[]', '[]', 1700000001, 0)",
                params![msg_id.to_string(), session_id.to_string()],
            )
            .unwrap();
        let mut session = AgentSession::new(project_id, ProviderKind::Codex);
        session.id = session_id;
        session.title = "Legacy chat".into();
        session.created_at = 1_700_000_000;
        session.updated_at = 1_700_000_010;
        let mut detail = serde_json::to_value(&session).unwrap();
        detail.as_object_mut().unwrap().insert(
            "routine".into(),
            serde_json::json!({"enabled": true, "prompt": "old check"}),
        );
        connection
            .execute(
                "INSERT INTO session_details(session_id, data) VALUES(?1, ?2)",
                params![session_id.to_string(), detail.to_string()],
            )
            .unwrap();
        drop(connection);

        let store = store_in(&directory);
        let mut loaded = store.load().unwrap();
        assert_eq!(loaded.sessions.len(), 1);
        assert_eq!(loaded.sessions[0].title, "Legacy chat");
        assert!(loaded.sessions[0].automation.is_none());
        store.hydrate(&mut loaded.sessions[0]).unwrap();
        assert_eq!(loaded.sessions[0].messages.len(), 1);
        assert_eq!(loaded.sessions[0].messages[0].content, "Hello");
        assert!(loaded.sessions[0].automation.is_none());

        let verify = Connection::open(&db_path).unwrap();
        let has_routine: bool = verify
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'routine')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let has_automation: bool = verify
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'automation')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!has_routine);
        assert!(has_automation);
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn hydrate_preserves_agent_preset_commands_goal_and_list_active_compaction() {
        use crate::model::{ReportedCommand, ThreadGoal, ThreadGoalStatus};

        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = PersistedState::fresh(PathBuf::from("/tmp/project"));
        let id = state.sessions[0].id;
        {
            let session = state.session_mut(id).unwrap();
            session.begin_turn("Inspect state");
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            session.agent_preset = Some("architect".into());
            session.available_commands = vec![ReportedCommand {
                name: "review".into(),
                description: "Review code".into(),
                scope: None,
                argument_hint: None,
            }];
            session.thread_goal = Some(ThreadGoal {
                objective: "Ship release".into(),
                status: ThreadGoalStatus::Active,
                token_budget: None,
                tokens_used: 200,
                time_used_seconds: 15,
            });
            session.provider_cursor = Some(crate::model::ProviderResumeCursor::Codex {
                thread_id: "thread-123".into(),
            });
            session.active_compaction = Some("stale-compaction".into());
        }
        store.save(&mut state).unwrap();

        let reopened = store_in(&directory);
        let mut loaded = reopened.load().unwrap();
        {
            let session = loaded.session_mut(id).unwrap();
            session.active_compaction = None;
            session.updated_at += 1;
        }
        reopened.save(&mut loaded).unwrap();

        let verify = store_in(&directory);
        let mut restored = verify.load().unwrap();
        assert!(restored.sessions[0].active_compaction.is_none());
        assert_eq!(
            verify.imported_provider_cursors().unwrap(),
            HashSet::from([(ProviderKind::Codex, "thread-123".to_owned())])
        );
        verify.hydrate(&mut restored.sessions[0]).unwrap();
        let hydrated = &restored.sessions[0];
        assert_eq!(hydrated.agent_preset.as_deref(), Some("architect"));
        assert_eq!(hydrated.available_commands.len(), 1);
        assert_eq!(hydrated.available_commands[0].name, "review");
        assert_eq!(
            hydrated.thread_goal.as_ref().map(|g| g.objective.as_str()),
            Some("Ship release")
        );
        assert!(hydrated.active_compaction.is_none());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn cleanup_stale_temp_files_removes_only_expired_matching_siblings() {
        let directory = std::env::temp_dir().join(format!("raku-stale-tmp-{}", Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let target = directory.join("composer-drafts.json");
        let stale = directory.join(".composer-drafts.json.0123456789abcdef.tmp");
        let unrelated = directory.join(".other.json.0123456789abcdef.tmp");
        fs::write(&target, b"{}").unwrap();
        fs::write(&stale, b"partial").unwrap();
        fs::write(&unrelated, b"other").unwrap();

        cleanup_stale_temp_files_before(&target, SystemTime::now() - Duration::from_secs(60));
        assert!(stale.exists());

        cleanup_stale_temp_files_before(&target, SystemTime::now() + Duration::from_secs(60));
        assert!(!stale.exists());
        assert!(target.exists());
        assert!(unrelated.exists());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn save_with_hints_persists_tail_updates_replacements_truncations_and_delta_blobs() {
        let directory = std::env::temp_dir().join(format!("raku-save-hints-{}", Uuid::new_v4()));
        let store = store_in(&directory);
        let mut state = store.load().unwrap();
        let project = Project::from_path(directory.join("repo"));
        state.projects.push(project.clone());
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        let id = session.id;
        session.push_message(MessageRole::User, "first");
        session.push_message(MessageRole::Assistant, "second");
        session
            .transcript_blocks
            .push(crate::model::TranscriptBlock {
                after_message: 1,
                turn_id: None,
                activities: vec![crate::model::ActivityItem::new(
                    None,
                    crate::model::ActivityKind::Tool,
                    "First",
                    None,
                    true,
                )],
            });
        state.push_session(session);
        store.save(&mut state).unwrap();

        // Hint updates tail message, appends third message, and adds a block
        // carrying a large inline data URL that should be externalized.
        let large_png_data_url = format!("data:image/png;base64,{}", "A".repeat(12 * 1024));
        {
            let s = state.session_mut(id).unwrap();
            s.messages[1].content = "second edited".into();
            s.messages.push(Message::new(MessageRole::User, "third"));
            let mut img_activity = crate::model::ActivityItem::new(
                None,
                crate::model::ActivityKind::Tool,
                "Screenshot",
                None,
                true,
            );
            img_activity.image_urls.push(large_png_data_url);
            s.transcript_blocks.push(crate::model::TranscriptBlock {
                after_message: 2,
                turn_id: None,
                activities: vec![img_activity],
            });
        }
        let hints = HashMap::from([(
            id,
            SessionDeltaHint {
                message_positions: vec![1, 2],
                block_positions: vec![1],
            },
        )]);
        store.save_with_hints(&mut state, &hints).unwrap();
        assert!(crate::blob_store::is_blob_reference(
            &state.sessions[0].transcript_blocks[1].activities[0].image_urls[0]
        ));

        // Replace message at position 1 with a brand new Uuid and truncate position 2 + block 1.
        {
            let s = state.session_mut(id).unwrap();
            s.messages[1] = Message::new(MessageRole::Assistant, "replaced second");
            s.messages.truncate(2);
            s.transcript_blocks.truncate(1);
        }
        let replace_hints = HashMap::from([(
            id,
            SessionDeltaHint {
                message_positions: vec![1],
                block_positions: Vec::new(),
            },
        )]);
        store.save_with_hints(&mut state, &replace_hints).unwrap();

        let verify = store_in(&directory);
        let mut loaded = verify.load().unwrap();
        verify.hydrate(&mut loaded.sessions[0]).unwrap();
        let hydrated = &loaded.sessions[0];
        assert_eq!(hydrated.messages.len(), 2);
        assert_eq!(hydrated.messages[0].content, "first");
        assert_eq!(hydrated.messages[1].content, "replaced second");
        assert_eq!(hydrated.transcript_blocks.len(), 1);
        assert_eq!(hydrated.transcript_blocks[0].activities[0].title, "First");
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn save_with_hints_reconciles_positions_after_hydrate_drops_deepseek_placeholder() {
        let directory = temporary_directory();
        let store = store_in(&directory);
        let mut state = store.load().unwrap();
        let project = Project::from_path(directory.join("repo"));
        state.projects.push(project.clone());

        let mut session = AgentSession::new(project.id, ProviderKind::Pi);
        let id = session.id;
        session.model = Some("deepseek/deepseek-chat".into());
        session.begin_turn("user");
        let turn_id = session.turns[0].id;
        session.messages[0].turn_id = Some(turn_id);
        let mut placeholder = Message::new(MessageRole::Assistant, ".");
        placeholder.turn_id = Some(turn_id);
        session.messages.push(placeholder);
        let mut real_reply = Message::new(MessageRole::Assistant, "real");
        real_reply.turn_id = Some(turn_id);
        session.messages.push(real_reply);
        session
            .messages
            .push(Message::new(MessageRole::User, "follow"));
        session.transcript_blocks.push(TranscriptBlock {
            after_message: 2,
            turn_id: Some(turn_id),
            activities: vec![ActivityItem::new(
                None,
                ActivityKind::Tool,
                "Read",
                None,
                true,
            )],
        });
        state.push_session(session);
        store.save(&mut state).unwrap();

        // Simulate eviction and re-hydration on the same StateStore: placeholder removal
        // drops the in-memory length from 4 to 3 while storage previously cached 4 rows.
        {
            let s = state.session_mut(id).unwrap();
            s.detail_loaded = false;
            s.messages.clear();
            s.transcript_blocks.clear();
        }
        store.hydrate(&mut state.sessions[0]).unwrap();
        assert_eq!(state.sessions[0].messages.len(), 3);

        // Appending 1 message brings length back to 4; a hinted save must reconcile
        // the shifted positions cleanly without leaving duplicate positions or ".".
        state.sessions[0]
            .messages
            .push(Message::new(MessageRole::Assistant, "after hydrate"));
        let hints = HashMap::from([(
            id,
            SessionDeltaHint {
                message_positions: vec![3],
                block_positions: Vec::new(),
            },
        )]);
        store.save_with_hints(&mut state, &hints).unwrap();

        let connection = Connection::open(directory.join("app.db")).unwrap();
        let (count, distinct_positions): (i64, i64) = connection
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT position) FROM messages WHERE session_id = ?1",
                params![id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(count, 4);
        assert_eq!(distinct_positions, 4);
        drop(connection);

        let verify = store_in(&directory);
        let reopened = load_hydrated(&verify);
        let contents = reopened.sessions[0]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>();
        assert_eq!(contents, vec!["user", "real", "follow", "after hydrate"]);
        fs::remove_dir_all(directory).ok();
    }
}
