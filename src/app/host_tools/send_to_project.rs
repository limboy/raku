//! `send_to_project`: an agent starts a session in one of the user's projects.
//!
//! The new session is an ordinary one that belongs to the user. It gets the
//! prompt and nothing else from the caller, and its reply stays there.

use serde_json::{Value, json};

use super::*;
use crate::app::quick_entry::build_quick_entry_session_from_state;
use crate::app::{ComposerSubmission, compaction};
use crate::model::Project;
use crate::persistence::PersistedState;

/// A call that passed every check, ready to start.
#[derive(Clone, Debug)]
pub(super) struct PreparedSend {
    session: AgentSession,
    prompt: String,
    project: String,
    path: PathBuf,
}

fn parse_arguments(arguments: &Value) -> Result<(&str, &str), HostToolResponse> {
    let invalid = |message: &str| host_tool_error_response("invalid_arguments", message, None);
    let text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let project = text("project").ok_or_else(|| invalid("`project` is required"))?;
    let prompt = text("prompt").ok_or_else(|| invalid("`prompt` is required"))?;
    // An approval has to show all of what it approves.
    if prompt.chars().count() > MAX_APPROVAL_EXECUTABLE_CHARS {
        return Err(invalid(&format!(
            "`prompt` is longer than {MAX_APPROVAL_EXECUTABLE_CHARS} characters"
        )));
    }
    if compaction::compact_invocation(prompt).is_some() {
        return Err(invalid(
            "/compact needs an existing conversation, and this starts a new session",
        ));
    }
    Ok((project, prompt))
}

fn is_listed(state: &PersistedState, project: &Project) -> bool {
    !project.is_projectless() && !state.removed_project_ids.contains(&project.id)
}

/// Finds a listed project other than the caller's own, by path or by name,
/// ignoring the name's case. An error carries the projects to choose from,
/// which is how an agent learns their names.
fn find_project<'a>(
    state: &'a PersistedState,
    caller_project: Uuid,
    wanted: &str,
) -> Result<&'a Project, HostToolResponse> {
    let name = wanted.to_lowercase();
    let has_path = |project: &Project| project.path == Path::new(wanted);
    let has_name = |project: &Project| project.name.to_lowercase() == name;
    let (own, others): (Vec<&Project>, Vec<&Project>) = state
        .projects
        .iter()
        .filter(|project| is_listed(state, project))
        .partition(|project| project.id == caller_project);

    if let Some(project) = others.iter().find(|project| has_path(project)) {
        return Ok(project);
    }
    let named = others
        .iter()
        .copied()
        .filter(|project| has_name(project))
        .collect::<Vec<_>>();
    let (code, message, choices) = match named.as_slice() {
        [project] => return Ok(project),
        [_, _, ..] => (
            "project_ambiguous",
            format!("Several projects are named {wanted}. Choose one by path"),
            &named,
        ),
        [] if others.is_empty() => (
            "project_not_found",
            "Raku has no other project. The user can add one from the sidebar".to_owned(),
            &others,
        ),
        [] if own
            .iter()
            .any(|project| has_path(project) || has_name(project)) =>
        {
            (
                "same_project",
                format!("This session is already in {wanted}. Choose another project"),
                &others,
            )
        }
        [] => (
            "project_not_found",
            format!("No project in Raku is named {wanted}. Choose one of these"),
            &others,
        ),
    };
    let choices = choices
        .iter()
        .map(|project| json!({ "name": project.name, "path": project.path.to_string_lossy() }))
        .collect::<Vec<_>>();
    Err(host_tool_error_response(
        code,
        message,
        Some(json!({ "projects": choices })),
    ))
}

/// The session to start: the project's own agent and workspace choices, in
/// the caller's access mode.
///
/// The caller's agent steps in when the project's cannot run in that mode, so
/// the mode is never widened to suit the agent.
fn new_session(
    state: &PersistedState,
    project_id: Uuid,
    caller_agent: (ProviderKind, Option<String>),
    mode: RuntimeMode,
    enabled: impl Fn(ProviderKind) -> bool,
) -> Result<AgentSession, String> {
    let supported = |session: &AgentSession| session.provider.validate_access_mode(mode);
    let mut session = build_quick_entry_session_from_state(state, project_id, None, &enabled)?;
    if supported(&session).is_err() {
        session =
            build_quick_entry_session_from_state(state, project_id, Some(&caller_agent), &enabled)?;
        supported(&session).map_err(|error| error.to_string())?;
    }
    session.runtime_mode = mode;
    Ok(session)
}

/// Checks an approved session against what changed while the user decided.
///
/// It starts as the approval showed it, except that access the caller has
/// since lost is taken from it too.
fn recheck(
    state: &PersistedState,
    send: &mut PreparedSend,
    caller_mode: RuntimeMode,
    enabled: impl Fn(ProviderKind) -> bool,
) -> Result<(), HostToolResponse> {
    if !state
        .projects
        .iter()
        .any(|project| project.id == send.session.project_id && is_listed(state, project))
    {
        return Err(host_tool_error_response(
            "project_not_found",
            format!("{} was removed from Raku", send.project),
            None,
        ));
    }
    let unavailable =
        |message: String| host_tool_error_response("provider_unavailable", message, None);
    let provider = send.session.provider;
    if !enabled(provider) {
        return Err(unavailable(format!(
            "{} is no longer available",
            provider.display_name()
        )));
    }
    if access_mode_tightens(send.session.runtime_mode, caller_mode) {
        provider
            .validate_access_mode(caller_mode)
            .map_err(|error| unavailable(error.to_string()))?;
        send.session.runtime_mode = caller_mode;
    }
    Ok(())
}

fn check_may_send(host_tools: &HostToolsState, caller: Uuid) -> Result<(), HostToolResponse> {
    if host_tools.agent_started.contains(&caller) {
        return Err(host_tool_error_response(
            "not_allowed",
            "An agent started this session, so it cannot start others until the user writes in it",
            None,
        ));
    }
    if host_tools.runs_that_sent.contains(&caller) {
        return Err(host_tool_error_response(
            "not_allowed",
            "A scheduled run can send work to a project once, and this run already has",
            None,
        ));
    }
    Ok(())
}

fn build_approval(
    key: HostToolKey,
    conn: Uuid,
    received_at: Instant,
    ctx: &CallerContext,
    req: HostToolRequest,
    send: PreparedSend,
) -> PendingHostToolApproval {
    let target = format!(
        "{} ({}, {})",
        send.path.display(),
        send.session.provider.display_name(),
        send.session.runtime_mode.label()
    );
    let title = tr!("permission.send_to_project", project = send.project);
    let mut approval = build_host_tool_approval(
        key,
        conn,
        received_at,
        req,
        ctx,
        None,
        Some(target),
        None,
        false,
        None,
        None,
    );
    approval.title = match &ctx.group_member_name {
        Some(member) => format!("{member}: {title}"),
        None => title,
    };
    approval.send = Some(Box::new(send));
    approval
}

/// What the transcript row shows: the project and the start of the prompt.
pub(super) fn activity_summary(activity: &ActivityItem) -> String {
    match (&activity.display_target, &activity.display_description) {
        (Some(project), Some(prompt)) => format!("{project} · {prompt}"),
        (Some(project), None) => project.clone(),
        (None, _) => activity.title.clone(),
    }
}

impl crate::app::Raku {
    fn prepare_send_to_project(
        &self,
        ctx: &CallerContext,
        arguments: &Value,
    ) -> Result<PreparedSend, HostToolResponse> {
        check_may_send(&self.host_tools, ctx.caller_session_id)?;
        let (wanted, prompt) = parse_arguments(arguments)?;
        let run = self.acting_run(ctx.caller_session_id);
        let caller_session = run.map_or(ctx.caller_session_id, |(task, _)| task);
        let caller = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == caller_session)
            .ok_or_else(|| {
                host_tool_error_response("cancelled", "Caller session is no longer eligible", None)
            })?;
        let model = run.map_or(&caller.model, |(_, run)| &run.model);
        let project = find_project(&self.state, caller.project_id, wanted)?;
        let session = new_session(
            &self.state,
            project.id,
            (ctx.provider, model.clone()),
            ctx.runtime_mode,
            |provider| self.provider_enabled(provider),
        )
        .map_err(|message| host_tool_error_response("provider_unavailable", message, None))?;
        Ok(PreparedSend {
            session,
            prompt: prompt.to_owned(),
            project: project.display_name(),
            path: project.path.clone(),
        })
    }

    pub(super) fn dispatch_send_to_project(
        &mut self,
        key: HostToolKey,
        conn: Uuid,
        received_at: Instant,
        ctx: CallerContext,
        req: HostToolRequest,
        cx: &mut Context<Self>,
    ) {
        let send = match self.prepare_send_to_project(&ctx, &req.arguments) {
            Ok(send) => send,
            Err(response) => return self.send_host_tool_response_if_live(&key, conn, response),
        };
        match evaluate_write_policy(
            &ctx,
            req.tool,
            "send",
            true,
            None,
            None,
            &self.host_tools.allowed_origins,
        ) {
            WritePolicyOutcome::Allow => {
                if ctx.is_scheduled_run() {
                    self.host_tools.runs_that_sent.insert(ctx.caller_session_id);
                }
                self.start_sent_session(&key, conn, req.call_id.as_deref(), send, cx);
            }
            WritePolicyOutcome::Prompt { .. } => {
                self.host_tools.register_in_flight(
                    key.clone(),
                    conn,
                    req.call_id.clone(),
                    req.tool,
                    true,
                    true,
                    None,
                );
                let approval = build_approval(key, conn, received_at, &ctx, req, send);
                self.enqueue_host_tool_approval(approval, cx);
            }
            WritePolicyOutcome::Deny { code, message } => {
                self.send_host_tool_response_if_live(
                    &key,
                    conn,
                    host_tool_error_response(code, message, None),
                );
            }
        }
    }

    pub(super) fn execute_approved_send_to_project(
        &mut self,
        approval: PendingHostToolApproval,
        ctx: CallerContext,
        cx: &mut Context<Self>,
    ) {
        let (key, conn) = (approval.key, approval.connection_id);
        self.host_tools.take_in_flight(&key);
        let Some(mut send) = approval.send.map(|send| *send) else {
            return;
        };
        match recheck(&self.state, &mut send, ctx.runtime_mode, |provider| {
            self.provider_enabled(provider)
        }) {
            Ok(()) => {
                self.start_sent_session(&key, conn, approval.request.call_id.as_deref(), send, cx);
            }
            Err(response) => self.send_host_tool_response_if_live(&key, conn, response),
        }
    }

    /// Starts the session without leaving the one on screen.
    fn start_sent_session(
        &mut self,
        key: &HostToolKey,
        conn: Uuid,
        call_id: Option<&str>,
        send: PreparedSend,
        cx: &mut Context<Self>,
    ) {
        let session_id = send.session.id;
        let payload = json!({
            "session_id": session_id,
            "url": crate::session_link::url(session_id),
            "status": "starting",
            "project": send.project,
            "provider": send.session.provider.display_name(),
            "model": self.model_for_session(&send.session),
            "access": raku_protocol::cli::mode_argument(send.session.runtime_mode),
        });
        self.state.push_session(send.session);
        self.host_tools.agent_started.insert(session_id);
        // Without a list of its own, a leading `/name` would be looked up among
        // the commands of the project on screen.
        self.quick_entry_commands
            .insert(session_id, Rc::new(Vec::new()));
        self.submit_submission_for_session(session_id, ComposerSubmission::plain(send.prompt), cx);
        if !self.submission_preparations.contains(&session_id) {
            self.quick_entry_commands.remove(&session_id);
        }
        self.host_tools.record_call_surface(
            call_id,
            HostToolKind::SendToProject,
            session_id,
            false,
        );
        self.send_host_tool_response_if_live(
            key,
            conn,
            HostToolResponse {
                content: vec![HostToolContent::Text {
                    text: payload.to_string(),
                }],
                is_error: false,
            },
        );
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with(paths: &[&str]) -> PersistedState {
        let mut state = PersistedState::empty();
        state.projects = paths
            .iter()
            .map(|path| Project::from_path(PathBuf::from(path)))
            .collect();
        state
    }

    fn error(response: HostToolResponse) -> Value {
        assert!(response.is_error);
        let [HostToolContent::Text { text }] = response.content.as_slice() else {
            panic!("expected one text block");
        };
        serde_json::from_str(text).unwrap()
    }

    const ELSEWHERE: Uuid = Uuid::nil();

    #[test]
    fn projects_are_found_by_name_or_path() {
        let state = state_with(&["/work/Api", "/work/web"]);
        for wanted in ["api", "Api", "/work/Api", "/work/Api/"] {
            assert_eq!(
                find_project(&state, ELSEWHERE, wanted).unwrap().id,
                state.projects[0].id,
                "{wanted}"
            );
        }
    }

    #[test]
    fn an_unknown_name_lists_the_projects_still_in_raku() {
        let mut state = state_with(&["/work/api", "/work/web", "/work/old"]);
        state.removed_project_ids.insert(state.projects[2].id);
        for wanted in ["backend", "old", "/work/old"] {
            let error = error(find_project(&state, ELSEWHERE, wanted).unwrap_err());
            assert_eq!(error["error"], "project_not_found");
            assert_eq!(
                error["projects"],
                json!([
                    { "name": "api", "path": "/work/api" },
                    { "name": "web", "path": "/work/web" },
                ])
            );
        }
    }

    #[test]
    fn a_shared_name_needs_a_path() {
        let state = state_with(&["/work/api", "/home/api", "/work/web"]);
        let error = error(find_project(&state, ELSEWHERE, "api").unwrap_err());
        assert_eq!(error["error"], "project_ambiguous");
        assert_eq!(error["projects"].as_array().unwrap().len(), 2);
        assert_eq!(
            find_project(&state, ELSEWHERE, "/home/api").unwrap().id,
            state.projects[1].id
        );
        // From inside one of them, the name can only mean the other.
        assert_eq!(
            find_project(&state, state.projects[0].id, "api")
                .unwrap()
                .id,
            state.projects[1].id
        );
    }

    #[test]
    fn a_session_cannot_send_to_its_own_project() {
        let mut state = state_with(&["/work/api", "/work/web"]);
        let own = state.projects[0].id;
        for wanted in ["api", "/work/api"] {
            let error = error(find_project(&state, own, wanted).unwrap_err());
            assert_eq!(error["error"], "same_project");
            assert_eq!(
                error["projects"],
                json!([{ "name": "web", "path": "/work/web" }])
            );
        }
        state.projects.truncate(1);
        let error = error(find_project(&state, own, "web").unwrap_err());
        assert_eq!(error["error"], "project_not_found");
        assert_eq!(error["projects"], json!([]));
        assert!(!error["message"].as_str().unwrap().contains("Choose"));
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_unicode_can_still_be_listed() {
        use std::os::unix::ffi::OsStrExt as _;
        let mut state = state_with(&[]);
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/work/\xff")).to_owned();
        state.projects.push(Project::from_path(path));
        let error = error(find_project(&state, ELSEWHERE, "api").unwrap_err());
        assert_eq!(error["projects"].as_array().unwrap().len(), 1);
    }

    fn caller(runtime_mode: RuntimeMode) -> CallerContext {
        CallerContext {
            caller_session_id: Uuid::from_u128(1),
            surface_session_id: Uuid::from_u128(1),
            provider: ProviderKind::Claude,
            runtime_mode,
            effective_read_only: false,
            plan_mode: false,
            group_member_name: None,
        }
    }

    fn prepared(state: &PersistedState, mode: RuntimeMode) -> PreparedSend {
        let project = &state.projects[0];
        let mut session = AgentSession::new(project.id, ProviderKind::Claude);
        session.runtime_mode = mode;
        PreparedSend {
            session,
            prompt: "Add the endpoint".into(),
            project: project.display_name(),
            path: project.path.clone(),
        }
    }

    #[test]
    fn a_session_an_agent_started_sends_only_after_the_user_writes() {
        let (sent, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut host_tools = HostToolsState::default();
        host_tools.agent_started.insert(sent);
        host_tools.user_wrote_in(other);
        assert_eq!(
            error(check_may_send(&host_tools, sent).unwrap_err())["error"],
            "not_allowed"
        );
        assert!(check_may_send(&host_tools, other).is_ok());
        host_tools.user_wrote_in(sent);
        assert!(check_may_send(&host_tools, sent).is_ok());
    }

    #[test]
    fn a_scheduled_run_sends_once() {
        let (run, next_run) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut host_tools = HostToolsState::default();
        assert!(check_may_send(&host_tools, run).is_ok());
        host_tools.runs_that_sent.insert(run);
        assert_eq!(
            error(check_may_send(&host_tools, run).unwrap_err())["error"],
            "not_allowed"
        );
        assert!(check_may_send(&host_tools, next_run).is_ok());
    }

    #[test]
    fn the_approval_shows_the_session_it_starts() {
        let state = state_with(&["/work/api"]);
        let send = prepared(&state, RuntimeMode::Ask);
        let session_id = send.session.id;
        let prompt = format!("First line\n{}\nLast line\u{202e}", "x".repeat(5_000));
        let mut ctx = caller(RuntimeMode::Ask);
        let build = |ctx: &CallerContext| {
            build_approval(
                HostToolKey {
                    caller_session_id: ctx.caller_session_id,
                    runtime_id: Uuid::from_u128(3),
                    request_id: "send".into(),
                },
                Uuid::from_u128(4),
                Instant::now(),
                ctx,
                HostToolRequest {
                    request_id: "send".into(),
                    call_id: None,
                    tool: HostToolKind::SendToProject,
                    arguments: json!({ "project": "api", "prompt": prompt }),
                },
                send.clone(),
            )
        };
        let approval = build(&ctx);
        assert!(approval.title.contains("api"));
        for shown in [
            "/work/api",
            ProviderKind::Claude.display_name(),
            &RuntimeMode::Ask.label(),
            "First line\n",
            "Last line\\u{202e}",
        ] {
            assert!(approval.detail.contains(shown), "{shown}");
        }
        assert!(!approval.offer_allow_origin);
        assert_eq!(approval.send.unwrap().session.id, session_id);

        ctx.group_member_name = Some("Reviewer".into());
        assert!(build(&ctx).title.starts_with("Reviewer: "));
    }

    #[test]
    fn an_approved_session_starts_as_shown_unless_access_was_lost() {
        let mut state = state_with(&["/work/api"]);
        // Choosing another agent for the project does not change the approval.
        state.last_provider = ProviderKind::Pi;
        let mut send = prepared(&state, RuntimeMode::AutoAcceptEdits);
        recheck(&state, &mut send, RuntimeMode::FullAccess, |_| true).unwrap();
        assert_eq!(send.session.provider, ProviderKind::Claude);
        assert_eq!(send.session.runtime_mode, RuntimeMode::AutoAcceptEdits);
        recheck(&state, &mut send, RuntimeMode::Ask, |_| true).unwrap();
        assert_eq!(send.session.runtime_mode, RuntimeMode::Ask);

        let refused = recheck(&state, &mut send, RuntimeMode::Ask, |_| false).unwrap_err();
        assert_eq!(error(refused)["error"], "provider_unavailable");
        let mut pi = prepared(&state, RuntimeMode::FullAccess);
        pi.session.provider = ProviderKind::Pi;
        let refused = recheck(&state, &mut pi, RuntimeMode::Ask, |_| true).unwrap_err();
        assert_eq!(error(refused)["error"], "provider_unavailable");
        state.removed_project_ids.insert(state.projects[0].id);
        let refused = recheck(&state, &mut send, RuntimeMode::Ask, |_| true).unwrap_err();
        assert_eq!(error(refused)["error"], "project_not_found");
    }

    #[test]
    fn arguments_are_checked_before_anything_starts() {
        assert_eq!(
            parse_arguments(&json!({ "project": " api ", "prompt": " fix it\n" })).unwrap(),
            ("api", "fix it")
        );
        for arguments in [
            json!({ "prompt": "fix it" }),
            json!({ "project": "api" }),
            json!({ "project": "api", "prompt": "  " }),
            json!({ "project": "api", "prompt": "/compact" }),
            json!({ "project": "api", "prompt": "x".repeat(MAX_APPROVAL_EXECUTABLE_CHARS + 1) }),
        ] {
            assert_eq!(
                error(parse_arguments(&arguments).unwrap_err())["error"],
                "invalid_arguments"
            );
        }
    }

    #[test]
    fn a_sent_session_keeps_the_callers_access() {
        let mut state = state_with(&["/work/api"]);
        let project_id = state.projects[0].id;
        state.last_runtime_mode = RuntimeMode::FullAccess;
        state.last_provider = ProviderKind::Claude;
        let caller = || (ProviderKind::Claude, Some("caller-model".to_owned()));

        let session =
            new_session(&state, project_id, caller(), RuntimeMode::Ask, |_| true).unwrap();
        assert_eq!(session.project_id, project_id);
        assert_eq!(session.provider, ProviderKind::Claude);
        assert_eq!(session.runtime_mode, RuntimeMode::Ask);

        // Pi cannot ask, so the caller's agent takes over instead of the
        // session running unsupervised.
        state.last_provider = ProviderKind::Pi;
        assert!(
            ProviderKind::Pi
                .validate_access_mode(RuntimeMode::Ask)
                .is_err()
        );
        let session =
            new_session(&state, project_id, caller(), RuntimeMode::Ask, |_| true).unwrap();
        assert_eq!(session.provider, ProviderKind::Claude);
        assert_eq!(session.model.as_deref(), Some("caller-model"));
        assert_eq!(session.runtime_mode, RuntimeMode::Ask);

        let session = new_session(
            &state,
            project_id,
            caller(),
            RuntimeMode::FullAccess,
            |_| true,
        )
        .unwrap();
        assert_eq!(session.provider, ProviderKind::Pi);

        assert!(
            new_session(&state, project_id, caller(), RuntimeMode::Ask, |provider| {
                provider == ProviderKind::Pi
            })
            .is_err()
        );
    }

    #[test]
    fn only_full_access_sends_without_asking() {
        let mut ctx = caller(RuntimeMode::FullAccess);
        let policy = |ctx: &CallerContext| {
            evaluate_write_policy(
                ctx,
                HostToolKind::SendToProject,
                "send",
                true,
                None,
                None,
                &HashSet::new(),
            )
        };
        assert_eq!(policy(&ctx), WritePolicyOutcome::Allow);
        for mode in [
            RuntimeMode::Ask,
            RuntimeMode::AutoAcceptEdits,
            RuntimeMode::Auto,
        ] {
            ctx.runtime_mode = mode;
            assert!(
                matches!(policy(&ctx), WritePolicyOutcome::Prompt { .. }),
                "{mode:?}"
            );
        }
        ctx.runtime_mode = RuntimeMode::FullAccess;
        ctx.plan_mode = true;
        assert!(matches!(policy(&ctx), WritePolicyOutcome::Deny { .. }));
        ctx.plan_mode = false;
        ctx.effective_read_only = true;
        assert!(matches!(policy(&ctx), WritePolicyOutcome::Deny { .. }));
    }

    fn activity(arguments: Value) -> ActivityItem {
        ActivityItem::new(
            Some("call".into()),
            crate::model::ActivityKind::Tool,
            "send_to_project",
            None,
            true,
        )
        .with_arguments(Some(arguments.to_string()))
        .with_tool_name(Some("mcp__raku__send_to_project"))
    }

    #[test]
    fn the_transcript_row_names_the_project_and_the_first_line() {
        let detail = |arguments| activity_host_tool_detail(&activity(arguments)).unwrap();
        assert_eq!(
            detail(json!({ "project": "/work/api", "prompt": "Add the endpoint\nDetails" })),
            "api · Add the endpoint"
        );
        assert_eq!(detail(json!({ "project": "api" })), "api");
        assert_eq!(detail(json!({})), "send_to_project");
        // Prepared with the event, so a frame never reads the arguments.
        let mut row = activity(json!({ "project": "api", "prompt": "Fix it" }));
        row.arguments = None;
        assert_eq!(activity_host_tool_detail(&row).unwrap(), "api · Fix it");
    }

    #[test]
    fn a_row_links_only_to_the_session_the_result_names() {
        let (started, invented) = (Uuid::from_u128(7), Uuid::from_u128(8));
        let link = |activity: &ActivityItem| {
            activity_host_tool_surface(activity, &HashMap::new()).map(|(_, id)| id)
        };
        let pending =
            activity(json!({ "project": "api", "prompt": "Fix it", "session_id": invented }));
        assert_eq!(link(&pending), None);
        let done = pending
            .clone()
            .with_output(Some(json!({ "session_id": started }).to_string()));
        assert_eq!(link(&done), Some(started));
        assert_eq!(link(&done.with_failed(true)), None);
    }
}
