//! Provider backend and driver-event wire translation for `raku-daemon`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::{
    Backend, Command, EventSink, IndexedMessage, IndexedTranscriptBlock, Request, ResponsePayload,
    SessionSaveDelta, WireDriverEvent, WorkspaceOperation, WorkspaceResult,
};
use anyhow::{Context as _, anyhow, bail};
use parking_lot::Mutex;
use serde_json::Value;
use uuid::Uuid;

use crate::attachments::AttachmentStore;
use crate::driver::{self, DriverHandle, DriverStartOptions, SessionOptions};
use crate::model::{
    AgentSession, Checkpoint, CheckpointStatus, DaemonToolKind, DaemonToolRequest, DriverEvent,
    Project, ProviderKind, ProviderResumeCursor, SessionStatus, SessionWorkspace,
    host_tool_error_response,
};
use crate::persistence::{ComposerDraftStore, PersistedState, SessionDeltaHint, StateStore};
use crate::settings::DaemonSettingsStore;
pub use raku_protocol::encode_enum;
#[cfg(test)]
use raku_protocol::event_from_wire;
use raku_protocol::provider_session::{ProviderSessionFork, ProviderSessionForkRequest};
use raku_protocol::{decode_enum, event_to_wire};

/// How many fully hydrated transcripts the daemon keeps resident.
///
/// Hydration is a cache: consumers reload a released session from the store on
/// demand. Without a cap, a daemon that lives for days adopts the transcript
/// of every session its clients have touched — SaveTaskState pushes, hydrate
/// requests, forks, checkpoints — and resident memory grows without bound.
const RESIDENT_TRANSCRIPT_WINDOW: usize = 24;

/// Releases resident transcripts beyond the recency window after a save.
/// `pinned` names sessions with live runtimes; dirty sessions are skipped
/// inside [`PersistedState::trim_idle_transcripts`] because they hold unsaved
/// work.
fn trim_resident_transcripts(state: &mut PersistedState, pinned: &HashSet<Uuid>) {
    state.trim_idle_transcripts(pinned, RESIDENT_TRANSCRIPT_WINDOW);
}

struct CheckpointCaptureLockGuard<'a> {
    locks: &'a Mutex<HashMap<(PathBuf, Uuid, usize), Arc<Mutex<()>>>>,
    key: (PathBuf, Uuid, usize),
    entry: Arc<Mutex<()>>,
}

impl Drop for CheckpointCaptureLockGuard<'_> {
    fn drop(&mut self) {
        let mut locks = self.locks.lock();
        if locks.get(&self.key).is_some_and(|existing| {
            Arc::ptr_eq(existing, &self.entry) && Arc::strong_count(existing) == 2
        }) {
            locks.remove(&self.key);
        }
    }
}

const MAX_CONCURRENT_HISTORY_QUERIES: usize = 4;

struct InFlightPermit<'a> {
    executor: &'a DaemonHistoryExecutor,
}

impl Drop for InFlightPermit<'_> {
    fn drop(&mut self) {
        let mut active = self
            .executor
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        drop(active);
        self.executor.in_flight_cv.notify_one();
    }
}

/// Runs read-only `history` tool queries inside `raku-daemon` on background
/// threads with bounded concurrency, without prompting or touching GUI state.
struct DaemonHistoryExecutor {
    in_flight: std::sync::Mutex<usize>,
    in_flight_cv: std::sync::Condvar,
}

impl Default for DaemonHistoryExecutor {
    fn default() -> Self {
        Self {
            in_flight: std::sync::Mutex::new(0),
            in_flight_cv: std::sync::Condvar::new(),
        }
    }
}

impl DaemonHistoryExecutor {
    fn acquire_permit(&self) -> InFlightPermit<'_> {
        let mut active = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= MAX_CONCURRENT_HISTORY_QUERIES {
            active = self
                .in_flight_cv
                .wait(active)
                .unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        drop(active);
        InFlightPermit { executor: self }
    }

    fn execute_blocking(
        &self,
        db_path: &Path,
        caller_session_id: Uuid,
        caller_project_id: Option<Uuid>,
        driver: &DriverHandle,
        request: DaemonToolRequest,
    ) {
        let request_id = request.request_id;
        let query = match crate::history::parse_history_query(&request.arguments) {
            Ok(query) => query,
            Err(err) => {
                driver.respond_daemon_tool(request_id, err.into_response());
                return;
            }
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _permit = self.acquire_permit();
            crate::history::execute_history_query(
                db_path,
                caller_session_id,
                caller_project_id,
                &query,
            )
        }));
        let response = match result {
            Ok(resp) => resp,
            Err(_) => host_tool_error_response(
                "internal_error",
                "History query worker panicked unexpectedly.",
                None,
            ),
        };
        driver.respond_daemon_tool(request_id, response);
    }

    fn dispatch(
        self: &Arc<Self>,
        db_path: PathBuf,
        caller_session_id: Uuid,
        caller_project_id: Option<Uuid>,
        driver: DriverHandle,
        request: DaemonToolRequest,
    ) {
        let executor = Arc::clone(self);
        let fallback_driver = driver.clone();
        let fallback_request_id = request.request_id.clone();
        let spawned = std::thread::Builder::new()
            .name("raku-history-query".into())
            .spawn(move || {
                executor.execute_blocking(
                    &db_path,
                    caller_session_id,
                    caller_project_id,
                    &driver,
                    request,
                );
            });
        if let Err(err) = spawned {
            fallback_driver.respond_daemon_tool(
                fallback_request_id,
                host_tool_error_response(
                    "internal_error",
                    format!("Could not spawn history query worker: {err}"),
                    None,
                ),
            );
        }
    }
}

/// Live drivers by session, each with the runtime it belongs to.
///
/// This map owns the drivers: a provider process is told to exit when its
/// driver drops. A clone may only be held briefly, never by anything that
/// lives as long as the runtime, or removing the entry would not end it.
type LiveSessions = Mutex<HashMap<Uuid, (Uuid, DriverHandle)>>;

/// The driver of `session_id`, if `runtime_id` is still its live runtime.
fn live_driver(
    sessions: &LiveSessions,
    session_id: Uuid,
    runtime_id: Uuid,
) -> Option<DriverHandle> {
    sessions
        .lock()
        .get(&session_id)
        .filter(|(active_runtime_id, _)| *active_runtime_id == runtime_id)
        .map(|(_, driver)| driver.clone())
}

/// The project the History tool searches by default. A scheduled run is not a
/// stored session, so its launch names the project of its task instead.
fn caller_project(
    sessions: &[AgentSession],
    session_id: Uuid,
    scheduled_in: Option<Uuid>,
) -> Option<Uuid> {
    sessions
        .iter()
        .find(|session| session.id == session_id)
        .map(|session| session.project_id)
        .or(scheduled_in)
}

pub struct RakuBackend {
    sessions: Arc<LiveSessions>,
    /// The runtime each session last started and the directory it runs in.
    /// Lock ordering: `task_state`, then `sessions`, then this.
    runtime_directories: Mutex<HashMap<Uuid, (Uuid, PathBuf)>>,
    settings: Arc<DaemonSettingsStore>,
    backup_lock: Mutex<()>,
    task_store: StateStore,
    task_state: Arc<Mutex<PersistedState>>,
    /// Optimistic revision token per session for incremental saves.
    /// Lock ordering: only lock `session_revisions` while holding `task_state`.
    session_revisions: Mutex<HashMap<Uuid, Uuid>>,
    removed_session_ids: Mutex<HashSet<Uuid>>,
    composer_drafts: ComposerDraftStore,
    attachments: AttachmentStore,
    checkpoint_capture_locks: Mutex<HashMap<(PathBuf, Uuid, usize), Arc<Mutex<()>>>>,
    default_cwd: std::path::PathBuf,
    hub: Arc<crate::server::Hub>,
    history: Arc<DaemonHistoryExecutor>,
}

impl RakuBackend {
    pub fn new(settings: DaemonSettingsStore, task_store: StateStore) -> anyhow::Result<Self> {
        let mut task_state = task_store
            .load()
            .context("could not load Raku task database")?;
        migrate_projectless_state(&task_store, &mut task_state)?;
        remove_pre_rename_link(&task_state);
        let composer_drafts = ComposerDraftStore::for_state_path(task_store.path());
        let attachments = AttachmentStore::new(
            task_store
                .path()
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("attachments"),
        );
        let settings = Arc::new(settings);
        let sessions: Arc<LiveSessions> = Arc::default();
        let hub = Arc::new(crate::server::Hub::default());
        let weak_sessions = Arc::downgrade(&sessions);
        hub.set_owner_fail_fast(Arc::new(move |session_id, runtime_id, fail_fast| {
            let Some(sessions) = weak_sessions.upgrade() else {
                return;
            };
            let Some(driver) = live_driver(&sessions, session_id, runtime_id) else {
                return;
            };
            match fail_fast {
                crate::server::OwnerFailFast::HostTool {
                    request_id,
                    code,
                    message,
                } => {
                    driver.respond_host_tool(
                        request_id,
                        crate::model::host_tool_error_response(code, message, None),
                    );
                }
                crate::server::OwnerFailFast::Subagent {
                    request_id,
                    message,
                } => {
                    driver.respond_subagent(
                        request_id,
                        crate::model::subagent_result(
                            None,
                            crate::model::SubagentOutcome::Failed,
                            &message,
                        ),
                    );
                }
            }
        }));
        Ok(Self {
            sessions,
            runtime_directories: Mutex::new(HashMap::new()),
            settings,
            backup_lock: Mutex::new(()),
            task_store,
            task_state: Arc::new(Mutex::new(task_state)),
            session_revisions: Mutex::new(HashMap::new()),
            removed_session_ids: Mutex::new(HashSet::new()),
            composer_drafts,
            attachments,
            checkpoint_capture_locks: Mutex::new(HashMap::new()),
            default_cwd: std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            hub,
            history: Arc::new(DaemonHistoryExecutor::default()),
        })
    }

    pub fn hub(&self) -> Arc<crate::server::Hub> {
        self.hub.clone()
    }

    /// Capture and persist one ending checkpoint exactly once per daemon.
    /// Where `session` works. The list the daemon starts with leaves a
    /// session's worktree out, so an unloaded one is looked up.
    fn stored_workspace_path(
        &self,
        state: &PersistedState,
        session: &AgentSession,
    ) -> Option<PathBuf> {
        let stored = if session.detail_loaded {
            None
        } else {
            match self.task_store.stored_workspace(session.id) {
                Ok(stored) => stored,
                Err(error) => {
                    eprintln!("could not read a session's workspace: {error}");
                    None
                }
            }
        };
        let project = state
            .projects
            .iter()
            .find(|project| project.id == session.project_id)?;
        let workspace = stored.as_ref().unwrap_or(&session.workspace);
        Some(workspace.path().unwrap_or(&project.path).to_path_buf())
    }

    /// Requests run side by side, so the subagent may be removed while its
    /// report is written. A removal marks the session before it deletes the
    /// files, so either this sees the mark or that deletion sees the file.
    fn store_subagent_report(
        &self,
        root: &Path,
        child: Uuid,
        turn: usize,
        report: &str,
    ) -> anyhow::Result<PathBuf> {
        let path = crate::subagent_report::store(root, child, turn, report)?;
        if self.removed_session_ids.lock().contains(&child) {
            crate::subagent_report::remove(root, child)?;
            bail!("the subagent was removed");
        }
        Ok(path)
    }

    /// Desktop and Web may observe the same turn completion concurrently; a
    /// per-turn lock prevents both clients from running the expensive Git
    /// snapshot while leaving unrelated tasks independent.
    fn capture_turn_checkpoint(
        &self,
        cwd: PathBuf,
        session_id: Uuid,
        turn_count: usize,
    ) -> anyhow::Result<Checkpoint> {
        let key = (cwd.clone(), session_id, turn_count);
        let entry = self
            .checkpoint_capture_locks
            .lock()
            .entry(key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let guard = CheckpointCaptureLockGuard {
            locks: &self.checkpoint_capture_locks,
            key,
            entry,
        };
        let _capture = guard.entry.lock();

        {
            let mut state = self.task_state.lock();
            if let Some(index) = state
                .sessions
                .iter()
                .position(|session| session.id == session_id)
            {
                self.task_store.hydrate(&mut state.sessions[index])?;
                if let Some(checkpoint) = state.sessions[index]
                    .turns
                    .iter()
                    .find(|turn| turn.turn_count == turn_count)
                    .and_then(|turn| turn.checkpoint.as_ref())
                    .filter(|checkpoint| {
                        matches!(
                            checkpoint.status,
                            CheckpointStatus::Ready | CheckpointStatus::Unavailable
                        )
                    })
                {
                    return Ok(checkpoint.clone());
                }
            }
        }

        let checkpoint = crate::checkpoint::capture_turn(&cwd, session_id, turn_count)?;
        let mut state = self.task_state.lock();
        if let Some(index) = state
            .sessions
            .iter()
            .position(|session| session.id == session_id)
        {
            self.task_store.hydrate(&mut state.sessions[index])?;
            if let Some(turn) = state.sessions[index]
                .turns
                .iter_mut()
                .find(|turn| turn.turn_count == turn_count)
            {
                turn.checkpoint = Some(checkpoint.clone());
                state.mark_session_dirty(session_id);
                self.task_store.save(&mut state)?;
            }
        }
        Ok(checkpoint)
    }
}

/// Storage-layout migrations belong to the daemon because both the database
/// rows and the directories name paths on its host. Persist after each move
/// so a later failure cannot leave an earlier project pointing at its old
/// location in SQLite.
fn migrate_projectless_state(
    task_store: &StateStore,
    task_state: &mut PersistedState,
) -> anyhow::Result<()> {
    let indices = task_state
        .projects
        .iter()
        .enumerate()
        .filter_map(|(index, project)| {
            crate::projectless::needs_migration(&project.path).then_some(index)
        })
        .collect::<Vec<_>>();
    for index in indices {
        let old_path = task_state.projects[index].path.clone();
        let workspace = crate::projectless::migrate_workspace(&old_path).with_context(|| {
            format!(
                "could not move projectless workspace {} under ~/.raku/projects",
                old_path.display()
            )
        })?;
        task_state.projects[index].name = crate::model::Project::PROJECTLESS_NAME.to_owned();
        task_state.projects[index].path = workspace.cwd;
        task_store
            .save(task_state)
            .context("could not persist migrated projectless workspace")?;
    }
    Ok(())
}

/// Startup migration has just rewritten every recorded projectless path, so
/// the `~/.waku` link an earlier build left is no longer needed. Debug shares
/// the home directory with an installed Release whose daemon may still record
/// old paths, so only Release removes it. Failure only leaves the link.
fn remove_pre_rename_link(task_state: &PersistedState) {
    if cfg!(debug_assertions) {
        return;
    }
    let recorded_paths = task_state
        .projects
        .iter()
        .map(|project| project.path.as_path())
        .chain(
            task_state
                .sessions
                .iter()
                .filter_map(|session| session.workspace.path()),
        );
    if let Err(error) = crate::projectless::remove_pre_rename_link(recorded_paths) {
        eprintln!("could not remove the old ~/.waku link: {error}");
    }
}

impl Backend for RakuBackend {
    fn handle(&self, request: Request, events: EventSink) -> anyhow::Result<ResponsePayload> {
        let session_id = request.session_id;
        let runtime_id = request.runtime_id;
        match request.command {
            Command::AttachSession => {
                let sessions = self.sessions.lock();
                let Some((runtime_id, driver)) = sessions.get(&session_id) else {
                    return Ok(ResponsePayload::SessionRuntime {
                        runtime_id: None,
                        capabilities: raku_protocol::capabilities::RuntimeCapabilities::default(),
                    });
                };
                Ok(ResponsePayload::SessionRuntime {
                    runtime_id: Some(*runtime_id),
                    capabilities: driver.capabilities(),
                })
            }
            Command::GetSettings => Ok(ResponsePayload::Settings {
                settings: self.settings.get(),
            }),
            Command::UpdateSettings { settings } => {
                self.settings.replace(settings)?;
                Ok(ResponsePayload::Ack)
            }
            Command::ReadBackup { directory } => Ok(ResponsePayload::Backup {
                backup: crate::backup::read(&directory)?,
            }),
            Command::CreateBackup {
                directory,
                desktop,
                max_age,
            } => {
                let _backup = self.backup_lock.lock();
                let (backup, created) = crate::backup::create(
                    self.task_store
                        .path()
                        .parent()
                        .context("database has no directory")?,
                    &directory,
                    &desktop,
                    &self.settings.get(),
                    max_age,
                )?;
                Ok(ResponsePayload::BackupCreated { backup, created })
            }
            Command::StageRestore { directory } => {
                let _backup = self.backup_lock.lock();
                Ok(ResponsePayload::RestoreStaged {
                    backup: crate::backup::stage_restore(
                        self.task_store
                            .path()
                            .parent()
                            .context("database has no directory")?,
                        &directory,
                    )?,
                })
            }
            Command::ProbeProvider {
                provider,
                binary_override,
                discover_models,
                probe_version,
            } => {
                ensure_shell_environment();
                let mut probe = match binary_override.as_deref() {
                    override_value if discover_models || probe_version => {
                        crate::model::provider_probe(provider, override_value)
                    }
                    override_value => crate::model::cached_provider_probe(provider, override_value),
                };
                let version = probe_version
                    .then(|| {
                        probe
                            .path
                            .as_deref()
                            .and_then(crate::model::probe_provider_version)
                    })
                    .flatten();
                if discover_models {
                    probe = crate::model::discover_provider_models(probe);
                }
                Ok(ResponsePayload::ProviderProbe { probe, version })
            }
            Command::FetchProviderLatestVersion {
                provider,
                binary_override,
            } => {
                let binary = installed_provider_binary(provider, binary_override.as_deref())?;
                Ok(ResponsePayload::ProviderVersion {
                    version: crate::provider_update::latest_version(provider, &binary)?,
                })
            }
            Command::UpdateProvider {
                provider,
                binary_override,
            } => {
                let binary = installed_provider_binary(provider, binary_override.as_deref())?;
                Ok(ResponsePayload::ProviderVersion {
                    version: crate::provider_update::update(provider, &binary)?,
                })
            }
            Command::FetchPlanUsage {
                provider,
                binary_override: _,
                cli_version,
                model,
                session_file: _,
            } => {
                let usage = match provider {
                    crate::model::ProviderKind::Pi
                        if model.as_deref().is_some_and(|model| {
                            model.split_once('/').is_some_and(|(upstream, _)| {
                                upstream == crate::usage::PI_OPENCODE_GO_PROVIDER
                            })
                        }) =>
                    {
                        crate::usage::fetch_pi_opencode_go_plan_usage()?
                    }
                    crate::model::ProviderKind::Claude => Some(
                        crate::usage::fetch_claude_plan_usage(cli_version.as_deref())?,
                    ),
                    crate::model::ProviderKind::Codex => {
                        Some(crate::usage::fetch_codex_plan_usage(
                            self.provider_binary(provider).ok().as_deref(),
                        )?)
                    }
                    crate::model::ProviderKind::Antigravity => {
                        let binary = self.provider_binary(provider)?;
                        crate::usage::fetch_antigravity_plan_usage(&binary, model.as_deref())?
                    }
                    _ => bail!("provider has no plan usage fetcher"),
                };
                Ok(ResponsePayload::PlanUsage { usage })
            }
            Command::LoadSkills { projects } => {
                let locations = crate::skills::skill_locations(&projects);
                Ok(ResponsePayload::SkillsCatalog {
                    catalog: crate::skills::scan_skills(&locations),
                })
            }
            Command::SetSkillsEnabled { dirs, enabled } => {
                for dir in dirs {
                    crate::skills::set_skill_enabled(&dir, enabled)
                        .map_err(|error| anyhow!(error))?;
                }
                Ok(ResponsePayload::Ack)
            }
            Command::TrashSkills { dirs } => {
                crate::skills::trash_skills(&dirs).map_err(|error| anyhow!(error))?;
                Ok(ResponsePayload::Ack)
            }
            Command::LoadTaskState => {
                let state = self.task_state.lock();
                Ok(ResponsePayload::TaskState {
                    projects: state.projects.clone(),
                    sessions: state
                        .sessions
                        .iter()
                        .map(AgentSession::list_projection)
                        .collect(),
                    default_cwd: self.default_cwd.clone(),
                    projectless_root: crate::projectless::workspace_root(),
                })
            }
            Command::SaveTaskState {
                projects,
                live_session_ids: _,
                sessions,
                session_deltas,
                full_session_revisions,
            } => {
                let active_runtimes = self
                    .sessions
                    .lock()
                    .iter()
                    .map(|(session_id, (runtime_id, _))| (*session_id, *runtime_id))
                    .collect::<HashMap<_, _>>();
                let mut state = self.task_state.lock();
                let removed_session_ids = self.removed_session_ids.lock();
                let sessions = sessions
                    .into_iter()
                    .filter(|session| !removed_session_ids.contains(&session.id))
                    .collect::<Vec<_>>();
                let session_deltas = session_deltas
                    .into_iter()
                    .filter(|delta| !removed_session_ids.contains(&delta.metadata.id))
                    .collect::<Vec<_>>();
                drop(removed_session_ids);

                for project in projects {
                    if let Some(existing) = state
                        .projects
                        .iter_mut()
                        .find(|existing| existing.id == project.id)
                    {
                        *existing = project;
                    } else {
                        state.projects.push(project);
                    }
                }

                let incoming_ids = sessions
                    .iter()
                    .map(|session| session.id)
                    .chain(session_deltas.iter().map(|delta| delta.metadata.id))
                    .collect::<HashSet<_>>();
                let previous_projects = state
                    .sessions
                    .iter()
                    .filter(|session| incoming_ids.contains(&session.id))
                    .map(|session| (session.id, session.project_id))
                    .collect::<HashMap<_, _>>();

                let mut saved_ids = Vec::new();
                let mut rejected_session_ids = Vec::new();
                let mut stale_session_ids = Vec::new();
                let mut delta_hints: HashMap<Uuid, SessionDeltaHint> = HashMap::new();
                let mut pending_revisions: HashMap<Uuid, Uuid> = HashMap::new();

                for mut session in sessions {
                    let id = session.id;
                    let revision = full_session_revisions
                        .get(&id)
                        .copied()
                        .unwrap_or_else(Uuid::new_v4);
                    if let Some(existing) =
                        state.sessions.iter_mut().find(|existing| existing.id == id)
                    {
                        if !session.detail_loaded {
                            // Moving to another project also resets the
                            // workspace, which lives in the stored detail
                            // rather than in the list columns.
                            if skeleton_moves_project(existing, &session) {
                                if self.task_store.hydrate(existing).is_err() {
                                    rejected_session_ids.push(id);
                                    continue;
                                }
                                // Another client's delta was built on the old
                                // workspace and must not bring it back.
                                pending_revisions.insert(id, Uuid::new_v4());
                            }
                            merge_skeleton_list_columns(existing, session);
                        } else if session_projection_precedes(
                            existing,
                            &session,
                            active_runtimes.get(&id).copied(),
                        ) {
                            merge_stale_session_metadata(existing, session);
                            pending_revisions.insert(id, Uuid::new_v4());
                            stale_session_ids.push(id);
                        } else {
                            preserve_daemon_checkpoints(existing, &mut session);
                            *existing = session;
                            pending_revisions.insert(id, revision);
                        }
                        saved_ids.push(id);
                    } else if session.detail_loaded {
                        state.sessions.push(session);
                        pending_revisions.insert(id, revision);
                        saved_ids.push(id);
                    }
                    // An unknown skeleton is a task this daemon no longer
                    // has; it carries no history to adopt.
                }

                for delta in session_deltas {
                    let id = delta.metadata.id;
                    let expected_revision = pending_revisions
                        .get(&id)
                        .copied()
                        .or_else(|| self.session_revisions.lock().get(&id).copied());
                    if expected_revision != Some(delta.base_revision) {
                        rejected_session_ids.push(id);
                        continue;
                    }
                    let Some(existing_index) =
                        state.sessions.iter().position(|existing| existing.id == id)
                    else {
                        rejected_session_ids.push(id);
                        continue;
                    };
                    if !state.sessions[existing_index].detail_loaded
                        && self
                            .task_store
                            .hydrate(&mut state.sessions[existing_index])
                            .is_err()
                    {
                        pending_revisions.remove(&id);
                        self.session_revisions.lock().remove(&id);
                        rejected_session_ids.push(id);
                        continue;
                    }
                    if session_projection_precedes(
                        &state.sessions[existing_index],
                        &delta.metadata,
                        active_runtimes.get(&id).copied(),
                    ) {
                        rejected_session_ids.push(id);
                        continue;
                    }
                    let next_revision = delta.next_revision;
                    match apply_session_delta(&mut state.sessions[existing_index], delta) {
                        Ok(hint) => {
                            delta_hints.insert(id, hint);
                            pending_revisions.insert(id, next_revision);
                            saved_ids.push(id);
                        }
                        Err(()) => rejected_session_ids.push(id),
                    }
                }

                let used_project_ids = state
                    .sessions
                    .iter()
                    .map(|session| session.project_id)
                    .collect::<std::collections::HashSet<_>>();
                state.projects.retain(|project| {
                    !project.is_projectless() || used_project_ids.contains(&project.id)
                });
                for session_id in &saved_ids {
                    state.mark_session_dirty(*session_id);
                }
                if let Err(error) = self.task_store.save_with_hints(&mut state, &delta_hints) {
                    let mut revisions = self.session_revisions.lock();
                    for session_id in &saved_ids {
                        revisions.remove(session_id);
                    }
                    return Err(error.into());
                }
                {
                    let mut revisions = self.session_revisions.lock();
                    revisions.extend(pending_revisions);
                }
                let sessions = saved_ids
                    .into_iter()
                    .filter_map(|session_id| {
                        state
                            .sessions
                            .iter()
                            .find(|session| session.id == session_id)
                            .map(catalog_session_summary)
                    })
                    .collect();
                // The save above can adopt full transcripts for every session
                // the client touched. Keep only the recent window resident;
                // the echoed catalog summaries above carry only the metadata
                // needed by `Hub::task_state_saved`.
                trim_resident_transcripts(&mut state, &active_runtimes.keys().copied().collect());
                let displaced = self.take_displaced_runtimes(&state, &previous_projects);
                drop(state);
                for (session_id, runtime_id, driver) in displaced {
                    drop(driver);
                    self.hub.end_runtime(session_id, Some(runtime_id));
                }
                Ok(ResponsePayload::TaskStateSaved {
                    sessions,
                    rejected_session_ids,
                    stale_session_ids,
                })
            }
            Command::RemoveSession => {
                let reports_root = {
                    let mut state = self.task_state.lock();
                    self.removed_session_ids.lock().insert(session_id);
                    let session = state
                        .sessions
                        .iter()
                        .find(|session| session.id == session_id);
                    let project_id = session.map(|session| session.project_id);
                    // Read before the save below deletes the stored session.
                    let reports_root = session
                        .filter(|session| session.is_subagent())
                        .and_then(|session| self.stored_workspace_path(&state, session));
                    state.sessions.retain(|session| session.id != session_id);
                    if let Some(project_id) = project_id {
                        let remove_project = state
                            .projects
                            .iter()
                            .find(|project| project.id == project_id)
                            .is_some_and(Project::is_projectless)
                            && !state
                                .sessions
                                .iter()
                                .any(|session| session.project_id == project_id);
                        if remove_project {
                            state.projects.retain(|project| project.id != project_id);
                        }
                    }
                    self.session_revisions.lock().remove(&session_id);
                    self.task_store.save(&mut state)?;
                    reports_root
                };
                let removed = self.sessions.lock().remove(&session_id);
                self.runtime_directories.lock().remove(&session_id);
                drop(removed);
                if let Some(root) = reports_root
                    && let Err(error) = crate::subagent_report::remove(&root, session_id)
                {
                    eprintln!("could not remove subagent reports: {error:#}");
                }
                Ok(ResponsePayload::Ack)
            }
            Command::HydrateSession { session_id } => {
                // Live runtimes stay resident; everything else is trimmed to
                // the recency window once the response is built.
                let pinned = self.sessions.lock().keys().copied().collect();
                let mut state = self.task_state.lock();
                let (session, sync_revision) = if let Some(session) = state
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == session_id)
                {
                    self.task_store.hydrate(session)?;
                    let revision = *self
                        .session_revisions
                        .lock()
                        .entry(session_id)
                        .or_insert_with(Uuid::new_v4);
                    (Some(session.clone()), Some(revision))
                } else {
                    (None, None)
                };
                trim_resident_transcripts(&mut state, &pinned);
                Ok(ResponsePayload::Session {
                    session,
                    sync_revision,
                })
            }
            Command::PreviewSessionMessages {
                session_id,
                message_id,
                query,
            } => {
                let messages = self
                    .task_store
                    .session_preview(session_id, message_id, &query)?;
                Ok(ResponsePayload::SessionPreview { messages })
            }
            Command::SearchSessionMessages {
                filters,
                query,
                limit,
            } => {
                let matches = self
                    .task_store
                    .session_message_search(filters, query, limit)()?;
                Ok(ResponsePayload::SessionMessageMatches { matches })
            }
            Command::LoadPromptActivity => Ok(ResponsePayload::PromptActivity {
                activity: self.task_store.prompt_activity()?,
            }),
            Command::ListProviderSessions { provider, limit } => {
                const MAX_PROVIDER_SESSIONS: usize = 500;
                let limit = limit.min(MAX_PROVIDER_SESSIONS);
                if limit == 0 {
                    return Ok(ResponsePayload::ProviderSessions {
                        sessions: Vec::new(),
                    });
                }
                ensure_shell_environment();
                let settings = self.settings.get();
                if settings.disabled_providers.contains(&provider) {
                    return Ok(ResponsePayload::ProviderSessions {
                        sessions: Vec::new(),
                    });
                }
                let binary_override = settings
                    .provider_binary_overrides
                    .get(&provider)
                    .map(String::as_str);
                let Some(binary) = crate::model::provider_probe(provider, binary_override).path
                else {
                    return Ok(ResponsePayload::ProviderSessions {
                        sessions: Vec::new(),
                    });
                };
                let mut imported = self
                    .task_store
                    .imported_provider_cursors()
                    .unwrap_or_default();
                {
                    let state = self.task_state.lock();
                    imported.extend(
                        state
                            .sessions
                            .iter()
                            .filter_map(|session| session.provider_cursor.as_ref())
                            .map(|cursor| (cursor.provider(), cursor.native_id().to_owned())),
                    );
                }
                let excluded_codex_ids = imported
                    .iter()
                    .filter(|(imported_provider, _)| *imported_provider == ProviderKind::Codex)
                    .map(|(_, id)| id.clone())
                    .collect::<Vec<_>>();
                // Discovery is deliberately provider-scoped. Opening Resume
                // must not start every installed agent CLI, and another
                // provider is queried only after the user explicitly picks it.
                let mut sessions = match provider {
                    ProviderKind::Claude => crate::claude_session::list_provider_sessions(limit)?,
                    ProviderKind::Codex => crate::codex_session::list_provider_sessions(
                        &binary,
                        limit,
                        &excluded_codex_ids,
                    )?,
                    ProviderKind::Pi => crate::pi_session::list_provider_sessions(provider, limit)?,
                    ProviderKind::Antigravity => Vec::new(),
                };
                sessions.sort_by(|a, b| {
                    b.updated_at
                        .cmp(&a.updated_at)
                        .then_with(|| a.title.cmp(&b.title))
                });
                sessions.retain(|session| {
                    !imported.contains(&(session.provider(), session.cursor.native_id().to_owned()))
                });
                sessions.truncate(limit);
                Ok(ResponsePayload::ProviderSessions { sessions })
            }
            Command::LoadProviderSession { cursor, cwd: _ } => {
                // Preserve every native turn shell for exact provider turn
                // numbering, but bound imported display text to recent turns.
                const VISIBLE_TURN_LIMIT: usize = 100;
                let mut history = match &cursor {
                    ProviderResumeCursor::Claude { session_id, .. } => {
                        self.provider_binary(ProviderKind::Claude)?;
                        crate::claude_session::provider_session_history(
                            session_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::Codex { thread_id } => {
                        let binary = self.provider_binary(ProviderKind::Codex)?;
                        crate::codex_session::provider_session_history(
                            &binary,
                            thread_id,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::Pi {
                        session_id,
                        session_file,
                    } => {
                        self.provider_binary(cursor.provider())?;
                        let session_file = session_file.as_deref().ok_or_else(|| {
                            anyhow!(
                                "{} did not report its native session file",
                                cursor.provider().display_name()
                            )
                        })?;
                        crate::pi_session::provider_session_history(
                            cursor.provider(),
                            session_id,
                            session_file,
                            VISIBLE_TURN_LIMIT,
                        )?
                    }
                    ProviderResumeCursor::Antigravity { .. } => {
                        bail!(tr!(
                            "errors.provider_session_import_unsupported",
                            provider = cursor.provider().display_name()
                        ))
                    }
                };
                crate::driver::hide_title_language_context(&mut history);
                let blobs = self.task_store.blobs();
                for activity in history
                    .transcript_blocks
                    .iter_mut()
                    .flat_map(|block| &mut block.activities)
                {
                    crate::image_generation::externalize(activity, &blobs);
                }
                Ok(ResponsePayload::ProviderSessionHistory { history })
            }
            Command::LoadComposerDrafts => Ok(ResponsePayload::ComposerDrafts {
                drafts: self.composer_drafts.load()?,
            }),
            Command::SaveComposerDrafts { drafts, generation } => {
                self.composer_drafts.save(drafts, generation)?;
                Ok(ResponsePayload::Ack)
            }
            Command::ApplyComposerDraftChanges { changes } => {
                self.composer_drafts.apply_changes(changes)?;
                Ok(ResponsePayload::Ack)
            }
            Command::StoreBlob { mime_type, bytes } => {
                let reference = self
                    .task_store
                    .blobs()
                    .store_image_bytes(&mime_type, &bytes)?;
                let path = self
                    .task_store
                    .blobs()
                    .path_for(&reference)
                    .ok_or_else(|| anyhow!("stored blob has no daemon path"))?;
                Ok(ResponsePayload::BlobStored { reference, path })
            }
            Command::ImportAttachment { name, upload } => Ok(ResponsePayload::AttachmentStored {
                attachment: self.attachments.import(&name, upload)?,
            }),
            Command::ImportPathAttachment { path } => Ok(ResponsePayload::AttachmentStored {
                attachment: self.attachments.import_path(&path)?,
            }),
            Command::ReadBlob { reference } => {
                let path = self
                    .task_store
                    .blobs()
                    .path_for(&reference)
                    .ok_or_else(|| anyhow!("invalid blob reference"))?;
                Ok(ResponsePayload::BlobData {
                    bytes: std::fs::read(path)?,
                })
            }
            Command::ReadAttachment { reference, path } => Ok(ResponsePayload::BlobData {
                bytes: self.attachments.read_file(&reference, &path)?,
            }),
            Command::SweepBlobs => {
                if let Some(_backup) = self.backup_lock.try_lock() {
                    self.task_store.blob_sweep()();
                }
                Ok(ResponsePayload::Ack)
            }
            Command::ForkSessionFromResponse { turn_count } => {
                let (session, checkpoint_warning) =
                    self.fork_session_from_response(session_id, turn_count)?;
                Ok(ResponsePayload::SessionForked {
                    session,
                    checkpoint_warning,
                })
            }
            Command::RewindSessionToMessage { turn_count } => {
                let (session, cleanup_warning) =
                    self.rewind_session_to_message(session_id, turn_count)?;
                Ok(ResponsePayload::SessionRewound {
                    session,
                    cleanup_warning,
                })
            }
            Command::ForkProviderSession { request } => {
                Ok(ResponsePayload::ProviderSessionForked {
                    result: fork_provider_session(request)?,
                })
            }
            Command::Workspace {
                operation:
                    WorkspaceOperation::CaptureTurn {
                        cwd,
                        session_id,
                        turn_count,
                    },
            } => Ok(ResponsePayload::Workspace {
                result: WorkspaceResult::Checkpoint {
                    checkpoint: self.capture_turn_checkpoint(cwd, session_id, turn_count)?,
                },
            }),
            Command::Workspace {
                operation:
                    WorkspaceOperation::StoreSubagentReport {
                        root,
                        child,
                        turn,
                        report,
                    },
            } => Ok(ResponsePayload::Workspace {
                result: WorkspaceResult::SubagentReportStored {
                    path: self.store_subagent_report(&root, child, turn, &report)?,
                },
            }),
            Command::Workspace { operation } => Ok(ResponsePayload::Workspace {
                result: crate::workspace::execute(operation)?,
            }),
            Command::Start { options } => {
                let provider: ProviderKind = decode_enum(&options.provider)?;
                let mode = decode_enum(&options.mode)?;
                provider.validate_access_mode(mode)?;
                if options.read_only && !provider.capabilities().side_chat {
                    bail!(tr!(
                        "errors.provider_side_chat_unsupported",
                        provider = provider.display_name()
                    ));
                }
                if options.subagent.child && !provider.capabilities().subagent_target {
                    bail!(tr!(
                        "errors.provider_subagent_unsupported",
                        provider = provider.display_name()
                    ));
                }
                let previous = self.sessions.lock().remove(&session_id);
                drop(previous);
                let daemon_settings = self.settings.get();
                let custom_instructions =
                    daemon_settings.custom_instructions(provider, options.model.as_deref());
                let composer_predictions_enabled = daemon_settings.composer_predictions_enabled;
                let is_side_chat =
                    options.read_only && !options.subagent.child && !options.subagent.group_member;
                let daemon_tools = if is_side_chat {
                    Vec::new()
                } else {
                    vec![DaemonToolKind::History]
                };
                let options = DriverStartOptions {
                    binary: options.binary,
                    cwd: options.cwd,
                    mode,
                    plan_mode: options.plan_mode && provider.capabilities().plan_mode,
                    model: options.model,
                    reasoning_effort: options.reasoning_effort,
                    service_tier: options.service_tier,
                    context_window: options.context_window,
                    agent_preset: options.agent_preset,
                    provider_cursor: options
                        .provider_cursor
                        .map(serde_json::from_value)
                        .transpose()
                        .context("daemon received an invalid provider cursor")?,
                    read_only: options.read_only,
                    subagent: options.subagent,
                    host_tools: options.host_tools,
                    daemon_tools,
                    custom_instructions,
                    composer_predictions_enabled,
                };
                let directory = options.cwd.clone();
                let scheduled_in = options.subagent.scheduled;
                let (wake, _wake_events) = smol::channel::bounded(1);
                let (event_sender, event_receiver) = driver::event_channel(wake);
                let handle = driver::start_local(provider, options, event_sender)?;
                let capabilities = handle.capabilities();
                let blobs = self.task_store.blobs();
                let db_path = self.task_store.path().to_path_buf();
                let history_controller = Arc::clone(&self.history);
                let task_state_for_events = Arc::clone(&self.task_state);
                {
                    let mut sessions = self.sessions.lock();
                    self.runtime_directories
                        .lock()
                        .insert(session_id, (runtime_id, directory));
                    sessions.insert(session_id, (runtime_id, handle));
                }
                let sessions = Arc::clone(&self.sessions);
                let hub_for_events = Arc::clone(&self.hub);
                let spawned = std::thread::Builder::new()
                    .name(format!("raku-daemon-events-{session_id}"))
                    .spawn(move || {
                        let evict_exited_session = || {
                            let removed = {
                                let mut sessions = sessions.lock();
                                sessions
                                    .get(&session_id)
                                    .is_some_and(|(active_runtime_id, _)| {
                                        *active_runtime_id == runtime_id
                                    })
                                    .then(|| sessions.remove(&session_id))
                                    .flatten()
                            };
                            drop(removed);
                        };
                        while let Ok(mut event) = event_receiver.recv() {
                            if let DriverEvent::DaemonToolRequested(request) = event {
                                match request.tool {
                                    DaemonToolKind::History => {
                                        // Looked up per request: a handle kept
                                        // by this thread would outlive
                                        // `CloseSession` and keep the provider
                                        // process running.
                                        let Some(driver) =
                                            live_driver(&sessions, session_id, runtime_id)
                                        else {
                                            continue;
                                        };
                                        let caller_project_id = caller_project(
                                            &task_state_for_events.lock().sessions,
                                            session_id,
                                            scheduled_in,
                                        );
                                        history_controller.dispatch(
                                            db_path.clone(),
                                            session_id,
                                            caller_project_id,
                                            driver,
                                            request,
                                        );
                                    }
                                }
                                continue;
                            }
                            if let DriverEvent::RichActivity(activity) = &mut event {
                                crate::image_generation::externalize(activity, &blobs);
                            }
                            let exited = matches!(event, DriverEvent::ProcessExited);
                            let ephemeral =
                                matches!(event, DriverEvent::PromptSuggestionUpdated { .. });
                            let wire = event_to_wire(event).unwrap_or_else(|error| {
                                WireDriverEvent::new(
                                    "error",
                                    Value::String(format!(
                                        "could not encode daemon event: {error}"
                                    )),
                                )
                            });
                            let sent = if ephemeral {
                                events.send_ephemeral(wire)
                            } else {
                                events.send(wire)
                            };
                            if exited {
                                hub_for_events.clear_runtime_owner_requests(session_id, runtime_id);
                                evict_exited_session();
                            }
                            if sent.is_err() {
                                break;
                            }
                        }
                        evict_exited_session();
                    });
                if let Err(error) = spawned {
                    let removed = {
                        let mut sessions = self.sessions.lock();
                        sessions
                            .get(&session_id)
                            .is_some_and(|(active_runtime_id, _)| *active_runtime_id == runtime_id)
                            .then(|| sessions.remove(&session_id))
                            .flatten()
                    };
                    drop(removed);
                    return Err(error).context("could not start daemon event forwarding thread");
                }
                Ok(ResponsePayload::Started { capabilities })
            }
            Command::CloseSession => {
                let removed = {
                    let mut sessions = self.sessions.lock();
                    sessions
                        .get(&session_id)
                        .is_some_and(|(active_runtime_id, _)| *active_runtime_id == runtime_id)
                        .then(|| sessions.remove(&session_id))
                        .flatten()
                };
                drop(removed);
                Ok(ResponsePayload::Ack)
            }
            command => {
                let driver = {
                    let sessions = self.sessions.lock();
                    let (active_runtime_id, driver) = sessions
                        .get(&session_id)
                        .ok_or_else(|| anyhow!("daemon session {session_id} is not running"))?;
                    if *active_runtime_id != runtime_id {
                        bail!(
                            "daemon session {session_id} belongs to runtime {active_runtime_id}, not {runtime_id}"
                        );
                    }
                    driver.clone()
                };
                // The custom prompt is fixed at launch. A model change that
                // resolves to different text is refused, so the client
                // relaunches the runtime with the new prompt.
                if let Command::ApplyOptions { options } = &command
                    && self
                        .settings
                        .get()
                        .custom_instructions(driver.provider(), options.model.as_deref())
                        .as_deref()
                        != driver.custom_instructions()
                {
                    return Ok(ResponsePayload::OptionsApplied { applied: false });
                }
                handle_driver_command(&driver, command)
            }
        }
    }

    fn hub(&self) -> Option<Arc<crate::server::Hub>> {
        Some(self.hub.clone())
    }

    fn shutdown(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock());
        drop(sessions);
    }
}

fn validate_indexed_positions(
    positions: impl IntoIterator<Item = usize>,
    old_len: usize,
    new_len: usize,
) -> Result<(), ()> {
    let shared_len = old_len.min(new_len);
    let mut expected_tail = shared_len;
    let mut prev: Option<usize> = None;
    for position in positions {
        if prev.is_some_and(|p| position <= p) || position >= new_len {
            return Err(());
        }
        prev = Some(position);
        if position >= shared_len {
            if position != expected_tail {
                return Err(());
            }
            expected_tail += 1;
        }
    }
    (expected_tail == new_len).then_some(()).ok_or(())
}

fn apply_session_delta(
    existing: &mut AgentSession,
    mut delta: SessionSaveDelta,
) -> Result<SessionDeltaHint, ()> {
    if !existing.detail_loaded || !delta.metadata.detail_loaded || existing.id != delta.metadata.id
    {
        return Err(());
    }
    validate_indexed_positions(
        delta.message_upserts.iter().map(|entry| entry.position),
        existing.messages.len(),
        delta.message_count,
    )?;
    validate_indexed_positions(
        delta.block_upserts.iter().map(|entry| entry.position),
        existing.transcript_blocks.len(),
        delta.block_count,
    )?;

    let mut messages = std::mem::take(&mut existing.messages);
    let mut blocks = std::mem::take(&mut existing.transcript_blocks);
    preserve_daemon_checkpoints(existing, &mut delta.metadata);
    *existing = delta.metadata;

    messages.truncate(delta.message_count);
    let mut message_positions = Vec::with_capacity(delta.message_upserts.len());
    for IndexedMessage { position, message } in delta.message_upserts {
        message_positions.push(position);
        if position < messages.len() {
            messages[position] = message;
        } else {
            messages.push(message);
        }
    }

    blocks.truncate(delta.block_count);
    let mut block_positions = Vec::with_capacity(delta.block_upserts.len());
    for IndexedTranscriptBlock { position, block } in delta.block_upserts {
        block_positions.push(position);
        if position < blocks.len() {
            blocks[position] = block;
        } else {
            blocks.push(block);
        }
    }

    existing.messages = messages;
    existing.transcript_blocks = blocks;
    Ok(SessionDeltaHint {
        message_positions,
        block_positions,
    })
}

fn session_projection_precedes(
    existing: &AgentSession,
    incoming: &AgentSession,
    active_runtime_id: Option<Uuid>,
) -> bool {
    let existing_cursor = existing.runtime_event_cursor;
    let incoming_cursor = incoming.runtime_event_cursor;
    if let Some(active_runtime_id) = active_runtime_id {
        let existing_is_active =
            existing_cursor.is_some_and(|cursor| cursor.runtime_id == active_runtime_id);
        let incoming_is_active =
            incoming_cursor.is_some_and(|cursor| cursor.runtime_id == active_runtime_id);
        if existing_is_active != incoming_is_active {
            return existing_is_active;
        }
    }
    match (existing_cursor, incoming_cursor) {
        (Some(existing), Some(incoming))
            if existing.runtime_id == incoming.runtime_id && existing.epoch == incoming.epoch =>
        {
            incoming.sequence < existing.sequence
        }
        (Some(_), None) if existing.is_busy() => true,
        _ => incoming.updated_at < existing.updated_at,
    }
}

/// Whether folding `incoming` into `existing` moves the task elsewhere.
fn skeleton_moves_project(existing: &AgentSession, incoming: &AgentSession) -> bool {
    incoming.updated_at >= existing.updated_at && incoming.project_id != existing.project_id
}

/// Folds a client skeleton's edits into the daemon's copy of a session.
///
/// A skeleton carries only the session-list columns, and its empty transcript
/// means "not fetched", never "empty", so it must never replace the stored
/// session. Only the list fields a user edits without opening the task are
/// taken; everything else on a skeleton is a default, not a value.
fn merge_skeleton_list_columns(existing: &mut AgentSession, incoming: AgentSession) {
    if incoming.updated_at >= existing.updated_at {
        if skeleton_moves_project(existing, &incoming) {
            existing.project_id = incoming.project_id;
            // Both belong to the old project, and a skeleton cannot say so
            // itself: it never knew the workspace or the reported commands.
            existing.workspace = SessionWorkspace::Local;
            existing.available_commands.clear();
        }
        existing.title = incoming.title;
        if existing.automation.is_some() || incoming.automation.is_some() {
            existing.provider = incoming.provider;
            existing.model = incoming.model;
        }
        existing.automation = incoming.automation;
        existing.updated_at = incoming.updated_at;
    }
}

fn merge_stale_session_metadata(existing: &mut AgentSession, incoming: AgentSession) {
    if incoming.updated_at >= existing.updated_at {
        existing.title = incoming.title;
        if existing.project_id != incoming.project_id {
            existing.project_id = incoming.project_id;
            existing.available_commands.clear();
        }
        existing.workspace = incoming.workspace;
        existing.provider = incoming.provider;
        existing.model = incoming.model;
        existing.runtime_mode = incoming.runtime_mode;
        existing.reasoning_effort = incoming.reasoning_effort;
        existing.service_tier = incoming.service_tier;
        existing.context_window = incoming.context_window;
        existing.agent_preset = incoming.agent_preset;
        existing.automation = incoming.automation;
        existing.updated_at = incoming.updated_at;
        existing.last_reply_at = incoming.last_reply_at.or(existing.last_reply_at);
    }
    for queued in incoming.queued_messages {
        if !existing
            .queued_messages
            .iter()
            .any(|candidate| candidate.id == queued.id)
        {
            existing.queued_messages.push(queued);
        }
    }
}

/// Ending checkpoints are produced and stored by the daemon. A second client
/// may still save a projection created just before capture completed; never
/// let that stale projection erase the canonical Git snapshot.
///
/// A retried or edited turn takes the number of the one it replaces, whose
/// snapshot says nothing about it, so the turn itself has to match.
fn preserve_daemon_checkpoints(existing: &AgentSession, incoming: &mut AgentSession) {
    for turn in &mut incoming.turns {
        let Some(checkpoint) = existing
            .turns
            .iter()
            .find(|candidate| candidate.id == turn.id && candidate.turn_count == turn.turn_count)
            .and_then(|candidate| candidate.checkpoint.as_ref())
            .filter(|checkpoint| {
                matches!(
                    checkpoint.status,
                    CheckpointStatus::Ready | CheckpointStatus::Unavailable
                )
            })
        else {
            continue;
        };
        turn.checkpoint = Some(checkpoint.clone());
    }
}

impl RakuBackend {
    /// Takes out the runtimes a save left behind by moving their session to
    /// another project. A provider process keeps the directory it started in,
    /// so its next prompt would still work on the old project.
    ///
    /// A runtime already started in the new directory stays: the prompt that
    /// started it can overtake the save that records the move. The caller holds
    /// `task_state`, so a client that reads the new project can no longer
    /// attach to the old runtime.
    fn take_displaced_runtimes(
        &self,
        state: &PersistedState,
        previous_projects: &HashMap<Uuid, Uuid>,
    ) -> Vec<(Uuid, Uuid, DriverHandle)> {
        let mut displaced = Vec::new();
        for session in &state.sessions {
            if previous_projects
                .get(&session.id)
                .is_none_or(|previous| *previous == session.project_id)
            {
                continue;
            }
            let directory = session.workspace.path().or_else(|| {
                state
                    .projects
                    .iter()
                    .find(|project| project.id == session.project_id)
                    .map(|project| project.path.as_path())
            });
            let mut sessions = self.sessions.lock();
            let Some((runtime_id, _)) = sessions.get(&session.id) else {
                continue;
            };
            let in_place = self
                .runtime_directories
                .lock()
                .get(&session.id)
                .is_some_and(|(started, started_in)| {
                    started == runtime_id && Some(started_in.as_path()) == directory
                });
            if !in_place && let Some((runtime_id, driver)) = sessions.remove(&session.id) {
                displaced.push((session.id, runtime_id, driver));
            }
        }
        displaced
    }

    /// Fork a response using only daemon-host state.
    ///
    /// A browser must never reconstruct or persist this operation itself:
    /// provider-native sessions, checkpoint refs, and the task database all
    /// belong to the daemon and may be on another machine.
    fn fork_session_from_response(
        &self,
        session_id: Uuid,
        turn_count: usize,
    ) -> anyhow::Result<(AgentSession, Option<String>)> {
        let (source, cwd, fork_title) = {
            let mut state = self.task_state.lock();
            let source_index = state
                .sessions
                .iter()
                .position(|session| session.id == session_id)
                .ok_or_else(|| anyhow!("the source task is unavailable"))?;
            self.task_store
                .hydrate(&mut state.sessions[source_index])
                .context("could not load the source task")?;
            let source = state.sessions[source_index].clone();
            let project = state
                .projects
                .iter()
                .find(|project| project.id == source.project_id)
                .ok_or_else(|| anyhow!("the source task project is unavailable"))?;
            let cwd = source.workspace.path().unwrap_or(&project.path).to_owned();
            let fork_title = next_response_fork_title(
                source.display_title(),
                state
                    .sessions
                    .iter()
                    .filter(|session| session.project_id == source.project_id)
                    .map(AgentSession::display_title),
            );
            (source, cwd, fork_title)
        };

        validate_response_fork(&source, turn_count)?;
        let provider_turn_count = source.provider_turns_through(turn_count);
        let turns_to_remove = source.provider_turns_after(turn_count);
        let (provider_cursor, message_ids) = self.fork_provider_response(
            &source,
            &cwd,
            &fork_title,
            turn_count,
            provider_turn_count,
            turns_to_remove,
        )?;
        let mut forked = source
            .fork_through_turn(turn_count, provider_cursor, &fork_title)
            .ok_or_else(|| anyhow!("the selected response cannot be copied"))?;
        if !message_ids.is_empty() {
            for turn in &mut forked.turns {
                if let Some(message_id) = turn.provider_resume_at.as_mut()
                    && let Some(remapped) = message_ids.get(message_id)
                {
                    *message_id = remapped.clone();
                }
            }
        }

        let fork_id = forked.id;
        for turn in &mut forked.turns {
            if let Some(checkpoint) = turn.checkpoint.as_mut() {
                checkpoint.git_ref =
                    crate::checkpoint::checkpoint_ref(fork_id, checkpoint.turn_count);
            }
        }
        let checkpoint_warning =
            crate::checkpoint::copy_session_refs(&cwd, source.id, fork_id, turn_count)
                .err()
                .map(|error| error.to_string());

        let pinned = self.sessions.lock().keys().copied().collect();
        let mut state = self.task_state.lock();
        state.push_session(forked.clone());
        if let Err(error) = self.task_store.save(&mut state) {
            state.sessions.retain(|session| session.id != fork_id);
            let _ = crate::checkpoint::delete_all_session_refs(&cwd, fork_id);
            return Err(error).context("could not save the forked task");
        }
        trim_resident_transcripts(&mut state, &pinned);
        Ok((forked, checkpoint_warning))
    }

    /// Restore the daemon-host worktree, provider conversation, and stored
    /// transcript to immediately before one user turn.
    fn rewind_session_to_message(
        &self,
        session_id: Uuid,
        turn_count: usize,
    ) -> anyhow::Result<(AgentSession, Option<String>)> {
        let (source, cwd) = {
            let mut state = self.task_state.lock();
            let source_index = state
                .sessions
                .iter()
                .position(|session| session.id == session_id)
                .ok_or_else(|| anyhow!("the task is unavailable"))?;
            self.task_store
                .hydrate(&mut state.sessions[source_index])
                .context("could not load the task")?;
            let source = state.sessions[source_index].clone();
            let project = state
                .projects
                .iter()
                .find(|project| project.id == source.project_id)
                .ok_or_else(|| anyhow!("the task project is unavailable"))?;
            let cwd = source.workspace.path().unwrap_or(&project.path).to_owned();
            (source, cwd)
        };
        validate_message_rewind(&source, turn_count)?;

        // Resolve the executable before touching the worktree. Even native
        // transcript operations are immediately followed by a replacement
        // prompt, so accepting a rewind that cannot resume would strand the
        // user at a provider state the UI cannot continue.
        let binary = self.provider_binary(source.provider)?;
        let retained_turn_count = turn_count.saturating_sub(1);
        let previous_turn_count = source.turns.len();
        let rollback_turns = source.provider_turns_after(retained_turn_count);
        let provider_turn_count = source.provider_turns_through(retained_turn_count);
        let provider_resume_at = retained_turn_count
            .checked_sub(1)
            .and_then(|index| source.turns.get(index))
            .and_then(|turn| turn.provider_resume_at.clone());

        let turn_start_ref = crate::checkpoint::turn_start_ref(session_id, turn_count);
        let retained_ref = crate::checkpoint::checkpoint_ref(session_id, retained_turn_count);
        let restore_ref = if crate::checkpoint::has_ref(&cwd, &turn_start_ref) {
            turn_start_ref
        } else {
            retained_ref
        };
        if !crate::checkpoint::has_ref(&cwd, &restore_ref) {
            bail!("the checkpoint before this message is unavailable");
        }

        let safety_ref = format!("refs/waku/revert-backup-{session_id}-{}", Uuid::new_v4());
        crate::checkpoint::capture_ref(&cwd, &safety_ref)
            .context("could not create a rewind safety snapshot")?;
        if let Err(error) = crate::checkpoint::restore_ref(&cwd, &restore_ref) {
            return Err(restore_rewind_safety(
                &cwd,
                &safety_ref,
                "could not restore the selected checkpoint",
                error,
            ));
        }

        let provider_rewind = self.rewind_provider_response(
            &source,
            &cwd,
            &binary,
            rollback_turns,
            provider_turn_count,
            provider_resume_at,
        );
        let (provider_cursor, message_ids, reset_native_session) = match provider_rewind {
            Ok(result) => result,
            Err(error) => {
                return Err(restore_rewind_safety(
                    &cwd,
                    &safety_ref,
                    "the provider rejected the rewind",
                    error,
                ));
            }
        };

        let _ = crate::checkpoint::delete_ref(&cwd, &safety_ref);
        let cleanup_warning = crate::checkpoint::delete_turn_refs_after(
            &cwd,
            session_id,
            retained_turn_count,
            previous_turn_count,
        )
        .err()
        .map(|error| error.to_string());

        // Every provider resumes from the newly stored cursor on the next
        // prompt. Dropping a resident source driver also prevents its late
        // events from racing the rewound transcript.
        if let Some((old_runtime_id, driver)) = self.sessions.lock().remove(&session_id) {
            drop(driver);
            self.hub.end_runtime(session_id, Some(old_runtime_id));
        }

        let mut rewound = source.clone();
        if !message_ids.is_empty() {
            for turn in rewound.turns.iter_mut().take(retained_turn_count) {
                if let Some(remapped) = turn
                    .provider_resume_at
                    .as_ref()
                    .and_then(|message_id| message_ids.get(message_id))
                    .cloned()
                {
                    turn.provider_resume_at = Some(remapped);
                }
            }
        }
        if reset_native_session {
            rewound.provider_cursor = None;
        } else if let Some(cursor) = provider_cursor {
            rewound.provider_cursor = Some(cursor);
        }
        rewound.truncate_after_turn(retained_turn_count);
        rewound.status = SessionStatus::Idle;

        let pinned = self.sessions.lock().keys().copied().collect();
        let mut state = self.task_state.lock();
        let existing = state
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)
            .ok_or_else(|| anyhow!("the task was removed while it was being rewound"))?;
        *existing = rewound.clone();
        self.session_revisions.lock().remove(&session_id);
        state.mark_session_dirty(session_id);
        self.task_store
            .save(&mut state)
            .context("could not save the rewound task")?;
        trim_resident_transcripts(&mut state, &pinned);
        Ok((rewound, cleanup_warning))
    }

    fn fork_provider_response(
        &self,
        source: &AgentSession,
        cwd: &Path,
        fork_title: &str,
        turn_count: usize,
        provider_turn_count: usize,
        turns_to_remove: usize,
    ) -> anyhow::Result<(ProviderResumeCursor, HashMap<String, String>)> {
        match source.provider {
            ProviderKind::Claude => {
                let Some(ProviderResumeCursor::Claude { session_id, .. }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("Claude's native session is unavailable");
                };
                let resume_at = source
                    .turns
                    .get(turn_count.saturating_sub(1))
                    .and_then(|turn| turn.provider_resume_at.clone());
                let fork = fork_provider_session(ProviderSessionForkRequest::Claude {
                    session_id: session_id.clone(),
                    resume_at,
                    turn_count: provider_turn_count,
                    title: fork_title.to_owned(),
                })?;
                Ok((fork.cursor, fork.message_ids))
            }
            ProviderKind::Codex | ProviderKind::Pi | ProviderKind::Antigravity => Ok((
                self.fork_response_with_driver(source, cwd, turns_to_remove)?,
                HashMap::new(),
            )),
        }
    }

    fn fork_response_with_driver(
        &self,
        source: &AgentSession,
        cwd: &Path,
        turns_to_remove: usize,
    ) -> anyhow::Result<ProviderResumeCursor> {
        if let Some(driver) = self
            .sessions
            .lock()
            .get(&source.id)
            .map(|(_, driver)| driver.clone())
        {
            return driver.fork(turns_to_remove);
        }

        match source.provider {
            ProviderKind::Codex
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Codex { .. })
                ) =>
            {
                bail!("Codex's native thread is unavailable");
            }
            ProviderKind::Pi
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Pi {
                        session_file: Some(_),
                        ..
                    })
                ) =>
            {
                bail!("Pi's native session file is unavailable");
            }
            ProviderKind::Antigravity
                if !matches!(
                    source.provider_cursor.as_ref(),
                    Some(ProviderResumeCursor::Antigravity { .. })
                ) =>
            {
                bail!("Antigravity's native session is unavailable");
            }
            _ => {}
        }

        let (wake, _wake_events) = smol::channel::bounded(1);
        let (event_sender, _event_receiver) = driver::event_channel(wake);
        let driver = driver::start_local(
            source.provider,
            DriverStartOptions {
                binary: self.provider_binary(source.provider)?,
                cwd: cwd.to_owned(),
                mode: source
                    .provider
                    .capabilities()
                    .access_mode_for_history(source.runtime_mode)
                    .ok_or(raku_protocol::capabilities::UnsupportedAccessMode {
                        provider: source.provider,
                        mode: source.runtime_mode,
                    })?,
                plan_mode: false,
                model: source.model.clone(),
                reasoning_effort: source.reasoning_effort.clone(),
                service_tier: source.service_tier.clone(),
                context_window: source.context_window.clone(),
                agent_preset: source.agent_preset.clone(),
                provider_cursor: source.provider_cursor.clone(),
                read_only: false,
                subagent: Default::default(),
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: self
                    .settings
                    .get()
                    .custom_instructions(source.provider, source.model.as_deref()),
                composer_predictions_enabled: false,
            },
            event_sender,
        )?;
        driver.fork(turns_to_remove)
    }

    fn rewind_provider_response(
        &self,
        source: &AgentSession,
        cwd: &Path,
        binary: &Path,
        rollback_turns: usize,
        provider_turn_count: usize,
        provider_resume_at: Option<String>,
    ) -> anyhow::Result<(Option<ProviderResumeCursor>, HashMap<String, String>, bool)> {
        if rollback_turns == 0 {
            return Ok((None, HashMap::new(), false));
        }
        let reset_native_session =
            provider_turn_count == 0 && source.provider == ProviderKind::Claude;
        if reset_native_session {
            return Ok((None, HashMap::new(), true));
        }

        match source.provider {
            ProviderKind::Claude => {
                let Some(ProviderResumeCursor::Claude { session_id, .. }) =
                    source.provider_cursor.as_ref()
                else {
                    bail!("Claude's native session is unavailable");
                };
                let fork = fork_provider_session(ProviderSessionForkRequest::Claude {
                    session_id: session_id.clone(),
                    resume_at: provider_resume_at,
                    turn_count: provider_turn_count,
                    title: format!("{} (rewind)", source.display_title()),
                })?;
                Ok((Some(fork.cursor), fork.message_ids, false))
            }
            ProviderKind::Codex | ProviderKind::Pi => Ok((
                self.rollback_response_with_driver(source, cwd, binary, rollback_turns)?,
                HashMap::new(),
                false,
            )),
            ProviderKind::Antigravity => bail!(tr!(
                "errors.provider_turn_branching_unsupported",
                provider = source.provider.display_name()
            )),
        }
    }

    fn rollback_response_with_driver(
        &self,
        source: &AgentSession,
        cwd: &Path,
        binary: &Path,
        rollback_turns: usize,
    ) -> anyhow::Result<Option<ProviderResumeCursor>> {
        if let Some(driver) = self
            .sessions
            .lock()
            .get(&source.id)
            .map(|(_, driver)| driver.clone())
        {
            return driver.rollback(rollback_turns);
        }

        let (wake, _wake_events) = smol::channel::bounded(1);
        let (event_sender, _event_receiver) = driver::event_channel(wake);
        let driver = driver::start_local(
            source.provider,
            DriverStartOptions {
                binary: binary.to_owned(),
                cwd: cwd.to_owned(),
                mode: source.runtime_mode,
                plan_mode: false,
                model: source.model.clone(),
                reasoning_effort: source.reasoning_effort.clone(),
                service_tier: source.service_tier.clone(),
                context_window: source.context_window.clone(),
                agent_preset: source.agent_preset.clone(),
                provider_cursor: source.provider_cursor.clone(),
                read_only: false,
                subagent: Default::default(),
                host_tools: Default::default(),
                daemon_tools: Vec::new(),
                custom_instructions: self
                    .settings
                    .get()
                    .custom_instructions(source.provider, source.model.as_deref()),
                composer_predictions_enabled: false,
            },
            event_sender,
        )?;
        driver.rollback(rollback_turns)
    }

    fn provider_binary(&self, provider: ProviderKind) -> anyhow::Result<PathBuf> {
        let settings = self.settings.get();
        let binary_override = settings
            .provider_binary_overrides
            .get(&provider)
            .map(String::as_str);
        installed_provider_binary(provider, binary_override)
    }
}

fn installed_provider_binary(
    provider: ProviderKind,
    binary_override: Option<&str>,
) -> anyhow::Result<PathBuf> {
    ensure_shell_environment();
    crate::model::provider_probe(provider, binary_override)
        .path
        .ok_or_else(|| anyhow!("{} is not installed on the daemon", provider.display_name()))
}

fn validate_message_rewind(source: &AgentSession, turn_count: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        source.provider.capabilities().conversation.rollback,
        "this provider does not support conversation rollback"
    );
    source.provider.validate_access_mode(source.runtime_mode)?;
    if !matches!(source.status, SessionStatus::Idle | SessionStatus::Failed) {
        bail!("stop the task before editing a prior message");
    }
    let Some(turn) = source
        .turns
        .iter()
        .find(|turn| turn.turn_count == turn_count)
    else {
        bail!("the selected message is unavailable");
    };
    if !source.messages.iter().any(|message| {
        message.turn_id == Some(turn.id) && message.role == crate::model::MessageRole::User
    }) {
        bail!("the selected user message is unavailable");
    }
    let rollback_turns = source.provider_turns_after(turn_count.saturating_sub(1));
    if rollback_turns > 0 && source.provider_cursor.is_none() {
        bail!("the provider conversation is unavailable");
    }
    Ok(())
}

fn restore_rewind_safety(
    cwd: &Path,
    safety_ref: &str,
    context: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    match crate::checkpoint::restore_ref(cwd, safety_ref) {
        Ok(()) => {
            let _ = crate::checkpoint::delete_ref(cwd, safety_ref);
            anyhow!("{context}: {error}; the original worktree was restored")
        }
        Err(restore_error) => anyhow!(
            "{context}: {error}; restoring the safety snapshot also failed: {restore_error}; snapshot: {safety_ref}"
        ),
    }
}

fn validate_response_fork(source: &AgentSession, turn_count: usize) -> anyhow::Result<()> {
    let turns_after = source.provider_turns_after(turn_count);
    anyhow::ensure!(
        source
            .provider
            .capabilities()
            .conversation
            .can_fork_turn(turns_after),
        "this provider does not support conversation forks"
    );
    if !matches!(source.status, SessionStatus::Idle | SessionStatus::Failed) {
        bail!("stop the task before forking a response");
    }
    let cursor = source
        .provider_cursor
        .as_ref()
        .ok_or_else(|| anyhow!("the provider conversation is unavailable"))?;
    if cursor.provider() != source.provider {
        bail!("the provider conversation does not match this task");
    }
    if source
        .turns
        .get(turn_count.saturating_sub(1))
        .is_none_or(|turn| turn.turn_count != turn_count || !turn.provider_turn_started)
    {
        bail!("the selected response cannot be forked");
    }
    Ok(())
}

fn numbered_title_suffix(title: &str) -> Option<(&str, usize)> {
    let (base, suffix) = title.rsplit_once(" (")?;
    let number = suffix.strip_suffix(')')?.parse().ok()?;
    (!base.is_empty() && number >= 2).then_some((base, number))
}

fn next_response_fork_title<'a>(
    source_title: &str,
    existing_titles: impl IntoIterator<Item = &'a str>,
) -> String {
    let existing_titles = existing_titles.into_iter().collect::<Vec<_>>();
    let base = numbered_title_suffix(source_title)
        .filter(|(base, _)| existing_titles.iter().any(|title| title == base))
        .map_or(source_title, |(base, _)| base);
    let highest_number = existing_titles
        .iter()
        .filter_map(|title| {
            if *title == base {
                Some(1)
            } else {
                numbered_title_suffix(title)
                    .filter(|(candidate_base, _)| *candidate_base == base)
                    .map(|(_, number)| number)
            }
        })
        .max()
        .unwrap_or(1);
    format!("{base} ({})", highest_number.saturating_add(1).max(2))
}

fn fork_provider_session(
    request: ProviderSessionForkRequest,
) -> anyhow::Result<ProviderSessionFork> {
    use crate::model::ProviderResumeCursor;

    let (cursor, message_ids, source_resume_at) = match request {
        ProviderSessionForkRequest::Claude {
            session_id,
            resume_at,
            turn_count,
            title,
        } => {
            let source_resume_at = resume_at.map(Ok).unwrap_or_else(|| {
                crate::claude_session::message_id_for_turn(&session_id, turn_count)
            })?;
            let fork =
                crate::claude_session::fork_session_at(&session_id, &source_resume_at, &title)?;
            let fork_resume_at = fork
                .message_ids
                .get(&source_resume_at)
                .cloned()
                .ok_or_else(|| anyhow!("Claude fork did not include its target message"))?;
            (
                ProviderResumeCursor::Claude {
                    session_id: fork.session_id,
                    resume_at: Some(fork_resume_at),
                },
                fork.message_ids,
                Some(source_resume_at),
            )
        }
    };
    Ok(ProviderSessionFork {
        cursor,
        message_ids,
        source_resume_at,
    })
}

fn handle_driver_command(
    driver: &DriverHandle,
    command: Command,
) -> anyhow::Result<ResponsePayload> {
    match command {
        Command::Prompt { prompt } => driver.prompt(prompt),
        Command::Steer { prompt } => {
            anyhow::ensure!(
                driver.capabilities().steer,
                "this runtime does not support steering"
            );
            driver.steer(prompt);
        }
        Command::Cancel => driver.cancel(),
        Command::Compact { request } => {
            let capabilities = driver.provider().capabilities().compaction;
            anyhow::ensure!(
                capabilities.manual,
                "this provider does not support manual compaction"
            );
            anyhow::ensure!(
                request.instructions.is_none() || capabilities.instructions,
                "this provider does not support compaction instructions"
            );
            driver.compact(request);
        }
        Command::RefreshBackgroundWork => driver.refresh_background_work(),
        Command::StopBackgroundWork { key, control_id } => {
            driver.stop_background_work(
                serde_json::from_value(key).context("invalid background-work key")?,
                control_id,
            );
        }
        Command::Respond {
            request_id,
            option_id,
        } => driver.respond(request_id, option_id),
        Command::RespondUserInput {
            request_id,
            answers,
        } => driver.respond_user_input(request_id, answers),
        Command::RespondSubagent { request_id, result } => {
            driver.respond_subagent(request_id, result)
        }
        Command::RespondHostTool {
            request_id,
            response,
        } => driver.respond_host_tool(request_id, response),
        Command::RespondPlan {
            request_id,
            decision,
        } => driver.respond_plan(request_id, decision),
        Command::Goal { operation } => {
            anyhow::ensure!(
                driver.provider().capabilities().goals,
                "this provider does not support goals"
            );
            driver.goal(operation);
        }
        Command::FetchContextBreakdown { detail } => driver.context_breakdown(detail),
        Command::RequestPromptSuggestion { completion_token } => {
            driver.request_prompt_suggestion(completion_token);
        }
        Command::CancelPromptSuggestion { completion_token } => {
            driver.cancel_prompt_suggestion(completion_token);
        }
        Command::ApplyOptions { options } => {
            let mode = decode_enum(&options.mode)?;
            driver.provider().validate_access_mode(mode)?;
            return Ok(ResponsePayload::OptionsApplied {
                applied: driver.apply_options(SessionOptions {
                    mode,
                    plan_mode: options.plan_mode && driver.provider().capabilities().plan_mode,
                    model: options.model,
                    reasoning_effort: options.reasoning_effort,
                    service_tier: options.service_tier,
                    context_window: options.context_window,
                }),
            });
        }
        Command::Rollback { turns } => {
            let cursor = driver
                .rollback(turns)?
                .map(serde_json::to_value)
                .transpose()?;
            return Ok(ResponsePayload::Cursor { cursor });
        }
        Command::Fork { turns_to_remove } => {
            let cursor = Some(serde_json::to_value(driver.fork(turns_to_remove)?)?);
            return Ok(ResponsePayload::Cursor { cursor });
        }
        Command::AttachSession
        | Command::Start { .. }
        | Command::GetSettings
        | Command::UpdateSettings { .. }
        | Command::ReadBackup { .. }
        | Command::CreateBackup { .. }
        | Command::StageRestore { .. }
        | Command::ProbeProvider { .. }
        | Command::FetchProviderLatestVersion { .. }
        | Command::UpdateProvider { .. }
        | Command::FetchPlanUsage { .. }
        | Command::LoadSkills { .. }
        | Command::SetSkillsEnabled { .. }
        | Command::TrashSkills { .. }
        | Command::LoadTaskState
        | Command::SaveTaskState { .. }
        | Command::RemoveSession
        | Command::HydrateSession { .. }
        | Command::PreviewSessionMessages { .. }
        | Command::SearchSessionMessages { .. }
        | Command::LoadPromptActivity
        | Command::ListProviderSessions { .. }
        | Command::LoadProviderSession { .. }
        | Command::LoadComposerDrafts
        | Command::SaveComposerDrafts { .. }
        | Command::ApplyComposerDraftChanges { .. }
        | Command::StoreBlob { .. }
        | Command::ImportAttachment { .. }
        | Command::ImportPathAttachment { .. }
        | Command::ReadBlob { .. }
        | Command::ReadAttachment { .. }
        | Command::SweepBlobs
        | Command::ForkSessionFromResponse { .. }
        | Command::RewindSessionToMessage { .. }
        | Command::ForkProviderSession { .. }
        | Command::Workspace { .. }
        | Command::CloseSession => {
            bail!("daemon received a command in the wrong dispatch path")
        }
    }
    Ok(ResponsePayload::Ack)
}

fn ensure_shell_environment() {
    static REFRESHED: OnceLock<()> = OnceLock::new();
    REFRESHED.get_or_init(|| {
        crate::command_env::refresh_from_default_shell();
    });
}

#[cfg(test)]
mod capability_tests {
    use super::*;
    use raku_protocol::capabilities::RuntimeCapabilities;
    use raku_protocol::compaction::CompactionRequest;
    use raku_protocol::model::{GoalOperation, RuntimeMode};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct RecordingDriver {
        provider: ProviderKind,
        capabilities: RuntimeCapabilities,
        calls: Arc<AtomicUsize>,
    }

    impl crate::driver::DriverControl for RecordingDriver {
        fn provider(&self) -> ProviderKind {
            self.provider
        }
        fn capabilities(&self) -> RuntimeCapabilities {
            self.capabilities
        }
        fn prompt(&self, _: String) {}
        fn cancel(&self) {}
        fn respond(&self, _: String, _: String) {}
        fn rollback(&self, _: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
            Ok(None)
        }
        fn compact(&self, _: CompactionRequest) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        fn steer(&self, _: String) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        fn goal(&self, _: GoalOperation) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        fn context_breakdown(&self, _: raku_protocol::context_inspection::ContextDetail) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
        fn apply_options(&self, _: SessionOptions) -> bool {
            self.calls.fetch_add(1, Ordering::Relaxed);
            true
        }
    }

    fn compact_with_instructions() -> Command {
        Command::Compact {
            request: CompactionRequest {
                id: "compact".into(),
                instructions: Some("Keep the plan".into()),
            },
        }
    }

    fn apply_mode(mode: RuntimeMode) -> Command {
        Command::ApplyOptions {
            options: raku_protocol::WireSessionOptions {
                mode: raku_protocol::encode_enum(mode).unwrap(),
                plan_mode: false,
                model: None,
                reasoning_effort: None,
                service_tier: None,
                context_window: None,
            },
        }
    }

    #[test]
    fn command_dispatch_checks_provider_and_live_runtime_support_before_delivery() {
        for (provider, steer, command, accepted) in [
            // Even a normally capable provider must respect this transport's
            // actual report rather than infer steering from the provider id.
            (
                ProviderKind::Codex,
                false,
                Command::Steer {
                    prompt: "update".into(),
                },
                false,
            ),
            (
                ProviderKind::Codex,
                true,
                Command::Steer {
                    prompt: "update".into(),
                },
                true,
            ),
            (
                ProviderKind::Claude,
                true,
                Command::Goal {
                    operation: GoalOperation::Refresh,
                },
                false,
            ),
            (
                ProviderKind::Codex,
                true,
                Command::Goal {
                    operation: GoalOperation::Refresh,
                },
                true,
            ),
            (
                ProviderKind::Pi,
                true,
                Command::FetchContextBreakdown {
                    detail: raku_protocol::context_inspection::ContextDetail::Full,
                },
                true,
            ),
            (
                ProviderKind::Codex,
                true,
                compact_with_instructions(),
                false,
            ),
            (
                ProviderKind::Claude,
                true,
                compact_with_instructions(),
                true,
            ),
            (ProviderKind::Pi, true, apply_mode(RuntimeMode::Ask), false),
            (
                ProviderKind::Pi,
                true,
                apply_mode(RuntimeMode::FullAccess),
                true,
            ),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let driver = DriverHandle::from_control(Arc::new(RecordingDriver {
                provider,
                capabilities: RuntimeCapabilities { steer },
                calls: calls.clone(),
            }));
            let result = handle_driver_command(&driver, command);
            assert_eq!(result.is_ok(), accepted, "{provider:?}: {result:?}");
            assert_eq!(calls.load(Ordering::Relaxed), usize::from(accepted));
        }
    }

    #[test]
    fn a_driver_is_live_only_for_its_own_runtime() {
        let sessions = LiveSessions::default();
        let session_id = Uuid::new_v4();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let start = |runtime_id| {
            let driver = DriverHandle::from_control(Arc::new(RecordingDriver {
                provider: ProviderKind::Codex,
                capabilities: RuntimeCapabilities { steer: false },
                calls: Arc::default(),
            }));
            sessions.lock().insert(session_id, (runtime_id, driver));
        };
        let live = |runtime_id| live_driver(&sessions, session_id, runtime_id).is_some();

        start(first);
        assert!(live(first));
        start(second);
        assert!(!live(first), "a replaced runtime has no driver");
        assert!(live(second));
        sessions.lock().remove(&session_id);
        assert!(!live(second), "a closed runtime has no driver");
    }

    /// A running provider gets its history requests answered. Closing the
    /// session must then end the process and the thread that forwarded its
    /// events: anything holding on to the driver leaks both, along with their
    /// pipes and MCP listener.
    #[test]
    fn a_session_answers_history_until_closing_ends_its_provider_process() {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = std::env::temp_dir().join(format!("raku-close-runtime-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        // Like agy, calls the MCP server it is given with its session, and
        // runs until its stdin closes.
        let binary = directory.join("agy");
        let answer = directory.join("answer");
        let exited = directory.join("exited");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
read -r initialize
echo '{"jsonrpc":"2.0","id":1,"result":{}}'
read -r session
url=$(printf '%s' "$session" | sed -n 's/.*"url":"\([^"]*\)".*/\1/p')
token=$(printf '%s' "$session" | sed -n 's/.*"value":"\(Bearer [^"]*\)".*/\1/p')
curl --silent --noproxy '*' --max-time 10 --header "Authorization: $token" \
  --data '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"session_history","arguments":{"action":"overview","project":"all"}}}' \
  "$url" > answer.partial
mv answer.partial answer
cat > /dev/null
touch exited
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let backend = RakuBackend::new(
            DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
            StateStore::daemon(directory.join("app.db")),
        )
        .unwrap();
        let (session_id, runtime_id) = (Uuid::new_v4(), Uuid::new_v4());
        let request = |command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id,
                        runtime_id,
                        command,
                    },
                    backend.hub.event_sink(session_id, runtime_id),
                )
                .unwrap()
        };
        let options = serde_json::from_value(serde_json::json!({
            "provider": "antigravity",
            "binary": binary,
            "cwd": directory,
            "mode": RuntimeMode::FullAccess,
        }))
        .unwrap();
        let wait_until = |done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while !done() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        request(Command::Start { options });
        wait_until(&|| answer.exists());
        let answered = std::fs::read_to_string(&answer).expect("the provider never called");
        let answered: Value = serde_json::from_str(&answered).expect("history went unanswered");
        assert_eq!(answered["result"]["isError"], false, "{answered}");
        assert!(!exited.exists(), "the provider runs until it is closed");
        // The forwarding thread holds the second reference while it runs.
        assert_eq!(Arc::strong_count(&backend.task_state), 2);

        request(Command::CloseSession);
        wait_until(&|| exited.exists() && Arc::strong_count(&backend.task_state) == 1);
        assert!(exited.exists(), "the provider process outlived its session");
        assert_eq!(
            Arc::strong_count(&backend.task_state),
            1,
            "the forwarding thread outlived its session"
        );
        drop(backend);
        let _ = std::fs::remove_dir_all(directory);
    }

    /// A provider process keeps the directory it started in, so moving its
    /// session must end it, unless a prompt already started one in the new
    /// project before the save recorded the move.
    #[test]
    fn moving_a_session_ends_only_the_runtime_left_in_the_old_project() {
        let directory = std::env::temp_dir().join(format!("raku-move-runtime-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let backend = RakuBackend::new(
            DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
            StateStore::daemon(directory.join("app.db")),
        )
        .unwrap();
        let source = Project::from_path(directory.join("source"));
        let target = Project::from_path(directory.join("target"));
        let save = |session: &AgentSession| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command: Command::SaveTaskState {
                            projects: vec![source.clone(), target.clone()],
                            live_session_ids: vec![session.id],
                            sessions: vec![session.clone()],
                            session_deltas: Vec::new(),
                            full_session_revisions: HashMap::new(),
                        },
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };
        for (started_in, survives) in [(&source, false), (&target, true)] {
            let mut session = AgentSession::new(source.id, ProviderKind::Codex);
            session.begin_turn("persist me");
            session.updated_at = 100;
            save(&session);
            let runtime_id = Uuid::new_v4();
            let driver = DriverHandle::from_control(Arc::new(RecordingDriver {
                provider: ProviderKind::Codex,
                capabilities: RuntimeCapabilities { steer: false },
                calls: Arc::default(),
            }));
            backend
                .sessions
                .lock()
                .insert(session.id, (runtime_id, driver));
            backend
                .runtime_directories
                .lock()
                .insert(session.id, (runtime_id, started_in.path.clone()));

            session.title = "Renamed".into();
            session.updated_at = 101;
            save(&session);
            assert!(
                backend.sessions.lock().contains_key(&session.id),
                "only a move ends a runtime"
            );

            session.project_id = target.id;
            session.updated_at = 102;
            save(&session);
            assert_eq!(
                backend.sessions.lock().contains_key(&session.id),
                survives,
                "runtime started in {}",
                started_in.path.display()
            );
        }
        drop(backend);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn antigravity_capabilities_support_side_chat_and_subagent_child() {
        let caps = ProviderKind::Antigravity.capabilities();
        assert!(caps.side_chat);
        assert!(caps.subagent_target);
        assert!(caps.conversation.fork);
        assert!(caps.conversation.can_fork_turn(0));
        assert!(!caps.conversation.can_fork_turn(1));
        assert!(!caps.conversation.rollback);
    }
}

fn catalog_session_summary(session: &AgentSession) -> AgentSession {
    AgentSession {
        id: session.id,
        title: session.title.clone(),
        auto_title: session.auto_title.clone(),
        project_id: session.project_id,
        workspace: SessionWorkspace::Local,
        provider: session.provider,
        model: session.model.clone(),
        runtime_mode: session.runtime_mode,
        plan_mode: session.plan_mode,
        reasoning_effort: None,
        service_tier: None,
        context_window: None,
        agent_preset: None,
        status: session.status,
        created_at: session.created_at,
        updated_at: session.updated_at,
        last_reply_at: session.last_reply_at,
        provider_cursor: None,
        available_commands: Vec::new(),
        thread_goal: None,
        context_usage: None,
        session_cost: None,
        active_compaction: None,
        context_usage_pending: false,
        runtime_event_cursor: None,
        side_chat: None,
        subagent: None,
        automation: session.automation.clone(),
        group_chat: None,
        group_member: None,
        provider_session_id: None,
        messages: Vec::new(),
        transcript_blocks: Vec::new(),
        turns: Vec::new(),
        queued_messages: Vec::new(),
        detail_loaded: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_of_a_scheduled_run_defaults_to_the_project_of_its_task() {
        let task = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let sessions = [task.clone()];
        let (run, project) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(caller_project(&sessions, run, Some(project)), Some(project));
        assert_eq!(caller_project(&sessions, run, None), None);
        assert_eq!(
            caller_project(&sessions, task.id, None),
            Some(task.project_id)
        );
    }

    #[test]
    fn sweep_skips_both_blob_and_attachment_cleanup_while_backup_lock_is_held() {
        use std::fs::{self, File, FileTimes};
        use std::time::{Duration, SystemTime};
        let directory = std::env::temp_dir().join(format!("raku-backup-sweep-{}", Uuid::new_v4()));
        fs::create_dir_all(directory.join("blobs/aa")).unwrap();
        let blob = directory.join("blobs/aa/unreferenced.png");
        fs::write(&blob, b"old blob").unwrap();
        let attachment = directory
            .join("attachments")
            .join(Uuid::new_v4().to_string());
        fs::create_dir_all(&attachment).unwrap();
        fs::write(attachment.join("image.png"), b"old attachment").unwrap();
        let old = SystemTime::now() - Duration::from_secs(2 * 60 * 60);
        for path in [&blob, &attachment] {
            File::open(path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(old))
                .unwrap();
        }
        let backend = Arc::new(
            RakuBackend::new(
                DaemonSettingsStore::open(directory.join("daemon-settings.json")).unwrap(),
                StateStore::daemon(directory.join("app.db")),
            )
            .unwrap(),
        );
        let sweep = |backend: &RakuBackend| {
            backend.handle(
                Request {
                    request_id: Uuid::new_v4(),
                    session_id: Uuid::nil(),
                    runtime_id: Uuid::nil(),
                    command: Command::SweepBlobs,
                },
                backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
            )
        };
        let guard = backend.backup_lock.lock();
        let worker = backend.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            tx.send(sweep(&worker)).unwrap();
        });
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),
            ResponsePayload::Ack
        ));
        thread.join().unwrap();
        assert!(blob.exists());
        assert!(attachment.exists());
        drop(guard);
        sweep(&backend).unwrap();
        assert!(!blob.exists());
        assert!(!attachment.exists());
        drop(backend);
        fs::remove_dir_all(directory).unwrap();
    }

    /// A client saves unopened tasks as skeletons (for example after a
    /// sidebar rename). The daemon must take the edit without treating the
    /// skeleton's empty transcript as the conversation — it used to arrive as
    /// an unstarted session and be deleted.
    #[test]
    fn saving_a_renamed_skeleton_keeps_the_stored_conversation() {
        fn wire(session: &AgentSession) -> AgentSession {
            serde_json::from_value(serde_json::to_value(session).unwrap()).unwrap()
        }
        fn call(backend: &RakuBackend, command: Command) -> ResponsePayload {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        }
        let directory = std::env::temp_dir().join(format!("raku-skeleton-save-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let open = || {
            RakuBackend::new(
                DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
                StateStore::daemon(directory.join("app.db")),
            )
            .unwrap()
        };
        let project = Project::from_path(directory.join("repo"));
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.begin_turn("persist me");
        let session_id = session.id;
        let save = |backend: &RakuBackend, session: &AgentSession| {
            call(
                backend,
                Command::SaveTaskState {
                    projects: vec![project.clone()],
                    live_session_ids: vec![session_id],
                    sessions: vec![wire(session)],
                    session_deltas: Vec::new(),
                    full_session_revisions: HashMap::new(),
                },
            )
        };

        save(&open(), &session);
        let backend = open();
        let ResponsePayload::TaskState { sessions, .. } = call(&backend, Command::LoadTaskState)
        else {
            panic!("expected task state");
        };
        let mut skeleton = sessions
            .into_iter()
            .find(|candidate| candidate.id == session_id)
            .unwrap();
        assert!(!skeleton.detail_loaded);
        assert!(
            !wire(&skeleton).detail_loaded,
            "skeletons stay skeletons on the wire"
        );
        skeleton.title = "Renamed".into();
        skeleton.updated_at += 100;
        save(&backend, &skeleton);
        drop(backend);

        let backend = open();
        let ResponsePayload::Session {
            session: Some(stored),
            ..
        } = call(&backend, Command::HydrateSession { session_id })
        else {
            panic!("the renamed task must still exist");
        };
        assert_eq!(stored.title, "Renamed");
        assert_eq!(stored.messages.len(), session.messages.len());
        assert_eq!(stored.turns.len(), session.turns.len());
        drop(backend);
        let _ = std::fs::remove_dir_all(directory);
    }

    /// A restart leaves the daemon with sessions that do not say they work in
    /// a worktree, and requests may arrive in either order.
    #[test]
    fn removing_a_subagent_deletes_its_reports_wherever_they_are() {
        let directory = std::env::temp_dir().join(format!("raku-report-gone-{}", Uuid::new_v4()));
        let (repo, worktree) = (directory.join("repo"), directory.join("worktree"));
        for path in [&repo, &worktree] {
            std::fs::create_dir_all(path).unwrap();
        }
        let open = || {
            RakuBackend::new(
                DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
                StateStore::daemon(directory.join("app.db")),
            )
            .unwrap()
        };
        let call = |backend: &RakuBackend, session_id: Uuid, command: Command| {
            backend.handle(
                Request {
                    request_id: Uuid::new_v4(),
                    session_id,
                    runtime_id: Uuid::nil(),
                    command,
                },
                backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
            )
        };
        let store = |backend: &RakuBackend, root: &Path, child: Uuid| {
            call(
                backend,
                Uuid::nil(),
                Command::Workspace {
                    operation: WorkspaceOperation::StoreSubagentReport {
                        root: root.to_path_buf(),
                        child,
                        turn: 1,
                        report: "report".into(),
                    },
                },
            )
        };
        let project = Project::from_path(repo.clone());
        let parent = AgentSession::new(project.id, ProviderKind::Codex);
        let child_in = |workspace: SessionWorkspace| {
            let mut child = AgentSession::new(project.id, ProviderKind::Codex);
            child.workspace = workspace;
            child.subagent = Some(crate::model::SubagentOrigin {
                parent_session_id: parent.id,
                call_id: None,
                agent: "explore".into(),
                description: "Look".into(),
                read_only: false,
                background: false,
                delivered: true,
                worked_seconds: None,
                resumed_calls: Vec::new(),
                scheduled_run: None,
            });
            child.begin_turn("look");
            child
        };
        let local = child_in(SessionWorkspace::Local);
        let isolated = child_in(SessionWorkspace::Worktree {
            path: worktree.clone(),
            branch: "raku/look".into(),
        });

        let backend = open();
        call(
            &backend,
            Uuid::nil(),
            Command::SaveTaskState {
                projects: vec![project.clone()],
                live_session_ids: vec![local.id, isolated.id],
                sessions: vec![local.clone(), isolated.clone()],
                session_deltas: Vec::new(),
                full_session_revisions: HashMap::new(),
            },
        )
        .unwrap();
        store(&backend, &repo, local.id).unwrap();
        store(&backend, &worktree, isolated.id).unwrap();
        drop(backend);

        let backend = open();
        assert!(
            backend
                .task_state
                .lock()
                .sessions
                .iter()
                .all(|session| session.workspace == SessionWorkspace::Local),
            "the restarted daemon has not read the worktree yet"
        );
        call(&backend, isolated.id, Command::RemoveSession).unwrap();
        assert!(!worktree.join(".raku").exists());
        assert!(repo.join(".raku/reports").exists(), "another subagent's");
        call(&backend, local.id, Command::RemoveSession).unwrap();
        assert!(!repo.join(".raku").exists());

        // A report still on its way when its subagent goes leaves nothing.
        assert!(store(&backend, &worktree, isolated.id).is_err());
        assert!(!worktree.join(".raku").exists());
        drop(backend);
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// An unopened task moved from the sidebar is saved as a skeleton that
    /// does not know the task ran in a worktree of the old project.
    #[test]
    fn moving_a_skeleton_to_another_project_leaves_the_old_worktree() {
        let directory = std::env::temp_dir().join(format!("raku-skeleton-move-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let open = || {
            RakuBackend::new(
                DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
                StateStore::daemon(directory.join("app.db")),
            )
            .unwrap()
        };
        let call = |backend: &RakuBackend, command: Command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };
        let source = Project::from_path(directory.join("source"));
        let target = Project::from_path(directory.join("target"));
        let mut session = AgentSession::new(source.id, ProviderKind::Codex);
        session.begin_turn("persist me");
        session.workspace = SessionWorkspace::Worktree {
            path: directory.join("worktree"),
            branch: "raku/task".into(),
        };
        session.available_commands = vec![crate::model::ReportedCommand {
            name: "old-project".into(),
            ..Default::default()
        }];
        let session_id = session.id;
        let save = |backend: &RakuBackend, session: &AgentSession| {
            call(
                backend,
                Command::SaveTaskState {
                    projects: vec![source.clone(), target.clone()],
                    live_session_ids: vec![session_id],
                    sessions: vec![session.clone()],
                    session_deltas: Vec::new(),
                    full_session_revisions: HashMap::new(),
                },
            )
        };

        save(&open(), &session);
        let backend = open();
        let ResponsePayload::TaskState { sessions, .. } = call(&backend, Command::LoadTaskState)
        else {
            panic!("expected task state");
        };
        let mut skeleton = sessions
            .into_iter()
            .find(|candidate| candidate.id == session_id)
            .unwrap();
        assert!(!skeleton.detail_loaded);
        let ResponsePayload::Session { sync_revision, .. } =
            call(&backend, Command::HydrateSession { session_id })
        else {
            panic!("expected the stored task");
        };
        skeleton.project_id = target.id;
        skeleton.updated_at += 100;
        save(&backend, &skeleton);
        assert_ne!(
            backend.session_revisions.lock().get(&session_id).copied(),
            sync_revision,
            "a delta built on the old workspace no longer applies"
        );
        drop(backend);

        let backend = open();
        let ResponsePayload::Session {
            session: Some(stored),
            ..
        } = call(&backend, Command::HydrateSession { session_id })
        else {
            panic!("the moved task must still exist");
        };
        assert_eq!(stored.project_id, target.id);
        assert!(stored.workspace.is_local());
        assert!(stored.available_commands.is_empty());
        assert_eq!(stored.messages.len(), session.messages.len());
        drop(backend);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn unavailable_rewind_mode_preserves_files_refs_and_transcript() {
        use crate::model::{RuntimeMode, TurnStatus};
        let git = |cwd: &Path, args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(cwd)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        for provider in [ProviderKind::Pi] {
            for provider_started in [false, true] {
                let directory =
                    std::env::temp_dir().join(format!("raku-rewind-mode-{}", Uuid::new_v4()));
                let cwd = directory.join("repo");
                std::fs::create_dir_all(&cwd).unwrap();
                git(&cwd, &["init", "-q"]);
                git(&cwd, &["config", "user.name", "Raku test"]);
                git(&cwd, &["config", "user.email", "raku@example.test"]);
                std::fs::write(cwd.join("note.txt"), "before the turn").unwrap();
                git(&cwd, &["add", "note.txt"]);
                git(&cwd, &["commit", "-qm", "baseline"]);
                let project = Project::from_path(cwd.clone());
                let mut source = AgentSession::new(project.id, provider);
                source.runtime_mode = RuntimeMode::Ask;
                crate::checkpoint::capture_turn_start(&cwd, source.id, 1).unwrap();
                source.begin_turn("replace the file");
                if provider_started {
                    source.mark_active_turn_provider_started();
                    source.provider_cursor = Some(ProviderResumeCursor::from_session_id(
                        provider,
                        "native".into(),
                    ));
                }
                source.finish_active_turn(TurnStatus::Failed);
                std::fs::write(cwd.join("note.txt"), "keep current work").unwrap();
                let refs = git(
                    &cwd,
                    &[
                        "for-each-ref",
                        "--format=%(refname) %(objectname)",
                        "refs/waku/",
                    ],
                );
                let settings = DaemonSettingsStore::open(directory.join("settings.json")).unwrap();
                settings
                    .replace(raku_protocol::DaemonSettings {
                        provider_binary_overrides: HashMap::from([(
                            provider,
                            std::env::current_exe()
                                .unwrap()
                                .to_string_lossy()
                                .into_owned(),
                        )]),
                        ..Default::default()
                    })
                    .unwrap();
                let backend =
                    RakuBackend::new(settings, StateStore::daemon(directory.join("app.db")))
                        .unwrap();
                {
                    let mut state = backend.task_state.lock();
                    state.projects.push(project);
                    state.push_session(source.clone());
                    backend.task_store.save(&mut state).unwrap();
                }
                let error = backend.rewind_session_to_message(source.id, 1).unwrap_err();
                assert!(
                    error
                        .downcast_ref::<raku_protocol::capabilities::UnsupportedAccessMode>()
                        .is_some()
                );
                assert_eq!(
                    std::fs::read_to_string(cwd.join("note.txt")).unwrap(),
                    "keep current work"
                );
                assert_eq!(
                    git(
                        &cwd,
                        &[
                            "for-each-ref",
                            "--format=%(refname) %(objectname)",
                            "refs/waku/"
                        ]
                    ),
                    refs
                );
                let state = backend.task_state.lock();
                let retained = state
                    .sessions
                    .iter()
                    .find(|session| session.id == source.id)
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(&retained.messages).unwrap(),
                    serde_json::to_value(&source.messages).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(&retained.turns).unwrap(),
                    serde_json::to_value(&source.turns).unwrap()
                );
                drop(state);
                drop(backend);
                let _ = std::fs::remove_dir_all(directory);
            }
        }
    }

    #[test]
    fn cold_pi_history_fork_does_not_require_or_change_the_interactive_mode() {
        use crate::model::RuntimeMode;
        use std::os::unix::fs::PermissionsExt as _;
        for provider in [ProviderKind::Pi] {
            let directory =
                std::env::temp_dir().join(format!("raku-history-mode-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let binary = directory.join("history-provider");
            std::fs::write(&binary, include_str!("driver/fixtures/pi_history.py")).unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            let settings = DaemonSettingsStore::open(directory.join("settings.json")).unwrap();
            settings
                .replace(raku_protocol::DaemonSettings {
                    provider_binary_overrides: HashMap::from([(
                        provider,
                        binary.to_string_lossy().into_owned(),
                    )]),
                    ..Default::default()
                })
                .unwrap();
            let backend =
                RakuBackend::new(settings, StateStore::daemon(directory.join("app.db"))).unwrap();
            let mut source = AgentSession::new(Uuid::new_v4(), provider);
            source.runtime_mode = RuntimeMode::Ask;
            let native_file = directory.join("source.jsonl");
            source.provider_cursor = Some(match provider {
                ProviderKind::Pi => ProviderResumeCursor::Pi {
                    session_id: "source".into(),
                    session_file: Some(native_file),
                },
                _ => unreachable!(),
            });
            let cursor = backend
                .fork_response_with_driver(&source, &directory, 1)
                .unwrap();
            assert_eq!(cursor.native_id(), "forked");
            assert_eq!(source.runtime_mode, RuntimeMode::Ask);
            assert!(backend.sessions.lock().is_empty());
            let log = std::fs::read_to_string(directory.join("history-rpc.log")).unwrap();
            let requests = log
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect::<Vec<_>>();
            assert!(
                requests
                    .iter()
                    .any(|request| matches!(request["type"].as_str(), Some("fork" | "branch")))
            );
            assert!(
                !requests
                    .iter()
                    .any(|request| matches!(request["type"].as_str(), Some("prompt" | "steer")))
            );
            drop(backend);
            let _ = std::fs::remove_dir_all(directory);
        }
    }

    #[test]
    fn stale_runtime_projection_keeps_newer_transcript_cursor() {
        let runtime_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let mut existing = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        existing.status = SessionStatus::Working;
        existing.runtime_event_cursor = Some(crate::model::RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 10,
        });
        existing.push_message(crate::model::MessageRole::Assistant, "complete so far");

        let mut stale = existing.clone();
        stale.title = "Renamed elsewhere".into();
        stale.messages.clear();
        stale.runtime_event_cursor = Some(crate::model::RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 7,
        });

        assert!(session_projection_precedes(
            &existing,
            &stale,
            Some(runtime_id)
        ));
        merge_stale_session_metadata(&mut existing, stale);
        assert_eq!(existing.title, "Renamed elsewhere");
        assert_eq!(existing.messages.len(), 1);
        assert_eq!(existing.runtime_event_cursor.unwrap().sequence, 10);
    }

    #[test]
    fn client_projection_cannot_replace_a_daemon_checkpoint() {
        let mut existing = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        existing.begin_turn("change it");
        existing.finish_active_turn(crate::model::TurnStatus::Completed);
        let checkpoint = Checkpoint {
            turn_count: 1,
            git_ref: "refs/waku/canonical".into(),
            status: CheckpointStatus::Ready,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: 1,
        };
        existing.turns[0].checkpoint = Some(checkpoint.clone());

        let mut incoming = existing.clone();
        incoming.turns[0].checkpoint = Some(Checkpoint {
            git_ref: "refs/waku/stale-client".into(),
            ..checkpoint.clone()
        });
        preserve_daemon_checkpoints(&existing, &mut incoming);

        assert_eq!(incoming.turns[0].checkpoint.as_ref(), Some(&checkpoint));
    }

    #[test]
    fn a_retried_turn_does_not_inherit_the_checkpoint_it_replaces() {
        let mut existing = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        existing.begin_turn("change it");
        existing.finish_active_turn(crate::model::TurnStatus::Failed);
        existing.turns[0].checkpoint = Some(Checkpoint {
            turn_count: 1,
            git_ref: "refs/waku/never-ran".into(),
            status: CheckpointStatus::Unavailable,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: 1,
        });

        let mut retried = existing.clone();
        retried.truncate_after_turn(0);
        retried.begin_turn("change it");
        preserve_daemon_checkpoints(&existing, &mut retried);

        assert_eq!(retried.turns[0].turn_count, 1);
        assert!(retried.turns[0].checkpoint.is_none());
    }

    #[test]
    fn response_fork_titles_follow_one_numbered_sequence() {
        assert_eq!(
            next_response_fork_title("Fix the bug", ["Fix the bug"]),
            "Fix the bug (2)"
        );
        assert_eq!(
            next_response_fork_title(
                "Fix the bug (2)",
                ["Fix the bug", "Fix the bug (2)", "Fix the bug (4)"]
            ),
            "Fix the bug (5)"
        );
        assert_eq!(
            next_response_fork_title("Plan (2026)", ["Plan (2026)"]),
            "Plan (2026) (2)"
        );
    }

    #[test]
    fn message_rewind_requires_a_settled_user_turn_and_provider_cursor() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("change it");
        session.mark_active_turn_provider_started();
        session.provider_cursor = Some(ProviderResumeCursor::Codex {
            thread_id: "thread".into(),
        });
        session.finish_active_turn(crate::model::TurnStatus::Completed);

        assert!(validate_message_rewind(&session, 1).is_ok());

        let mut busy = session.clone();
        busy.status = SessionStatus::Working;
        assert!(validate_message_rewind(&busy, 1).is_err());

        let mut missing_cursor = session.clone();
        missing_cursor.provider_cursor = None;
        assert!(validate_message_rewind(&missing_cursor, 1).is_err());

        let mut missing_message = session;
        missing_message.messages.clear();
        assert!(validate_message_rewind(&missing_message, 1).is_err());
    }

    #[test]
    fn message_rewind_resets_native_session_after_retaining_only_local_failures() {
        let directory =
            std::env::temp_dir().join(format!("raku-rewind-local-failure-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let settings = DaemonSettingsStore::open(directory.join("settings.json")).unwrap();
        let backend =
            RakuBackend::new(settings, StateStore::daemon(directory.join("app.db"))).unwrap();

        for cursor in [ProviderResumeCursor::Claude {
            session_id: Uuid::new_v4().to_string(),
            resume_at: None,
        }] {
            let mut session = AgentSession::new(Uuid::new_v4(), cursor.provider());
            session.begin_turn("failed before provider startup");
            session.finish_active_turn(crate::model::TurnStatus::Failed);

            // Rewinding a local failure alone has no native history to change.
            let (_, _, reset_native_session) = backend
                .rewind_provider_response(
                    &session,
                    &directory,
                    Path::new("unused-provider-binary"),
                    session.provider_turns_after(0),
                    0,
                    None,
                )
                .unwrap();
            assert!(!reset_native_session);

            session.begin_turn("successful retry");
            session.mark_active_turn_provider_started();
            session.finish_active_turn(crate::model::TurnStatus::Completed);
            session.provider_cursor = Some(cursor);
            assert!(validate_message_rewind(&session, 2).is_ok());

            let retained_turn_count = 1;
            let rollback_turns = session.provider_turns_after(retained_turn_count);
            let provider_turn_count = session.provider_turns_through(retained_turn_count);
            let (cursor, message_ids, reset_native_session) = backend
                .rewind_provider_response(
                    &session,
                    &directory,
                    Path::new("unused-provider-binary"),
                    rollback_turns,
                    provider_turn_count,
                    None,
                )
                .unwrap();
            assert!(cursor.is_none());
            assert!(message_ids.is_empty());
            assert!(reset_native_session);
        }

        drop(backend);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn wire_event_round_trip_preserves_ordered_delta_payload() {
        let wire = event_to_wire(DriverEvent::TextDelta("hello".into())).unwrap();
        assert_eq!(wire.kind, "textDelta");
        assert!(matches!(
            event_from_wire(wire).unwrap(),
            DriverEvent::TextDelta(text) if text == "hello"
        ));
    }

    #[test]
    fn pi_session_events_match_between_daemon_and_client_codecs() {
        for event in [
            DriverEvent::SessionCostUpdated(1.5),
            DriverEvent::SteerWithdrawn {
                message: "redirect".into(),
            },
            DriverEvent::ExtensionNotice {
                level: crate::model::NoticeLevel::Error,
                message: "failed".into(),
            },
            DriverEvent::ExtensionStatus {
                key: "ext".into(),
                text: Some("ready".into()),
            },
            DriverEvent::ExtensionStatus {
                key: "ext".into(),
                text: None,
            },
        ] {
            let wire = event_to_wire(event).unwrap();
            let decoded = raku_protocol::event_from_wire(wire.clone()).unwrap();
            let client_wire = raku_protocol::event_to_wire(decoded).unwrap();
            let daemon_wire = event_to_wire(event_from_wire(client_wire).unwrap()).unwrap();
            assert_eq!(wire.kind, daemon_wire.kind);
            assert_eq!(wire.payload, daemon_wire.payload);
        }
    }

    #[test]
    fn reasoning_lifecycle_round_trips_through_daemon_and_client_protocols() {
        for event in [
            DriverEvent::ReasoningStarted {
                id: "block".into(),
                timestamp_ms: 1000,
            },
            DriverEvent::ReasoningBlockDelta {
                id: "block".into(),
                delta: "summary".into(),
            },
            DriverEvent::ReasoningCompleted {
                id: "block".into(),
                timestamp_ms: 42000,
                content: Some("final summary".into()),
            },
            DriverEvent::RequestResolved {
                request_id: "req-42".into(),
            },
        ] {
            let wire = event_to_wire(event).unwrap();
            let decoded = raku_protocol::event_from_wire(wire.clone()).unwrap();
            let client_wire = raku_protocol::event_to_wire(decoded).unwrap();
            let daemon_wire = event_to_wire(event_from_wire(client_wire).unwrap()).unwrap();
            assert_eq!(wire.kind, daemon_wire.kind);
            assert_eq!(wire.payload, daemon_wire.payload);
        }
    }

    #[test]
    fn hydrate_and_pipelined_deltas_preserve_history_and_daemon_checkpoints() {
        use crate::model::{
            ActivityItem, ActivityKind, Message, MessageRole, TranscriptBlock, TurnStatus,
        };
        let directory = std::env::temp_dir().join(format!("raku-daemon-delta-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let open = || {
            RakuBackend::new(
                DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
                StateStore::daemon(directory.join("app.db")),
            )
            .unwrap()
        };
        let call = |backend: &RakuBackend, command: Command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };

        let project = Project::from_path(directory.join("repo"));
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.begin_turn("first prompt");
        let id = session.id;

        let backend = open();
        call(
            &backend,
            Command::SaveTaskState {
                projects: vec![project.clone()],
                live_session_ids: vec![id],
                sessions: vec![session.clone()],
                session_deltas: Vec::new(),
                full_session_revisions: HashMap::new(),
            },
        );
        // Set a daemon-owned Ready checkpoint on turn 1.
        {
            let mut state = backend.task_state.lock();
            state.sessions[0].turns[0].status = TurnStatus::Completed;
            state.sessions[0].turns[0].checkpoint = Some(Checkpoint {
                turn_count: 1,
                git_ref: "refs/raku/checkpoints/turn-1".into(),
                status: CheckpointStatus::Ready,
                files: Vec::new(),
                additions: 1,
                deletions: 0,
                created_at: 42,
            });
            state.mark_session_dirty(id);
            backend.task_store.save(&mut state).unwrap();
        }

        let ResponsePayload::Session {
            session: Some(mut hydrated),
            sync_revision: Some(rev0),
        } = call(&backend, Command::HydrateSession { session_id: id })
        else {
            panic!("expected hydrated session with revision");
        };

        // Pipeline two deltas without an intervening hydrate.
        let rev1 = Uuid::new_v4();
        hydrated.turns[0].checkpoint = None;
        hydrated.push_message(MessageRole::Assistant, "draft reply");
        hydrated.transcript_blocks.push(TranscriptBlock {
            after_message: 1,
            turn_id: Some(hydrated.turns[0].id),
            activities: vec![ActivityItem::new(
                None,
                ActivityKind::Tool,
                "Read",
                Some("lib.rs".into()),
                false,
            )],
        });
        hydrated.updated_at += 1;
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            ..
        } = call(
            &backend,
            Command::SaveTaskState {
                projects: Vec::new(),
                live_session_ids: vec![id],
                sessions: Vec::new(),
                session_deltas: vec![SessionSaveDelta {
                    base_revision: rev0,
                    next_revision: rev1,
                    metadata: hydrated.metadata_snapshot(),
                    message_count: hydrated.messages.len(),
                    message_upserts: vec![IndexedMessage {
                        position: 1,
                        message: hydrated.messages[1].clone(),
                    }],
                    block_count: hydrated.transcript_blocks.len(),
                    block_upserts: vec![IndexedTranscriptBlock {
                        position: 0,
                        block: hydrated.transcript_blocks[0].clone(),
                    }],
                }],
                full_session_revisions: HashMap::new(),
            },
        )
        else {
            panic!("expected TaskStateSaved");
        };
        assert!(rejected_session_ids.is_empty());

        let rev2 = Uuid::new_v4();
        hydrated.messages[1].content = "final reply".into();
        hydrated.transcript_blocks[0].activities[0].complete = true;
        hydrated.updated_at += 1;
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            ..
        } = call(
            &backend,
            Command::SaveTaskState {
                projects: Vec::new(),
                live_session_ids: vec![id],
                sessions: Vec::new(),
                session_deltas: vec![SessionSaveDelta {
                    base_revision: rev1,
                    next_revision: rev2,
                    metadata: hydrated.metadata_snapshot(),
                    message_count: hydrated.messages.len(),
                    message_upserts: vec![IndexedMessage {
                        position: 1,
                        message: Message {
                            content: "final reply".into(),
                            ..hydrated.messages[1].clone()
                        },
                    }],
                    block_count: hydrated.transcript_blocks.len(),
                    block_upserts: vec![IndexedTranscriptBlock {
                        position: 0,
                        block: hydrated.transcript_blocks[0].clone(),
                    }],
                }],
                full_session_revisions: HashMap::new(),
            },
        )
        else {
            panic!("expected TaskStateSaved");
        };
        assert!(rejected_session_ids.is_empty());
        drop(backend);

        let reopened = open();
        let ResponsePayload::Session {
            session: Some(restored),
            sync_revision: Some(_),
        } = call(&reopened, Command::HydrateSession { session_id: id })
        else {
            panic!("expected persisted session");
        };
        assert_eq!(restored.messages.len(), 2);
        assert_eq!(restored.messages[0].content, "first prompt");
        assert_eq!(restored.messages[1].content, "final reply");
        assert_eq!(restored.transcript_blocks.len(), 1);
        assert!(restored.transcript_blocks[0].activities[0].complete);
        assert_eq!(
            restored.turns[0]
                .checkpoint
                .as_ref()
                .map(|c| c.git_ref.as_str()),
            Some("refs/raku/checkpoints/turn-1")
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn delta_save_rehydrates_after_resident_transcript_eviction() {
        let directory = std::env::temp_dir().join(format!("raku-daemon-cold-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let backend = RakuBackend::new(
            DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
            StateStore::daemon(directory.join("app.db")),
        )
        .unwrap();
        let call = |command: Command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };
        let project = Project::from_path(directory.join("repo"));
        let mut sessions = Vec::new();
        for index in 0..=RESIDENT_TRANSCRIPT_WINDOW {
            let mut session = AgentSession::new(project.id, ProviderKind::Codex);
            session.begin_turn(&format!("session {index}"));
            session.updated_at = 100 + index as u64;
            sessions.push(session);
        }
        let target_id = sessions[0].id;
        let rev0 = Uuid::new_v4();
        let mut full_revisions = HashMap::new();
        full_revisions.insert(target_id, rev0);
        let live_ids = sessions.iter().map(|s| s.id).collect();
        call(Command::SaveTaskState {
            projects: vec![project],
            live_session_ids: live_ids,
            sessions,
            session_deltas: Vec::new(),
            full_session_revisions: full_revisions,
        });

        // Oldest session was evicted from memory by `trim_resident_transcripts`.
        {
            let state = backend.task_state.lock();
            assert!(!state.sessions[0].detail_loaded);
        }
        let ResponsePayload::Session {
            session: Some(mut full_target),
            sync_revision: Some(hydrated_rev),
        } = call(Command::HydrateSession {
            session_id: target_id,
        })
        else {
            panic!("expected target session");
        };
        assert_eq!(hydrated_rev, rev0);
        // Evict target again by hydrating newer sessions or direct trim.
        {
            let mut state = backend.task_state.lock();
            trim_resident_transcripts(&mut state, &HashSet::new());
            assert!(
                !state
                    .sessions
                    .iter()
                    .find(|s| s.id == target_id)
                    .unwrap()
                    .detail_loaded
            );
        }

        full_target.push_message(crate::model::MessageRole::Assistant, "cold delta");
        full_target.updated_at += 500;
        let rev1 = Uuid::new_v4();
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            ..
        } = call(Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![target_id],
            sessions: Vec::new(),
            session_deltas: vec![SessionSaveDelta {
                base_revision: rev0,
                next_revision: rev1,
                metadata: full_target.metadata_snapshot(),
                message_count: full_target.messages.len(),
                message_upserts: vec![IndexedMessage {
                    position: 1,
                    message: full_target.messages[1].clone(),
                }],
                block_count: 0,
                block_upserts: Vec::new(),
            }],
            full_session_revisions: HashMap::new(),
        })
        else {
            panic!("expected TaskStateSaved");
        };
        assert!(rejected_session_ids.is_empty());

        let ResponsePayload::Session {
            session: Some(reloaded),
            sync_revision: Some(final_rev),
        } = call(Command::HydrateSession {
            session_id: target_id,
        })
        else {
            panic!("expected hydrated session");
        };
        assert_eq!(final_rev, rev1);
        assert_eq!(reloaded.messages.len(), 2);
        assert_eq!(reloaded.messages[0].content, "session 0");
        assert_eq!(reloaded.messages[1].content, "cold delta");
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn delta_save_rejects_stale_revision_and_converges_after_full_save() {
        let directory = std::env::temp_dir().join(format!("raku-daemon-reject-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let backend = RakuBackend::new(
            DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
            StateStore::daemon(directory.join("app.db")),
        )
        .unwrap();
        let call = |command: Command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };
        let project = Project::from_path(directory.join("repo"));
        let mut session = AgentSession::new(project.id, ProviderKind::Codex);
        session.begin_turn("original");
        let id = session.id;
        let rev0 = Uuid::new_v4();
        call(Command::SaveTaskState {
            projects: vec![project],
            live_session_ids: vec![id],
            sessions: vec![session.clone()],
            session_deltas: Vec::new(),
            full_session_revisions: HashMap::from([(id, rev0)]),
        });

        // Stale base revision is rejected without mutating existing session.
        let mut divergent = session.clone();
        divergent.push_message(crate::model::MessageRole::Assistant, "should reject");
        divergent.updated_at += 10;
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            ..
        } = call(Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![id],
            sessions: Vec::new(),
            session_deltas: vec![SessionSaveDelta {
                base_revision: Uuid::new_v4(),
                next_revision: Uuid::new_v4(),
                metadata: divergent.metadata_snapshot(),
                message_count: divergent.messages.len(),
                message_upserts: vec![IndexedMessage {
                    position: 1,
                    message: divergent.messages[1].clone(),
                }],
                block_count: 0,
                block_upserts: Vec::new(),
            }],
            full_session_revisions: HashMap::new(),
        })
        else {
            panic!("expected TaskStateSaved");
        };
        assert_eq!(rejected_session_ids, vec![id]);
        assert_eq!(backend.task_state.lock().sessions[0].messages.len(), 1);

        // Full save establishes a fresh revision and converges.
        let rev2 = Uuid::new_v4();
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            ..
        } = call(Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![id],
            sessions: vec![divergent.clone()],
            session_deltas: Vec::new(),
            full_session_revisions: HashMap::from([(id, rev2)]),
        })
        else {
            panic!("expected TaskStateSaved");
        };
        assert!(rejected_session_ids.is_empty());

        let rev3 = Uuid::new_v4();
        divergent.push_message(crate::model::MessageRole::User, "after resync");
        divergent.updated_at += 10;
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            ..
        } = call(Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![id],
            sessions: Vec::new(),
            session_deltas: vec![SessionSaveDelta {
                base_revision: rev2,
                next_revision: rev3,
                metadata: divergent.metadata_snapshot(),
                message_count: divergent.messages.len(),
                message_upserts: vec![IndexedMessage {
                    position: 2,
                    message: divergent.messages[2].clone(),
                }],
                block_count: 0,
                block_upserts: Vec::new(),
            }],
            full_session_revisions: HashMap::new(),
        })
        else {
            panic!("expected TaskStateSaved");
        };
        assert!(rejected_session_ids.is_empty());
        assert_eq!(backend.task_state.lock().sessions[0].messages.len(), 3);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn stale_full_save_reports_stale_session_ids_and_rotates_revision() {
        let directory = std::env::temp_dir().join(format!("raku-daemon-stale-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let backend = RakuBackend::new(
            DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
            StateStore::daemon(directory.join("app.db")),
        )
        .unwrap();
        let call = |command: Command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };
        let project = Project::from_path(directory.join("repo"));
        let mut daemon_session = AgentSession::new(project.id, ProviderKind::Codex);
        let id = daemon_session.id;
        daemon_session.begin_turn("first turn");
        daemon_session.push_message(crate::model::MessageRole::Assistant, "authoritative reply");
        daemon_session.updated_at = 200;

        let daemon_rev = Uuid::new_v4();
        call(Command::SaveTaskState {
            projects: vec![project],
            live_session_ids: vec![id],
            sessions: vec![daemon_session.clone()],
            session_deltas: Vec::new(),
            full_session_revisions: HashMap::from([(id, daemon_rev)]),
        });

        // Stale client sends an older transcript (`updated_at = 100`) alongside a full revision.
        let mut stale_full = AgentSession::new(daemon_session.project_id, ProviderKind::Codex);
        stale_full.id = id;
        stale_full.begin_turn("stale prompt");
        stale_full.updated_at = 100;
        let stale_rev = Uuid::new_v4();
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            stale_session_ids,
            ..
        } = call(Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![id],
            sessions: vec![stale_full.clone()],
            session_deltas: Vec::new(),
            full_session_revisions: HashMap::from([(id, stale_rev)]),
        })
        else {
            panic!("expected TaskStateSaved");
        };
        assert!(rejected_session_ids.is_empty());
        assert_eq!(stale_session_ids, vec![id]);
        // Newer transcript was preserved on the daemon.
        assert_eq!(backend.task_state.lock().sessions[0].messages.len(), 2);
        assert_eq!(
            backend.task_state.lock().sessions[0].messages[1].content,
            "authoritative reply"
        );
        // Revision rotated away from both `daemon_rev` and `stale_rev`, so any
        // subsequent delta from the stale client is rejected instead of splicing.
        let current_rev = backend.session_revisions.lock().get(&id).copied().unwrap();
        assert_ne!(current_rev, stale_rev);
        assert_ne!(current_rev, daemon_rev);

        stale_full.push_message(crate::model::MessageRole::Assistant, "should not splice");
        stale_full.updated_at = 300;
        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            stale_session_ids,
            ..
        } = call(Command::SaveTaskState {
            projects: Vec::new(),
            live_session_ids: vec![id],
            sessions: Vec::new(),
            session_deltas: vec![SessionSaveDelta {
                base_revision: stale_rev,
                next_revision: Uuid::new_v4(),
                metadata: stale_full.metadata_snapshot(),
                message_count: stale_full.messages.len(),
                message_upserts: vec![IndexedMessage {
                    position: 1,
                    message: stale_full.messages[1].clone(),
                }],
                block_count: 0,
                block_upserts: Vec::new(),
            }],
            full_session_revisions: HashMap::new(),
        })
        else {
            panic!("expected TaskStateSaved");
        };
        assert_eq!(rejected_session_ids, vec![id]);
        assert!(stale_session_ids.is_empty());
        assert_eq!(
            backend.task_state.lock().sessions[0].messages[1].content,
            "authoritative reply"
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn delta_save_isolates_cold_hydrate_error_without_failing_batch() {
        let directory =
            std::env::temp_dir().join(format!("raku-daemon-hydrate-err-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let open = || {
            RakuBackend::new(
                DaemonSettingsStore::open(directory.join("settings.json")).unwrap(),
                StateStore::daemon(directory.join("app.db")),
            )
            .unwrap()
        };
        let call = |backend: &RakuBackend, command: Command| {
            backend
                .handle(
                    Request {
                        request_id: Uuid::new_v4(),
                        session_id: Uuid::nil(),
                        runtime_id: Uuid::nil(),
                        command,
                    },
                    backend.hub.event_sink(Uuid::nil(), Uuid::nil()),
                )
                .unwrap()
        };

        let backend = open();
        let project = Project::from_path(directory.join("repo"));
        let mut corrupt = AgentSession::new(project.id, ProviderKind::Codex);
        corrupt.begin_turn("corrupt initial");
        corrupt.updated_at = 100;
        let corrupt_id = corrupt.id;
        let corrupt_rev0 = Uuid::new_v4();

        let mut healthy = AgentSession::new(project.id, ProviderKind::Codex);
        healthy.begin_turn("healthy initial");
        healthy.updated_at = 100;
        let healthy_id = healthy.id;
        let healthy_rev0 = Uuid::new_v4();

        call(
            &backend,
            Command::SaveTaskState {
                projects: vec![project],
                live_session_ids: vec![corrupt_id, healthy_id],
                sessions: vec![corrupt.clone(), healthy.clone()],
                session_deltas: Vec::new(),
                full_session_revisions: HashMap::from([
                    (corrupt_id, corrupt_rev0),
                    (healthy_id, healthy_rev0),
                ]),
            },
        );

        // Evict `corrupt` in memory and corrupt its stored detail JSON in SQLite.
        {
            let mut state = backend.task_state.lock();
            let entry = state
                .sessions
                .iter_mut()
                .find(|s| s.id == corrupt_id)
                .unwrap();
            entry.detail_loaded = false;
            entry.messages.clear();
            entry.transcript_blocks.clear();
        }
        let connection = rusqlite::Connection::open(directory.join("app.db")).unwrap();
        let updated = connection
            .execute(
                "UPDATE session_details SET data = 'not-json' WHERE session_id = ?1",
                rusqlite::params![corrupt_id.to_string()],
            )
            .unwrap();
        assert_eq!(updated, 1);
        drop(connection);

        corrupt.push_message(crate::model::MessageRole::Assistant, "corrupt delta");
        corrupt.updated_at = 200;
        healthy.push_message(crate::model::MessageRole::Assistant, "healthy delta");
        healthy.updated_at = 200;
        let healthy_rev1 = Uuid::new_v4();

        let ResponsePayload::TaskStateSaved {
            rejected_session_ids,
            stale_session_ids,
            ..
        } = call(
            &backend,
            Command::SaveTaskState {
                projects: Vec::new(),
                live_session_ids: vec![corrupt_id, healthy_id],
                sessions: Vec::new(),
                session_deltas: vec![
                    SessionSaveDelta {
                        base_revision: corrupt_rev0,
                        next_revision: Uuid::new_v4(),
                        metadata: corrupt.metadata_snapshot(),
                        message_count: corrupt.messages.len(),
                        message_upserts: vec![IndexedMessage {
                            position: 1,
                            message: corrupt.messages[1].clone(),
                        }],
                        block_count: 0,
                        block_upserts: Vec::new(),
                    },
                    SessionSaveDelta {
                        base_revision: healthy_rev0,
                        next_revision: healthy_rev1,
                        metadata: healthy.metadata_snapshot(),
                        message_count: healthy.messages.len(),
                        message_upserts: vec![IndexedMessage {
                            position: 1,
                            message: healthy.messages[1].clone(),
                        }],
                        block_count: 0,
                        block_upserts: Vec::new(),
                    },
                ],
                full_session_revisions: HashMap::new(),
            },
        )
        else {
            panic!("expected TaskStateSaved");
        };
        assert_eq!(rejected_session_ids, vec![corrupt_id]);
        assert!(stale_session_ids.is_empty());
        assert!(!backend.session_revisions.lock().contains_key(&corrupt_id));
        assert_eq!(
            backend.session_revisions.lock().get(&healthy_id).copied(),
            Some(healthy_rev1)
        );
        drop(backend);

        let reopened = open();
        let ResponsePayload::Session {
            session: Some(restored_healthy),
            ..
        } = call(
            &reopened,
            Command::HydrateSession {
                session_id: healthy_id,
            },
        )
        else {
            panic!("expected healthy session");
        };
        assert_eq!(restored_healthy.messages.len(), 2);
        assert_eq!(restored_healthy.messages[1].content, "healthy delta");
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn daemon_history_executor_runs_cross_project_without_prompts() {
        use std::sync::Arc;
        use std::time::Duration;

        struct RecordingControl {
            tx: crossbeam_channel::Sender<(String, crate::model::HostToolResponse)>,
        }

        impl crate::driver::DriverControl for RecordingControl {
            fn provider(&self) -> ProviderKind {
                ProviderKind::Claude
            }
            fn prompt(&self, _prompt: String) {}
            fn capabilities(&self) -> raku_protocol::capabilities::RuntimeCapabilities {
                Default::default()
            }
            fn cancel(&self) {}
            fn respond(&self, _request_id: String, _option_id: String) {}
            fn respond_host_tool(
                &self,
                request_id: String,
                response: crate::model::HostToolResponse,
            ) {
                let _ = self.tx.send((request_id, response));
            }
            fn context_breakdown(
                &self,
                _detail: raku_protocol::context_inspection::ContextDetail,
            ) {
            }
            fn rollback(&self, _turns: usize) -> anyhow::Result<Option<ProviderResumeCursor>> {
                Ok(None)
            }
        }

        let dir = std::env::temp_dir().join(format!("raku-daemon-history-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("app.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        crate::persistence::apply_migrations(&conn).unwrap();
        let proj_a = Uuid::new_v4();
        let proj_b = Uuid::new_v4();
        conn.execute(
            "INSERT INTO projects(id, name, path, position, created_at) VALUES(?1, 'Alpha', ?2, 0, 100)",
            rusqlite::params![proj_a.to_string(), dir.to_str().unwrap()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projects(id, name, path, position, created_at) VALUES(?1, 'Beta', ?2, 1, 100)",
            rusqlite::params![proj_b.to_string(), dir.to_str().unwrap()],
        )
        .unwrap();
        let root_id = Uuid::new_v4();
        let child_id = Uuid::new_v4();
        let hist_b = Uuid::new_v4();
        conn.execute(
            "INSERT INTO sessions(id, project_id, title, provider, status, created_at, updated_at) VALUES(?1, ?2, 'Beta work', 'claude', 'idle', 100, 200)",
            rusqlite::params![hist_b.to_string(), proj_b.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages(id, session_id, position, role, content, attachments, tokens, created_at, streaming) VALUES(?1, ?2, 0, 'user', 'secret beta', '[]', '[]', 150, 0)",
            rusqlite::params![Uuid::new_v4().to_string(), hist_b.to_string()],
        )
        .unwrap();
        drop(conn);

        let (resp_tx, resp_rx) = crossbeam_channel::unbounded();
        let driver = DriverHandle::from_control(Arc::new(RecordingControl { tx: resp_tx }));
        let executor = Arc::new(DaemonHistoryExecutor::default());

        // Cross-project overview and cross-project read execute directly without
        // emitting any permission prompt, even when no owner client is connected.
        executor.dispatch(
            db_path.clone(),
            root_id,
            Some(proj_a),
            driver.clone(),
            DaemonToolRequest {
                request_id: "r-all-overview".into(),
                call_id: None,
                tool: DaemonToolKind::History,
                arguments: serde_json::json!({ "action": "overview", "project": "all" }),
            },
        );
        executor.dispatch(
            db_path.clone(),
            root_id,
            Some(proj_a),
            driver.clone(),
            DaemonToolRequest {
                request_id: "r-cross-read".into(),
                call_id: None,
                tool: DaemonToolKind::History,
                arguments: serde_json::json!({ "action": "read", "session_id": hist_b.to_string() }),
            },
        );
        // Unpersisted caller (`caller_project_id: None`) can still query `project: "all"`.
        executor.dispatch(
            db_path.clone(),
            child_id,
            None,
            driver,
            DaemonToolRequest {
                request_id: "r-unpersisted-all".into(),
                call_id: None,
                tool: DaemonToolKind::History,
                arguments: serde_json::json!({ "action": "overview", "project": "all" }),
            },
        );

        let mut ok_ids = Vec::new();
        for _ in 0..3 {
            let (id, resp) = resp_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(!resp.is_error, "unexpected error for {id}: {:?}", resp.content);
            ok_ids.push(id);
        }
        ok_ids.sort();
        assert_eq!(ok_ids, vec!["r-all-overview", "r-cross-read", "r-unpersisted-all"]);
        assert_eq!(*executor.in_flight.lock().unwrap(), 0);

        let _ = std::fs::remove_dir_all(dir);
    }
}
