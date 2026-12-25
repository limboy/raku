//! Answers the `raku` command line tool.
//!
//! The tool connects to a socket beside the task database, sends one request
//! and reads one response. Listening, reading, and path resolution stay off
//! the UI thread; only applying a request touches app state.

mod listener;

use gpui::{AsyncApp, WindowHandle};
use raku_protocol::cli::{
    CliCommand, CliErrorCode, CliRequest, CliResponse, ProjectSelector, mode_argument,
};

use super::*;

/// How long a request may wait for the launch scan that locates provider CLIs.
/// The command line tool waits longer than this for its answer.
const PROVIDER_DETECTION_TIMEOUT: Duration = Duration::from_secs(20);
const PROVIDER_DETECTION_POLL: Duration = Duration::from_millis(100);

/// A project as request matching sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Candidate {
    id: Uuid,
    name: String,
    path: PathBuf,
}

struct SendRequest {
    /// Becomes the task's ID.
    id: Uuid,
    prompt: String,
    provider: Option<ProviderKind>,
    model: Option<String>,
    mode: RuntimeMode,
}

/// Start answering requests for as long as the app runs.
pub(crate) fn serve(window: WindowHandle<Raku>, cx: &mut App) {
    let requests = listener::start(raku_protocol::cli::socket_path());
    cx.spawn(async move |cx| {
        while let Ok(call) = requests.recv().await {
            // One request can wait for provider detection; others need not.
            cx.spawn(async move |cx| {
                let response = answer(call.request, window, cx).await;
                let _ = call.reply.send(response);
            })
            .detach();
        }
    })
    .detach();
}

async fn answer(request: CliRequest, window: WindowHandle<Raku>, cx: &mut AsyncApp) -> CliResponse {
    let answered = match request.command {
        CliCommand::Open { path } => open(path, window, cx).await,
        CliCommand::Send {
            project,
            prompt,
            provider,
            model,
            mode,
            open,
        } => {
            let request = SendRequest {
                id: request.request_id,
                prompt,
                provider,
                model,
                mode,
            };
            send(project, request, open, window, cx).await
        }
    };
    answered.unwrap_or_else(|error| error)
}

fn quitting<E>(_: E) -> CliResponse {
    CliResponse::error(CliErrorCode::NotReady, "Raku is quitting")
}

async fn open(
    path: PathBuf,
    window: WindowHandle<Raku>,
    cx: &mut AsyncApp,
) -> Result<CliResponse, CliResponse> {
    // A project removed from the list is still here, and opening it brings it
    // back, as New Project does.
    let projects = window
        .update(cx, |raku, _, _| raku.cli_projects(true))
        .map_err(quitting)?;
    let path = cx
        .background_executor()
        .spawn(async move { directory_to_open(&path, &projects) })
        .await?;
    window
        .update(cx, |raku, window, cx| {
            let project = raku.open_project(path, cx);
            window.activate_window();
            cx.activate(true);
            CliResponse::Opened { project }
        })
        .map_err(quitting)
}

async fn send(
    project: ProjectSelector,
    request: SendRequest,
    open: bool,
    window: WindowHandle<Raku>,
    cx: &mut AsyncApp,
) -> Result<CliResponse, CliResponse> {
    let projects = window
        .update(cx, |raku, _, _| raku.cli_projects(false))
        .map_err(quitting)?;
    let project_id = cx
        .background_executor()
        .spawn(async move { matching_project(&project, &projects) })
        .await?;
    // Until the launch scan finishes no provider has an executable, and a task
    // started now would only report that its provider is missing.
    let deadline = Instant::now() + PROVIDER_DETECTION_TIMEOUT;
    while !window
        .update(cx, |raku, _, _| raku.provider_detection_completed)
        .map_err(quitting)?
    {
        if Instant::now() >= deadline {
            return Err(CliResponse::error(
                CliErrorCode::NotReady,
                "Raku is still looking for installed agents. Try again in a moment",
            ));
        }
        cx.background_executor()
            .timer(PROVIDER_DETECTION_POLL)
            .await;
    }
    window
        .update(cx, |raku, window, cx| {
            let session_id = request.id;
            let response = raku.start_cli_task(project_id, request, cx)?;
            if open {
                raku.select_session(session_id, cx);
                window.activate_window();
                cx.activate(true);
            }
            Ok(response)
        })
        .map_err(quitting)?
}

impl Raku {
    fn cli_projects(&self, include_removed: bool) -> Vec<Candidate> {
        self.state
            .projects
            .iter()
            .filter(|project| {
                !project.is_projectless()
                    && (include_removed || !self.state.removed_project_ids.contains(&project.id))
            })
            .map(|project| Candidate {
                id: project.id,
                name: project.name.clone(),
                path: project.path.clone(),
            })
            .collect()
    }

    /// Start a task without disturbing the one on screen or its draft.
    fn start_cli_task(
        &mut self,
        project_id: Uuid,
        request: SendRequest,
        cx: &mut Context<Self>,
    ) -> Result<CliResponse, CliResponse> {
        let session_id = request.id;
        // The same request again, so report the task it already started.
        if self.cli_session(session_id).is_none() {
            // The project may have gone while the request was waiting.
            if !self
                .cli_projects(false)
                .iter()
                .any(|project| project.id == project_id)
            {
                return Err(CliResponse::error(
                    CliErrorCode::ProjectNotFound,
                    "the project was removed from Raku",
                ));
            }
            validate_prompt(&request.prompt)?;
            let session = new_cli_session(&self.state, project_id, &request, |provider| {
                self.provider_enabled(provider)
            });
            validate_provider(
                session.provider,
                session.runtime_mode,
                self.provider_enabled(session.provider),
            )?;
            self.state.push_session(session);
            self.submit_submission_for_session(
                session_id,
                ComposerSubmission::plain(request.prompt),
                cx,
            );
        }
        self.cli_session(session_id)
            .map(|session| CliResponse::Accepted {
                session_id,
                url: crate::session_link::url(session_id),
                project: self
                    .state
                    .projects
                    .iter()
                    .find(|project| project.id == session.project_id)
                    .map(Project::display_name)
                    .unwrap_or_default(),
                provider: session.provider,
                model: self.model_for_session(session).map(str::to_owned),
                mode: session.runtime_mode,
            })
            .ok_or_else(|| quitting(()))
    }

    fn cli_session(&self, session_id: Uuid) -> Option<&AgentSession> {
        self.state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
    }
}

/// The task a request describes. The choices made here belong to it alone:
/// neither the project's remembered model nor the app's last access mode
/// changes.
fn new_cli_session(
    state: &PersistedState,
    project_id: Uuid,
    request: &SendRequest,
    enabled: impl Fn(ProviderKind) -> bool,
) -> AgentSession {
    let mut session = state.new_session(project_id);
    session.id = request.id;
    session.runtime_mode = request.mode;
    let mut provider = request.provider;
    // The remembered provider may never have been chosen, or be gone by now. A
    // named model belongs to it, though, so that request is left to fail.
    if provider.is_none() && request.model.is_none() && !enabled(session.provider) {
        provider = usable_provider(request.mode, enabled);
    }
    if let Some(provider) = provider
        && provider != session.provider
    {
        session.provider = provider;
        session.agent_preset = None;
        session.model = None;
        session.reasoning_effort = None;
        session.service_tier = None;
        session.context_window = None;
    }
    if let Some(model) = &request.model
        && session.model.as_ref() != Some(model)
    {
        // As in the model picker: a model comes with its own remembered traits.
        (
            session.reasoning_effort,
            session.service_tier,
            session.context_window,
        ) = state.model_traits_for(session.provider, model);
        session.model = Some(model.clone());
    }
    session
}

fn validate_prompt(prompt: &str) -> Result<(), CliResponse> {
    if prompt.trim().is_empty() {
        return Err(CliResponse::error(
            CliErrorCode::InvalidRequest,
            "the prompt is empty",
        ));
    }
    if compaction::compact_invocation(prompt).is_some() {
        return Err(CliResponse::error(
            CliErrorCode::InvalidRequest,
            "/compact needs an existing conversation, and this starts a new task",
        ));
    }
    Ok(())
}

/// The first enabled provider, preferring one that supports `mode`.
fn usable_provider(
    mode: RuntimeMode,
    enabled: impl Fn(ProviderKind) -> bool,
) -> Option<ProviderKind> {
    let candidates = || ProviderKind::ALL.into_iter().filter(|kind| enabled(*kind));
    candidates()
        .find(|provider| provider.validate_access_mode(mode).is_ok())
        .or_else(|| candidates().next())
}

fn validate_provider(
    provider: ProviderKind,
    mode: RuntimeMode,
    enabled: bool,
) -> Result<(), CliResponse> {
    if !enabled {
        return Err(CliResponse::error(
            CliErrorCode::ProviderUnavailable,
            format!(
                "{} is not installed, or is turned off in Raku's settings",
                provider.display_name()
            ),
        ));
    }
    if provider.validate_access_mode(mode).is_err() {
        let supported = provider
            .capabilities()
            .access_modes
            .iter()
            .map(|mode| mode_argument(*mode))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(CliResponse::error(
            CliErrorCode::ModeUnsupported,
            format!(
                "{} does not support --mode {}. It supports: {supported}",
                provider.display_name(),
                mode_argument(mode)
            ),
        ));
    }
    Ok(())
}

/// Reads the filesystem, so background only.
fn directory_to_open(path: &Path, projects: &[Candidate]) -> Result<PathBuf, CliResponse> {
    let path = canonical_directory(path)?;
    if crate::projectless::is_projectless_path(&path) {
        return Err(CliResponse::error(
            CliErrorCode::InvalidRequest,
            format!("{} belongs to a task with no project", path.display()),
        ));
    }
    // Keep the path the project was added with, which may be a symlink.
    Ok(projects
        .iter()
        .find(|project| canonical(&project.path) == path)
        .map(|project| project.path.clone())
        .unwrap_or(path))
}

/// Reads the filesystem, so background only.
fn matching_project(
    selector: &ProjectSelector,
    projects: &[Candidate],
) -> Result<Uuid, CliResponse> {
    match selector {
        ProjectSelector::Path { path } => {
            let path = canonical_directory(path)?;
            projects
                .iter()
                .map(|project| (project.id, canonical(&project.path)))
                .filter(|(_, root)| path.starts_with(root))
                .max_by_key(|(_, root)| root.components().count())
                .map(|(id, _)| id)
                .ok_or_else(|| {
                    CliResponse::error(
                        CliErrorCode::ProjectNotFound,
                        format!(
                            "{} is not in a Raku project. Add it with `raku open`",
                            path.display()
                        ),
                    )
                })
        }
        ProjectSelector::Name { name } => {
            let wanted = name.to_lowercase();
            let matches = projects
                .iter()
                .filter(|project| project.name.to_lowercase() == wanted)
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [project] => Ok(project.id),
                [] => Err(CliResponse::error(
                    CliErrorCode::ProjectNotFound,
                    format!(
                        "no Raku project is named {name}. \
                         Use its path, or add it with `raku open`"
                    ),
                )),
                several => Err(CliResponse::Error {
                    code: CliErrorCode::ProjectAmbiguous,
                    message: format!(
                        "{} projects are named {name}. Choose one by path:",
                        several.len()
                    ),
                    candidates: several.iter().map(|project| project.path.clone()).collect(),
                }),
            }
        }
    }
}

fn canonical_directory(path: &Path) -> Result<PathBuf, CliResponse> {
    path.canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| {
            CliResponse::error(
                CliErrorCode::InvalidRequest,
                format!("{} is not a directory", path.display()),
            )
        })
}

/// A project whose folder is gone keeps its recorded path.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(name: &str, path: impl Into<PathBuf>) -> Candidate {
        Candidate {
            id: Uuid::new_v4(),
            name: name.into(),
            path: path.into(),
        }
    }

    fn code(response: Result<impl std::fmt::Debug, CliResponse>) -> CliErrorCode {
        match response.unwrap_err() {
            CliResponse::Error { code, .. } => code,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    fn send_request(
        provider: Option<ProviderKind>,
        model: Option<&str>,
        mode: RuntimeMode,
    ) -> SendRequest {
        SendRequest {
            id: Uuid::new_v4(),
            prompt: "fix it".into(),
            provider,
            model: model.map(Into::into),
            mode,
        }
    }

    #[test]
    fn a_path_selects_the_deepest_project_around_it() {
        let directory = std::env::temp_dir().join(format!("raku-cli-{}", Uuid::new_v4()));
        let nested = directory.join("app/packages/web/src");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(directory.join("app-two")).unwrap();
        let link = directory.join("link");
        std::os::unix::fs::symlink(directory.join("app"), &link).unwrap();

        // Registered through a symlink, and with the temporary directory's own
        // symlinked prefix.
        let app = candidate("app", &link);
        let web = candidate("web", directory.join("app/packages/web"));
        let projects = [app.clone(), web.clone()];
        let find = |path: PathBuf| matching_project(&ProjectSelector::Path { path }, &projects);
        assert_eq!(find(nested), Ok(web.id));
        assert_eq!(find(directory.join("app/packages")), Ok(app.id));
        // A shared name prefix is not containment.
        assert_eq!(
            code(find(directory.join("app-two"))),
            CliErrorCode::ProjectNotFound
        );
        assert_eq!(
            code(find(directory.join("missing"))),
            CliErrorCode::InvalidRequest
        );

        // Opening reuses the registered spelling, or registers the real path.
        assert_eq!(
            directory_to_open(&directory.join("app"), &projects),
            Ok(link)
        );
        assert_eq!(
            directory_to_open(&directory.join("app-two"), &projects),
            Ok(directory.join("app-two").canonicalize().unwrap())
        );
        std::fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_name_must_mean_exactly_one_project() {
        let raku = candidate("Raku", "/work/raku");
        let projects = [
            raku.clone(),
            candidate("app", "/a/app"),
            candidate("App", "/b/app"),
        ];
        let find =
            |name: &str| matching_project(&ProjectSelector::Name { name: name.into() }, &projects);
        assert_eq!(find("raku"), Ok(raku.id));
        assert_eq!(code(find("rak")), CliErrorCode::ProjectNotFound);
        match find("app").unwrap_err() {
            CliResponse::Error {
                code, candidates, ..
            } => {
                assert_eq!(code, CliErrorCode::ProjectAmbiguous);
                assert_eq!(
                    candidates,
                    [PathBuf::from("/a/app"), PathBuf::from("/b/app")]
                );
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn a_task_takes_its_id_and_mode_from_the_request() {
        let mut state = PersistedState::empty();
        state.last_runtime_mode = RuntimeMode::Ask;
        let request = send_request(None, None, RuntimeMode::FullAccess);
        let session = new_cli_session(&state, Uuid::new_v4(), &request, |_| true);
        assert_eq!(session.id, request.id);
        assert_eq!(session.runtime_mode, RuntimeMode::FullAccess);
        assert_eq!(state.last_runtime_mode, RuntimeMode::Ask);
    }

    #[test]
    fn a_task_runs_in_the_projects_own_checkout() {
        let mut state = PersistedState::empty();
        let project_id = Uuid::new_v4();
        state.remember_workspace_choice(
            project_id,
            &crate::model::SessionWorkspace::NewWorktree { base_branch: None },
        );
        assert!(!state.new_task_workspace(project_id).is_local());
        let request = send_request(None, None, RuntimeMode::FullAccess);
        let session = new_cli_session(&state, project_id, &request, |_| true);
        assert!(session.workspace.is_local());
    }

    #[test]
    fn overrides_do_not_carry_over_another_models_options() {
        let mut state = PersistedState::empty();
        let project_id = Uuid::new_v4();
        let mut remembered = AgentSession::new(project_id, ProviderKind::Claude);
        remembered.model = Some("opus".into());
        remembered.reasoning_effort = Some("high".into());
        remembered.context_window = Some("1m".into());
        let remembered_id = remembered.id;
        state.push_session(remembered);
        state.remember_session_model_selection(remembered_id);
        let session = |provider, model| {
            new_cli_session(
                &state,
                project_id,
                &send_request(provider, model, RuntimeMode::FullAccess),
                |_| true,
            )
        };

        let plain = session(None, None);
        assert_eq!(plain.provider, ProviderKind::Claude);
        assert_eq!(plain.model.as_deref(), Some("opus"));
        assert_eq!(plain.reasoning_effort.as_deref(), Some("high"));

        // Naming the current choice changes nothing.
        let same = session(Some(ProviderKind::Claude), Some("opus"));
        assert_eq!(same.reasoning_effort.as_deref(), Some("high"));

        let other_provider = session(Some(ProviderKind::Pi), None);
        assert_eq!(other_provider.provider, ProviderKind::Pi);
        assert_eq!(other_provider.model, None);
        assert_eq!(other_provider.reasoning_effort, None);
        assert_eq!(other_provider.context_window, None);

        let other_model = session(None, Some("haiku"));
        assert_eq!(other_model.provider, ProviderKind::Claude);
        assert_eq!(other_model.model.as_deref(), Some("haiku"));
        assert_eq!(other_model.reasoning_effort, None);
        assert_eq!(other_model.context_window, None);
    }

    #[test]
    fn a_missing_default_provider_gives_way_to_an_installed_one() {
        let mut state = PersistedState::empty();
        state.last_model = Some("gpt".into());
        let provider = |request: SendRequest, installed: &[ProviderKind]| {
            let session = new_cli_session(&state, Uuid::new_v4(), &request, |provider| {
                installed.contains(&provider)
            });
            (session.provider, session.model)
        };
        let request = |provider, model| send_request(provider, model, RuntimeMode::FullAccess);
        let (codex, claude, pi) = (ProviderKind::Codex, ProviderKind::Claude, ProviderKind::Pi);
        assert_eq!(state.last_provider, codex);

        // Its model stays behind with it.
        assert_eq!(provider(request(None, None), &[pi]), (pi, None));
        assert_eq!(
            provider(request(None, None), &[codex, pi]),
            (codex, Some("gpt".into()))
        );
        // An explicit choice is never replaced, nor the provider of a model.
        assert_eq!(provider(request(Some(codex), None), &[pi]).0, codex);
        assert_eq!(provider(request(None, Some("gpt")), &[pi]).0, codex);
        // Nothing to fall back to.
        assert_eq!(provider(request(None, None), &[]).0, codex);

        // Pi only runs with Full Access.
        let ask = || send_request(None, None, RuntimeMode::Ask);
        assert_eq!(provider(ask(), &[pi, claude]).0, claude);
        assert_eq!(provider(ask(), &[pi]).0, pi);
    }

    #[test]
    fn requests_that_cannot_run_are_refused_before_a_task_exists() {
        assert!(validate_prompt("explain /compact").is_ok());
        assert_eq!(
            code(validate_prompt("/compact")),
            CliErrorCode::InvalidRequest
        );
        assert_eq!(
            code(validate_prompt("/compact focus on tests")),
            CliErrorCode::InvalidRequest
        );
        assert_eq!(code(validate_prompt(" \n")), CliErrorCode::InvalidRequest);

        for provider in ProviderKind::ALL {
            assert!(validate_provider(provider, RuntimeMode::FullAccess, true).is_ok());
            assert_eq!(
                code(validate_provider(provider, RuntimeMode::FullAccess, false)),
                CliErrorCode::ProviderUnavailable
            );
        }
        assert_eq!(
            code(validate_provider(ProviderKind::Pi, RuntimeMode::Ask, true)),
            CliErrorCode::ModeUnsupported
        );
    }
}
