use super::*;
use crate::driver::test_event_channel;
use crate::model::NoticeLevel;
use raku_protocol::composer::CommandScope;

fn options(effort: Option<&str>) -> SessionOptions {
    SessionOptions {
        mode: RuntimeMode::FullAccess,
        plan_mode: false,
        model: Some("claude-opus-5-5".into()),
        reasoning_effort: effort.map(str::to_owned),
        service_tier: None,
        context_window: None,
    }
}

fn disconnected_driver() -> (ClaudeDriver, crossbeam_channel::Receiver<CommandMessage>) {
    let (commands, received) = unbounded();
    (
        ClaudeDriver {
            commands,
            permission: Default::default(),
            reasoning_effort: Arc::new(Mutex::new(Some("high".into()))),
            supports_flag_settings: Default::default(),
            pending_permissions: Default::default(),
            pending_user_inputs: Default::default(),
            pending_plans: Default::default(),
            subagent_calls: Default::default(),
            host_tool_calls: Default::default(),
            next_context_request: Default::default(),
        },
        received,
    )
}

#[test]
fn unsupported_effort_changes_restart_instead_of_being_dropped() {
    let (driver, commands) = disconnected_driver();
    assert!(driver.apply_options(options(Some("high"))));
    assert!(matches!(
        commands.try_recv(),
        Ok(CommandMessage::Options(_))
    ));
    assert!(!driver.apply_options(options(Some("ultracode"))));
    assert!(commands.is_empty());
    assert_eq!(driver.reasoning_effort.lock().as_deref(), Some("high"));
    driver.supports_flag_settings.store(true, Ordering::Release);
    assert!(driver.apply_options(options(Some("ultracode"))));
    assert!(driver.apply_options(options(Some("high"))));
    assert!(driver.apply_options(options(None)));
    assert_eq!(
        effort_settings(Some("high")),
        json!({"effortLevel":"high","ultracode":false})
    );
    assert_eq!(
        effort_settings(None),
        json!({"effortLevel":null,"ultracode":false})
    );
    assert_eq!(
        effort_settings(Some("ultracode")),
        json!({"effortLevel":"ultracode","ultracode":true})
    );
}

#[test]
fn only_human_prompts_receive_human_provenance() {
    let human = user_message_payload("Fix the test", true);
    assert_eq!(human.pointer("/origin/kind"), Some(&json!("human")));
    Uuid::parse_str(human["uuid"].as_str().unwrap()).unwrap();
    assert_eq!(
        user_message_payload("A delegated task", false).pointer("/origin/kind"),
        Some(&json!("unclassified"))
    );
    let report = crate::model::subagent_result(
        None,
        crate::model::SubagentOutcome::Completed,
        "The fix is ready",
    );
    assert_eq!(
        user_message_payload(&report, true).pointer("/origin/kind"),
        Some(&json!("task-notification"))
    );
}

#[test]
fn escalated_requests_wait_in_both_automatic_modes() {
    for mode in [
        RuntimeMode::Ask,
        RuntimeMode::AutoAcceptEdits,
        RuntimeMode::Auto,
    ] {
        assert_eq!(permission_policy(mode), PermissionPolicy::Ask);
        let (events, received) = test_event_channel();
        let (commands, requests) = unbounded();
        let mut state = ClaudeStreamState::default();
        handle_message(
            &json!({"type":"control_request","request_id":"ask","request":{
                "subtype":"can_use_tool","tool_name":"Bash","input":{"command":"mv a b"},
                "default_to_no":true,"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"mv *"}],"behavior":"allow","destination":"localSettings"}]
            }}),
            "s",
            &events,
            &commands,
            &Mutex::new(true),
            permission_policy(mode),
            &mut state,
        );
        assert!(requests.is_empty());
        let permission = received
            .try_iter()
            .find_map(|event| {
                if let DriverEvent::Permission { options, .. } = event {
                    Some(options)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(
            permission
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>(),
            ["deny", "allow", "allow_session", "always_allow"]
        );
        let pending = state.pending_permissions.lock();
        assert_eq!(
            pending["ask"]["allow_session"]["updatedPermissions"][0]["destination"],
            "session"
        );
        assert_eq!(
            pending["ask"]["always_allow"]["updatedPermissions"][0]["destination"],
            "localSettings"
        );
    }
}

#[test]
fn org_and_unchecked_requests_offer_only_one_time_approval() {
    for key in [
        "suppress_always_allow_rule",
        "suppressAlwaysAllowRule",
        "auto_mode_unchecked",
    ] {
        let (events, received) = test_event_channel();
        let (commands, _) = unbounded();
        let state = ClaudeStreamState::default();
        let mut value = json!({"request_id":"ask","request":{"tool_name":"Bash","permission_suggestions":[{"type":"addRules","destination":"userSettings"}]}});
        value["request"][key] = json!(true);
        request_permission(&value, &events, &commands, PermissionPolicy::Ask, &state);
        let DriverEvent::Permission { options, .. } = received.recv().unwrap() else {
            panic!()
        };
        assert_eq!(
            options
                .iter()
                .map(|option| option.id.as_str())
                .collect::<Vec<_>>(),
            ["allow", "deny"]
        );
    }
}

#[test]
fn permission_replies_use_only_choices_offered_by_the_provider() {
    let (driver, received) = disconnected_driver();
    driver.pending_permissions.lock().insert("ask".into(), json!({"allow_session":{"behavior":"allow","updatedPermissions":[{"type":"addRules","destination":"session"}]}}));
    driver.respond("ask".into(), "unknown".into());
    assert!(received.is_empty());
    driver.respond("ask".into(), "allow_session".into());
    let CommandMessage::Raw(reply) = received.recv().unwrap() else {
        panic!()
    };
    assert_eq!(
        reply.pointer("/response/response/updatedPermissions/0/destination"),
        Some(&json!("session"))
    );
    driver.respond("ask".into(), "allow_session".into());
    assert!(received.is_empty());
}

#[test]
fn initialization_and_command_changes_keep_rich_metadata() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    for message in [
        json!({"type":"control_response","response":{"request_id":INITIALIZE_REQUEST_ID,"subtype":"success","response":{"commands":[{"name":"review","description":"Review code","argumentHint":"[path]","aliases":["audit"]}],"capabilities":["future_capability"],"claude_code_version":"2.1.340"}}}),
        json!({"type":"system","subtype":"init","slash_commands":["review","audit"]}),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    let catalogs = received
        .try_iter()
        .filter_map(|event| {
            if let DriverEvent::AvailableCommands(commands) = event {
                Some(commands)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(catalogs.len(), 2);
    assert_eq!(catalogs[0], catalogs[1]);
    assert_eq!(catalogs[1][0].description, "Review code");
    assert_eq!(catalogs[1][0].argument_hint.as_deref(), Some("[path]"));
    assert_eq!(catalogs[1][0].scope, Some(CommandScope::Skill));
    assert!(state.capabilities.contains("future_capability"));
    assert!(!*turn.lock());
    handle_message(
        &json!({"type":"system","subtype":"commands_changed","commands":[]}),
        "s",
        &events,
        &commands,
        &turn,
        PermissionPolicy::Ask,
        &mut state,
    );
    assert!(
        matches!(received.recv().unwrap(), DriverEvent::AvailableCommands(commands) if commands.is_empty())
    );
}

#[test]
fn permission_status_changes_update_the_live_policy_without_starting_a_turn() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    for mode in ["acceptEdits", "plan", "auto"] {
        handle_message(
            &json!({"type":"system","subtype":"status","status":null,"permissionMode":mode}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::AutoApprove,
            &mut state,
        );
    }
    let updates = received.try_iter().collect::<Vec<_>>();
    assert_eq!(updates.len(), 3);
    assert!(matches!(
        updates[1],
        DriverEvent::PermissionModeUpdated {
            mode: None,
            plan_mode: true
        }
    ));
    assert_eq!(state.permission.lock().mode, RuntimeMode::Auto);
    assert!(!*turn.lock());
}

#[test]
fn boot_failures_and_integrity_warnings_do_not_disappear() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    for message in [
        json!({"type":"result","is_error":true,"startup_failure_reason":"resume_target_not_found","errors":["No such session"]}),
        json!({"type":"system","subtype":"init","plugin_errors":[{"plugin":"review","type":"path-not-found","message":"Missing plugin"}]}),
        json!({"type":"system","subtype":"session_writes_lost","error_code":"ENOSPC","lost":["transcript"]}),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &Mutex::new(false),
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    let updates = received.try_iter().collect::<Vec<_>>();
    assert!(
        matches!(&updates[0], DriverEvent::Error(error) if error.contains("resume target not found") && error.contains("No such session"))
    );
    assert!(
        matches!(&updates[1], DriverEvent::ExtensionNotice { level:NoticeLevel::Warning, message } if message.contains("Missing plugin"))
    );
    assert!(
        matches!(&updates[2], DriverEvent::ExtensionNotice { level:NoticeLevel::Error, message } if message.contains("ENOSPC"))
    );
}

#[test]
fn resumed_agents_route_by_agent_id_and_old_run_notifications_are_ignored() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    for message in [
        json!({"type":"system","subtype":"task_started","task_id":"agent","run_id":"002","parent_task_id":"parent","subagent_type":"reviewer","is_backgrounded":true}),
        json!({"type":"assistant","uuid":"reply","agent_id":"agent","parent_tool_use_id":"new-parent","message":{"content":[{"type":"text","text":"Agent output"},{"type":"thinking","thinking":"Checking"}]}}),
        json!({"type":"system","subtype":"task_notification","task_id":"agent","run_id":"001","status":"stopped","reason":"unfinished_at_resume"}),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    let updates = received.try_iter().collect::<Vec<_>>();
    assert_eq!(updates.len(), 2);
    assert!(
        matches!(&updates[0], DriverEvent::BackgroundWork(BackgroundWorkEvent::Upsert(item)) if item.parent_id.as_deref() == Some("parent") && item.key.kind == BackgroundWorkKind::Subagent)
    );
    assert!(
        matches!(&updates[1], DriverEvent::BackgroundWork(BackgroundWorkEvent::OutputDelta { key, delta }) if key.provider_id == "agent" && delta.contains("Agent output") && delta.contains("Checking"))
    );
    assert!(state.live_tasks.contains("agent"));
    assert!(!*turn.lock());
}

#[test]
fn superseded_output_is_replayed_in_provider_order_and_deduplicated() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(true);
    for (id, text, supersedes) in [
        ("first", "Keep this", json!([])),
        ("old", "Refused", json!([])),
        ("replacement", "Corrected", json!(["old"])),
        ("replacement", "Corrected", json!(["old"])),
    ] {
        handle_message(
            &json!({"type":"assistant","uuid":id,"supersedes":supersedes,"message":{"content":[{"type":"text","text":text}]}}),
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    let updates = received.try_iter().collect::<Vec<_>>();
    assert!(matches!(updates[2], DriverEvent::TurnOutputReset));
    assert_eq!(
        updates
            .iter()
            .skip(3)
            .filter_map(|event| if let DriverEvent::TextDelta(text) = event {
                Some(text.as_str())
            } else {
                None
            })
            .collect::<Vec<_>>(),
        ["Keep this", "Corrected"]
    );
    assert_eq!(state.turn_messages.len(), 2);
}

#[test]
fn context_reset_replaces_native_cursor_and_discards_stale_pending_requests() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    state
        .pending_user_inputs
        .lock()
        .insert("stale".into(), json!({}));
    handle_message(
        &json!({"type":"conversation_reset","new_conversation_id":"new-session"}),
        "old-session",
        &events,
        &commands,
        &Mutex::new(true),
        PermissionPolicy::Ask,
        &mut state,
    );
    assert!(matches!(
        received.recv().unwrap(),
        DriverEvent::ConversationReset
    ));
    assert!(
        matches!(received.recv().unwrap(), DriverEvent::Connected { provider_cursor:Some(ProviderResumeCursor::Claude { session_id, resume_at:None }) } if session_id == "new-session")
    );
    assert!(state.pending_user_inputs.lock().is_empty());
}

#[test]
fn mcp_elicitation_waits_for_input_even_in_full_access_mode() {
    let (events, received) = test_event_channel();
    let (commands, raw_requests) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    handle_message(
        &json!({"type":"control_request","request_id":"form","request":{
            "subtype":"elicitation","mcp_server_name":"search","message":"Search settings",
            "requested_schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}
        }}),
        "s",
        &events,
        &commands,
        &turn,
        PermissionPolicy::AutoApprove,
        &mut state,
    );
    assert!(matches!(received.recv().unwrap(), DriverEvent::TurnStarted));
    assert!(matches!(
        received.recv().unwrap(),
        DriverEvent::UserInputRequested {
            delivery: UserInputDelivery::CancellableRequest,
            ..
        }
    ));
    assert!(raw_requests.is_empty());
    let (mut driver, requests) = disconnected_driver();
    driver.pending_user_inputs = state.pending_user_inputs.clone();
    driver.respond_user_input(
        "form".into(),
        vec![UserInputAnswer {
            question_id: "query".into(),
            answers: vec!["hello".into()],
        }],
    );
    let CommandMessage::RespondElicitation {
        request, answers, ..
    } = requests.recv().unwrap()
    else {
        panic!("expected an elicitation answer");
    };
    assert_eq!(
        elicitation_response(&request, &answers),
        json!({"action":"accept","content":{"query":"hello"}})
    );
}

#[test]
fn stale_background_snapshots_cannot_settle_a_resumed_task() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    for message in [
        json!({"type":"system","subtype":"task_started","task_id":"agent","run_id":"002","task_type":"local_agent","is_backgrounded":true}),
        json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"agent","run_id":"001","task_type":"local_agent"}]}),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    let update = received.try_iter().last().unwrap();
    assert!(
        matches!(update, DriverEvent::BackgroundWork(BackgroundWorkEvent::ReconcileLive { items }) if items.len() == 1 && items[0].key.provider_id == "agent" && items[0].status.is_live())
    );
}

#[test]
fn live_options_reach_the_same_process_before_its_next_prompt() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = std::env::temp_dir().join(format!("raku-claude-bridge-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let binary = directory.join("claude");
    std::fs::write(&binary, include_str!("../fixtures/claude_bridge.sh")).unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (events, received) = test_event_channel();
    let driver = ClaudeDriver::start(
        DriverStartOptions {
            binary,
            cwd: directory.clone(),
            mode: RuntimeMode::FullAccess,
            plan_mode: false,
            model: Some("claude-opus-5-5".into()),
            reasoning_effort: Some("high".into()),
            service_tier: None,
            context_window: None,
            agent_preset: None,
            provider_cursor: None,
            read_only: false,
            subagent: Default::default(),
            host_tools: Default::default(),
            daemon_tools: Vec::new(),
            custom_instructions: None,
            composer_predictions_enabled: false,
        },
        events,
    )
    .unwrap();
    loop {
        if matches!(received.recv_timeout(Duration::from_secs(5)).unwrap(), DriverEvent::AvailableCommands(commands) if commands.iter().any(|command| command.name == "ready"))
        {
            break;
        }
    }
    for effort in [Some("ultracode"), Some("high"), None] {
        assert!(driver.apply_options(options(effort)));
        driver.prompt("/help".into());
        loop {
            if matches!(
                received.recv_timeout(Duration::from_secs(5)).unwrap(),
                DriverEvent::TurnFinished { success: true, .. }
            ) {
                break;
            }
        }
    }
    drop(driver);
    loop {
        if matches!(
            received.recv_timeout(Duration::from_secs(5)).unwrap(),
            DriverEvent::ProcessExited
        ) {
            break;
        }
    }
    let requests = std::fs::read_to_string(directory.join("requests.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(requests[0], initialize_request(false, false));
    assert_eq!(requests[1].pointer("/request/settings"), Some(&json!({})));
    for (pair, effort) in requests[2..]
        .chunks_exact(2)
        .zip([Some("ultracode"), Some("high"), None])
    {
        assert_eq!(
            pair[0].pointer("/request/settings"),
            Some(&effort_settings(effort))
        );
        assert_eq!(pair[1].pointer("/origin/kind"), Some(&json!("human")));
        Uuid::parse_str(pair[1]["uuid"].as_str().unwrap()).unwrap();
    }
    assert_eq!(requests.len(), 8);
    assert!(
        std::fs::read_to_string(directory.join("arguments.txt"))
            .unwrap()
            .lines()
            .any(|line| line == "--forward-subagent-text")
    );
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn null_matched_ask_rule_auto_approves_and_permission_replies_keep_updated_input() {
    let (events, received) = test_event_channel();
    let (commands, requests) = unbounded();
    let state = ClaudeStreamState::default();
    request_permission(
        &json!({
            "request_id": "auto-ok",
            "request": {
                "tool_name": "Bash",
                "input": {"command": "ls"},
                "matched_ask_rule": null
            }
        }),
        &events,
        &commands,
        PermissionPolicy::AutoApprove,
        &state,
    );
    assert!(received.is_empty());
    assert!(matches!(
        requests.try_recv(),
        Ok(CommandMessage::Respond { ref request_id, ref option_id })
            if request_id == "auto-ok" && option_id == "allow"
    ));

    for hint in [
        json!({"matchedAskRule": "Bash(rm *)"}),
        json!({"requiresUserInteraction": true}),
    ] {
        let mut request = json!({
            "tool_name": "Bash",
            "input": {"command": "rm foo"},
            "permission_suggestions": [{"type": "addRules", "destination": "localSettings"}]
        });
        for (k, v) in hint.as_object().unwrap() {
            request[k] = v.clone();
        }
        request_permission(
            &json!({"request_id": "escalated", "request": request}),
            &events,
            &commands,
            PermissionPolicy::AutoApprove,
            &state,
        );
        assert!(matches!(
            received.recv().unwrap(),
            DriverEvent::Permission { .. }
        ));
        let pending = state.pending_permissions.lock();
        assert_eq!(
            pending["escalated"]["allow_session"]["updatedInput"],
            json!({"command": "rm foo"})
        );
        assert_eq!(
            pending["escalated"]["always_allow"]["updatedInput"],
            json!({"command": "rm foo"})
        );
    }
}

#[test]
fn failed_effort_change_rolls_back_driver_state_so_retry_restarts() {
    let (driver, commands) = disconnected_driver();
    driver.supports_flag_settings.store(true, Ordering::Release);
    assert!(driver.apply_options(options(Some("ultracode"))));
    assert!(matches!(
        commands.try_recv(),
        Ok(CommandMessage::Options(_))
    ));
    assert_eq!(driver.reasoning_effort.lock().as_deref(), Some("ultracode"));

    let (events, received) = test_event_channel();
    let mut state = ClaudeStreamState {
        supports_flag_settings: driver.supports_flag_settings.clone(),
        reasoning_effort: driver.reasoning_effort.clone(),
        applied_effort: Arc::new(Mutex::new(Some("ultracode".into()))),
        pending_effort_requests: Arc::new(Mutex::new(HashMap::from([(
            "raku-effort-1".into(),
            (Some("high".into()), Some("ultracode".into())),
        )]))),
        ..ClaudeStreamState::default()
    };
    handle_message(
        &json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": "raku-effort-1", "error": "unsupported"}
        }),
        "s",
        &events,
        &driver.commands,
        &Mutex::new(false),
        PermissionPolicy::Ask,
        &mut state,
    );
    assert!(matches!(received.recv().unwrap(), DriverEvent::Error(_)));
    assert_eq!(driver.reasoning_effort.lock().as_deref(), Some("high"));
    assert_eq!(state.applied_effort.lock().as_deref(), Some("high"));
    // Requesting the failed effort again must trigger a restart rather than no-oping.
    assert!(!driver.apply_options(options(Some("ultracode"))));
    // Keeping the still-active effort does not require a restart.
    assert!(driver.apply_options(options(Some("high"))));
}

#[test]
fn subagent_user_messages_and_empty_envelopes_do_not_leak_or_upsert_tasks() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(true);
    for message in [
        json!({
            "type": "user",
            "uuid": "sub-prompt",
            "agent_id": "agent-1",
            "message": {"content": [{"type": "text", "text": "Subagent prompt should not leak"}]}
        }),
        json!({
            "type": "user",
            "uuid": "sub-tool-res",
            "agent_id": "agent-1",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}
        }),
        json!({
            "type": "assistant",
            "uuid": "sub-empty",
            "agent_id": "agent-1",
            "message": {"content": []}
        }),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    assert!(received.is_empty());
    assert!(!state.background_task_kinds.contains_key("agent-1"));
}

#[test]
fn task_run_ids_compare_numerically_and_advance_opaque_uuids_on_task_started() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    // Numeric unpadded ids: "10" must beat "9".
    for message in [
        json!({"type":"system","subtype":"task_started","task_id":"num","run_id":"9","task_type":"local_agent","is_backgrounded":true}),
        json!({"type":"system","subtype":"task_started","task_id":"num","run_id":"10","task_type":"local_agent","is_backgrounded":true}),
        json!({"type":"system","subtype":"task_notification","task_id":"num","run_id":"9","status":"stopped"}),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    assert_eq!(state.task_runs.get("num").map(String::as_str), Some("10"));
    assert!(state.live_tasks.contains("num"));

    // Opaque non-monotonic UUIDs: task_started advances from "zzz" to "aaa",
    // and late notifications from "zzz" are rejected.
    for message in [
        json!({"type":"system","subtype":"task_started","task_id":"opaq","run_id":"zzz","task_type":"local_agent","is_backgrounded":true}),
        json!({"type":"system","subtype":"task_started","task_id":"opaq","run_id":"aaa","task_type":"local_agent","is_backgrounded":true}),
        json!({"type":"system","subtype":"task_notification","task_id":"opaq","run_id":"zzz","status":"stopped"}),
    ] {
        handle_message(
            &message,
            "s",
            &events,
            &commands,
            &turn,
            PermissionPolicy::Ask,
            &mut state,
        );
    }
    assert_eq!(state.task_runs.get("opaq").map(String::as_str), Some("aaa"));
    assert!(state.live_tasks.contains("opaq"));
    assert!(!received.is_empty());
}

#[test]
fn system_init_preserves_aliases_from_initialize() {
    let (events, received) = test_event_channel();
    let (commands, _) = unbounded();
    let mut state = ClaudeStreamState::default();
    let turn = Mutex::new(false);
    handle_message(
        &json!({
            "type":"control_response",
            "response":{
                "request_id":INITIALIZE_REQUEST_ID,
                "subtype":"success",
                "response":{
                    "claude_code_version":"2.1.340",
                    "commands":[{"name":"review","description":"Review code","aliases":["audit"]}]
                }
            }
        }),
        "s",
        &events,
        &commands,
        &turn,
        PermissionPolicy::Ask,
        &mut state,
    );
    handle_message(
        &json!({"type":"system","subtype":"init","slash_commands":["/review","extra"]}),
        "s",
        &events,
        &commands,
        &turn,
        PermissionPolicy::Ask,
        &mut state,
    );
    let catalogs = received
        .try_iter()
        .filter_map(|event| match event {
            DriverEvent::AvailableCommands(commands) => Some(commands),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(catalogs.len(), 2);
    let names = catalogs[1]
        .iter()
        .map(|command| command.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["review", "audit", "extra"]);
    assert_eq!(catalogs[1][1].description, "Review code");
}
