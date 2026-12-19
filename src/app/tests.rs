use super::composer::{
    ComposerSubmitAction, composer_submit_action, dropped_file_mention, merged_submission,
    next_picker_highlight, visible_branch_entries,
};
use super::runtime::{merge_remote_session_catalog, session_has_active_provider_turn};
use super::settings::visible_settings_pages;
use super::{
    ESCAPE_STOP_CONFIRMATION_TIMEOUT, EscapeStopConfirmation, EscapeStopPress, EscapeStopTarget,
    MarkdownMetrics, NAVIGATION_RAIL_TICK_HEIGHT, NAVIGATION_RAIL_TURN_HEIGHT, PendingUserInput,
    SessionNavigation, StreamDeltaKind, TranscriptLayoutSignature, TranscriptRowEstimateInputs,
    TranscriptRowHeightCache, TranscriptRowHeightKey, TranscriptRowKind::*,
    active_navigation_turn_index, append_text_delta_to_session, assistant_response_footer,
    assistant_response_footer_index, assistant_response_footer_time, compact_driver_error,
    disclosure_leading_space, estimate_markdown_height, estimate_row_height_with,
    failed_latest_turn_opening, fitted_file_tree_width, fitted_panel_widths,
    folded_transcript_row_kinds, folded_transcript_rows, format_worked_duration,
    format_working_elapsed, maintain_transcript_anchor, message_opens_turn,
    message_starts_followup_turn, navigation_preview_snippet, navigation_rail_fade_visibility,
    navigation_rail_height, navigation_rail_scale, paused_toast_duration, pop_stream_batch,
    push_transcript_activity, response_footer_message_index, response_row_turn_id,
    session_accepts_turn_output, session_is_reapable, should_refresh_branch_after_activity,
    should_show_navigation_rail, should_show_scroll_to_bottom, task_id_from_notification_tag,
    task_notification_tag, transcript_anchor_end_space, transcript_navigation_turns,
    transcript_rests_at_tail, transcript_row_kinds, transcript_row_splice,
    transcript_rows_fingerprint, widened_panel_width_for_file_editor,
    widened_panel_width_for_review,
};
use crate::git_branch::BranchEntry;
use crate::model::{
    ActivityItem, ActivityKind, AgentSession, Checkpoint, CheckpointFile, CheckpointStatus,
    DriverEvent, Message, MessageRole, ProviderKind, ReasoningBlock, RuntimeEventCursor,
    SessionStatus, TranscriptBlock, TurnStatus, UserInputDelivery, UserInputOption,
    UserInputQuestion,
};

#[test]
fn user_input_optional_mcp_fields_can_be_skipped_without_relaxing_other_questions() {
    let mut question = UserInputQuestion {
        id: "notes".into(),
        header: "MCP".into(),
        question: "Additional notes".into(),
        options: Vec::new(),
        multi_select: false,
        fixed_options: false,
        placeholder: None,
        prefill: None,
        prefilled_selections: Vec::new(),
        external_url: None,
        optional: true,
        secret: false,
    };
    let pending = PendingUserInput::new(
        "form".into(),
        vec![question.clone()],
        UserInputDelivery::CancellableRequest,
    );
    assert!(pending.can_advance());
    assert!(pending.answers()[0].answers.is_empty());
    question.optional = false;
    let pending = PendingUserInput::new("form".into(), vec![question], UserInputDelivery::Request);
    assert!(!pending.can_advance());
}

#[test]
fn prefilled_selections_seed_fixed_options_instead_of_custom_answers() {
    let questions = vec![
        UserInputQuestion {
            id: "enabled".into(),
            header: "MCP".into(),
            question: "Enable?".into(),
            options: vec![
                UserInputOption {
                    label: "true".into(),
                    description: None,
                },
                UserInputOption {
                    label: "false".into(),
                    description: None,
                },
            ],
            multi_select: false,
            fixed_options: true,
            placeholder: None,
            prefill: None,
            prefilled_selections: vec!["true".into()],
            external_url: None,
            optional: true,
            secret: false,
        },
        UserInputQuestion {
            id: "tags".into(),
            header: "MCP".into(),
            question: "Tags".into(),
            options: vec![
                UserInputOption {
                    label: "a".into(),
                    description: None,
                },
                UserInputOption {
                    label: "b".into(),
                    description: None,
                },
            ],
            multi_select: true,
            fixed_options: true,
            placeholder: None,
            prefill: None,
            prefilled_selections: vec!["a".into(), "b".into()],
            external_url: None,
            optional: false,
            secret: false,
        },
    ];
    let pending = PendingUserInput::new(
        "form".into(),
        questions,
        UserInputDelivery::CancellableRequest,
    );
    assert!(pending.custom_answers.is_empty());
    assert_eq!(pending.selections["enabled"], vec!["true"]);
    assert_eq!(pending.selections["tags"], vec!["a", "b"]);
    assert!(pending.can_advance());
    let answers = pending.answers();
    assert_eq!(answers[0].answers, vec!["true"]);
    assert_eq!(answers[1].answers, vec!["a", "b"]);
}

#[test]
fn structured_user_input_preserves_question_order_and_custom_answer_precedence() {
    let questions = vec![
        UserInputQuestion {
            id: "environment".into(),
            header: "Environment".into(),
            question: "Where should this deploy?".into(),
            options: vec![UserInputOption {
                label: "Preview".into(),
                description: None,
            }],
            multi_select: false,
            fixed_options: false,
            placeholder: None,
            prefill: None,
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: false,
            secret: false,
        },
        UserInputQuestion {
            id: "notes".into(),
            header: "Notes".into(),
            question: "Anything else?".into(),
            options: Vec::new(),
            multi_select: false,
            fixed_options: false,
            placeholder: None,
            prefill: None,
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: false,
            secret: false,
        },
    ];
    let mut pending =
        PendingUserInput::new("request-1".into(), questions, UserInputDelivery::Request);
    pending
        .selections
        .insert("environment".into(), vec!["Preview".into()]);
    pending
        .selections
        .insert("notes".into(), vec!["stale choice".into()]);
    pending
        .custom_answers
        .insert("notes".into(), "Use the EU region".into());

    let answers = pending.answers();
    assert_eq!(answers[0].question_id, "environment");
    assert_eq!(answers[0].answers, ["Preview"]);
    assert_eq!(answers[1].question_id, "notes");
    assert_eq!(answers[1].answers, ["Use the EU region"]);
    assert_eq!(
        pending.answer_message(),
        "Where should this deploy?\nPreview\n\nAnything else?\nUse the EU region"
    );

    let single = PendingUserInput {
        questions: pending.questions[..1].to_vec(),
        ..pending
    };
    assert_eq!(single.answer_message(), "Preview");
}

#[test]
fn a_free_text_question_seeds_its_answer_field() {
    let question =
        |id: &str, options, placeholder: Option<&str>, prefill: Option<&str>| UserInputQuestion {
            id: id.into(),
            header: "Pi".into(),
            question: "Edit the message".into(),
            options,
            multi_select: false,
            fixed_options: false,
            placeholder: placeholder.map(Into::into),
            prefill: prefill.map(Into::into),
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: false,
            secret: false,
        };
    let mut pending = PendingUserInput::new(
        "request-1".into(),
        vec![
            question("0", Vec::new(), None, Some("  Line 1\nLine 2\n")),
            question("1", Vec::new(), Some("feature/..."), None),
            question(
                "2",
                vec![UserInputOption {
                    label: "Preview".into(),
                    description: None,
                }],
                None,
                None,
            ),
        ],
        UserInputDelivery::CancellableRequest,
    );

    // An editor dialog's text is the answer verbatim until the user changes it.
    let (content, placeholder) = pending.answer_field();
    assert_eq!(content, "  Line 1\nLine 2\n");
    assert_eq!(placeholder, tr!("user_input.text_placeholder"));
    assert_eq!(pending.answers()[0].answers, ["  Line 1\nLine 2\n"]);
    assert!(pending.delivery.is_blocking());
    assert!(pending.delivery.is_dismissible());

    pending.question_index = 1;
    assert_eq!(
        pending.answer_field(),
        (String::new(), "feature/...".into())
    );

    pending.question_index = 2;
    assert_eq!(
        pending.answer_field().1,
        tr!("user_input.other_placeholder").to_string()
    );
}
use gpui::{ListAlignment, ListState, Pixels, px};
use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};
use uuid::Uuid;

fn attach_changed_files(session: &mut AgentSession, files: Vec<CheckpointFile>) {
    let turn = session.turns.last_mut().expect("the test has a turn");
    turn.checkpoint = Some(Checkpoint {
        turn_count: turn.turn_count,
        git_ref: format!("refs/waku/test-turn-{}", turn.turn_count),
        status: CheckpointStatus::Ready,
        files,
        additions: 0,
        deletions: 0,
        created_at: 1,
    });
    turn.checkpoint
        .as_mut()
        .expect("checkpoint was just attached")
        .refresh_totals();
}

#[test]
fn remote_task_catalog_adds_web_tasks_without_replacing_hydrated_detail() {
    let project_id = Uuid::new_v4();
    let mut local = AgentSession::new(project_id, ProviderKind::Codex);
    local.title = "Local title".into();
    local
        .messages
        .push(Message::new(MessageRole::User, "keep this transcript"));
    let local_id = local.id;

    let mut local_projection = local.list_projection();
    local_projection.title = "Renamed elsewhere".into();
    local_projection.status = SessionStatus::Waiting;
    local_projection.updated_at += 10;

    let mut web_task = AgentSession::new(project_id, ProviderKind::Claude).list_projection();
    web_task.title = "Created in Web".into();
    let web_task_id = web_task.id;

    let mut catalog = vec![local];
    let removed =
        merge_remote_session_catalog(&mut catalog, vec![local_projection, web_task], |_| false);

    assert!(removed.is_empty());
    assert_eq!(catalog.len(), 2);
    let merged_local = catalog
        .iter()
        .find(|session| session.id == local_id)
        .unwrap();
    assert_eq!(merged_local.title, "Renamed elsewhere");
    assert_eq!(merged_local.status, SessionStatus::Waiting);
    assert_eq!(merged_local.messages.len(), 1);
    assert_eq!(merged_local.messages[0].content, "keep this transcript");
    assert!(catalog.iter().any(|session| session.id == web_task_id));
}

#[test]
fn remote_task_catalog_keeps_newer_local_automation_and_preparing_status() {
    use crate::model::{
        AutomationAccessMode, AutomationDeliveryMode, AutomationSchedule, SessionAutomation,
    };

    let project_id = Uuid::new_v4();
    let mut local = AgentSession::new(project_id, ProviderKind::Pi);
    local.status = SessionStatus::Connecting;
    local.updated_at = 200;
    let automation = SessionAutomation::new(
        "watch goog".into(),
        AutomationSchedule::EveryMinutes { minutes: 60 },
        AutomationDeliveryMode::OnlyWhenChanged,
        ProviderKind::Pi,
        None,
        None,
        AutomationAccessMode::ReadOnly,
        200,
    );
    local.automation = Some(automation.clone());
    let local_id = local.id;

    let mut stale_remote = local.list_projection();
    stale_remote.status = SessionStatus::Idle;
    stale_remote.updated_at = 100;
    stale_remote.automation = None;

    let mut catalog = vec![local];
    merge_remote_session_catalog(&mut catalog, vec![stale_remote], |id| id == local_id);

    let merged = catalog
        .iter()
        .find(|session| session.id == local_id)
        .unwrap();
    assert_eq!(merged.status, SessionStatus::Connecting);
    assert_eq!(merged.automation, Some(automation));
}

#[test]
fn composer_only_offers_stop_after_submission_preparation() {
    assert_eq!(
        composer_submit_action(SessionStatus::Idle.is_busy(), false),
        ComposerSubmitAction::Send
    );
    assert_eq!(
        composer_submit_action(SessionStatus::Connecting.is_busy(), true),
        ComposerSubmitAction::Preparing
    );
    assert_eq!(
        composer_submit_action(SessionStatus::Connecting.is_busy(), false),
        ComposerSubmitAction::Stop
    );
    assert_eq!(
        composer_submit_action(SessionStatus::Working.is_busy(), false),
        ComposerSubmitAction::Stop
    );
    assert_eq!(
        composer_submit_action(SessionStatus::Failed.is_busy(), false),
        ComposerSubmitAction::Send
    );
}

#[test]
fn connecting_status_does_not_hide_a_started_provider_turn_from_steering() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("inspect the project");
    session.mark_active_turn_provider_started();
    session.status = SessionStatus::Connecting;

    assert!(session_has_active_provider_turn(&session));
}

#[test]
fn foreground_output_recovers_a_missed_provider_turn_start_for_steering() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("inspect the project");
    session.status = SessionStatus::Connecting;

    assert!(!session_has_active_provider_turn(&session));
    assert!(session_accepts_turn_output(&mut session));
    assert_eq!(session.status, SessionStatus::Working);
    assert!(session_has_active_provider_turn(&session));
}

#[test]
fn completed_mutating_activities_refresh_git_status() {
    assert!(should_refresh_branch_after_activity(
        ActivityKind::FileChange,
        true
    ));
    assert!(should_refresh_branch_after_activity(
        ActivityKind::Command,
        true
    ));
    assert!(!should_refresh_branch_after_activity(
        ActivityKind::FileChange,
        false
    ));
    assert!(!should_refresh_branch_after_activity(
        ActivityKind::FileRead,
        true
    ));
}

#[test]
fn escape_stop_requires_a_matching_second_press_and_expires() {
    let target = EscapeStopTarget {
        session_id: Uuid::new_v4(),
        turn_id: Some(Uuid::new_v4()),
        compaction_id: None,
    };
    let other_turn = EscapeStopTarget {
        session_id: target.session_id,
        turn_id: Some(Uuid::new_v4()),
        compaction_id: None,
    };
    let mut confirmation = EscapeStopConfirmation::default();
    let now = Instant::now();

    let first_arm = match confirmation.press(target.clone(), now) {
        EscapeStopPress::Arm(arm) => arm,
        EscapeStopPress::Stop => panic!("the first press must arm Stop"),
    };
    assert!(confirmation.is_armed_for(&target, now + Duration::from_secs(2)));
    assert_eq!(
        confirmation.press(target.clone(), now + Duration::from_secs(2)),
        EscapeStopPress::Stop
    );
    assert!(!confirmation.is_armed_for(&target, now + Duration::from_secs(2)));

    assert_eq!(ESCAPE_STOP_CONFIRMATION_TIMEOUT, Duration::from_secs(3));
    let second_arm = match confirmation.press(target.clone(), now) {
        EscapeStopPress::Arm(arm) => arm,
        EscapeStopPress::Stop => panic!("an unarmed confirmation must arm Stop"),
    };
    assert!(!confirmation.is_armed_for(&target, now + Duration::from_secs(3)));
    let replacement_arm = match confirmation.press(other_turn, now + Duration::from_secs(3)) {
        EscapeStopPress::Arm(arm) => arm,
        EscapeStopPress::Stop => panic!("an expired or different target must arm Stop again"),
    };
    assert!(!confirmation.expire(first_arm));
    assert!(!confirmation.expire(second_arm));
    assert!(confirmation.expire(replacement_arm));
}

#[test]
fn standalone_compaction_offers_stop_and_escape_confirmation_is_scoped_to_the_operation() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Pi);
    session.active_compaction = Some("first".into());
    assert_eq!(session.status, SessionStatus::Idle);
    assert_eq!(
        composer_submit_action(session.is_busy(), false),
        ComposerSubmitAction::Stop
    );
    let now = Instant::now();
    let mut confirmation = EscapeStopConfirmation::default();
    let first = EscapeStopTarget::for_session(&session);
    assert!(matches!(
        confirmation.press(first.clone(), now),
        EscapeStopPress::Arm(_)
    ));
    assert!(confirmation.is_armed_for_session(&session, now));
    session.active_compaction = Some("second".into());
    assert!(!confirmation.is_armed_for_session(&session, now));
    assert!(matches!(
        confirmation.press(EscapeStopTarget::for_session(&session), now),
        EscapeStopPress::Arm(_)
    ));
    assert_eq!(
        confirmation.press(EscapeStopTarget::for_session(&session), now),
        EscapeStopPress::Stop
    );
}

#[test]
fn toast_pause_preserves_time_with_a_readable_minimum() {
    assert_eq!(
        paused_toast_duration(Duration::from_secs(10), Duration::from_secs(3)),
        Duration::from_secs(7)
    );
    assert_eq!(
        paused_toast_duration(Duration::from_secs(1), Duration::from_secs(5)),
        Duration::from_millis(800)
    );
}

#[test]
fn dropped_files_mention_project_relative_paths() {
    let root = std::path::Path::new("/work/repo");
    assert_eq!(
        dropped_file_mention(
            Some(root),
            std::path::Path::new("/work/repo/src/main.rs"),
            false
        ),
        "src/main.rs"
    );
    assert_eq!(
        dropped_file_mention(Some(root), std::path::Path::new("/tmp/shot.png"), false),
        "/tmp/shot.png"
    );
    assert_eq!(
        dropped_file_mention(Some(root), std::path::Path::new("/work/repo/src"), true),
        "src/"
    );
    // The project root itself relativizes to nothing; keep it absolute.
    assert_eq!(
        dropped_file_mention(Some(root), std::path::Path::new("/work/repo"), true),
        "/work/repo/"
    );
    assert_eq!(
        dropped_file_mention(None, std::path::Path::new("/tmp/no project.png"), false),
        "/tmp/no project.png"
    );
}

#[test]
fn submissions_append_attachment_mentions_after_the_prompt() {
    let mentions = vec!["src/a.rs".to_owned(), "shot.png".to_owned()];
    assert_eq!(
        merged_submission("fix this", &mentions).as_deref(),
        Some("fix this @src/a.rs @shot.png")
    );
    // Attachments alone are a valid submission; blank text contributes
    // nothing but whitespace-trimming.
    assert_eq!(
        merged_submission("  ", &mentions).as_deref(),
        Some("@src/a.rs @shot.png")
    );
    assert_eq!(merged_submission(" plain ", &[]).as_deref(), Some("plain"));
    assert_eq!(merged_submission("   ", &[]), None);
}

#[test]
fn submission_tokens_follow_visible_text_through_queueing_and_hidden_context() {
    use crate::composer_complete::{PromptToken, PromptTokenKind};
    let tokens = vec![PromptToken {
        start: 0,
        end: 7,
        kind: PromptTokenKind::Skill,
        name: "deploy".into(),
    }];
    let submission = super::ComposerSubmission {
        prompt: "@deploy @deploy".into(),
        display_content: Some("@deploy".into()),
        attachments: Vec::new(),
        tokens: tokens.clone(),
        reply_to: None,
    };
    assert_eq!(
        submission.transport_tokens(),
        tokens,
        "attachment mentions cannot capture a visible token"
    );
    let restored = super::ComposerSubmission::from_queued_message(submission.into_queued_message());
    assert_eq!(restored.tokens, tokens);
    let contextual = super::ComposerSubmission {
        prompt: "context\n@deploy".into(),
        ..restored
    };
    assert_eq!(contextual.transport_tokens()[0].range(), 8..15);
}

#[test]
fn branch_picker_pins_selection_and_filters_by_name() {
    let branches = vec![
        BranchEntry {
            name: "topic/zebra".into(),
            checked_out_elsewhere: false,
        },
        BranchEntry {
            name: "main".into(),
            checked_out_elsewhere: false,
        },
        BranchEntry {
            name: "topic/apple".into(),
            checked_out_elsewhere: true,
        },
    ];
    assert_eq!(
        visible_branch_entries(&branches, "main", "")
            .iter()
            .map(|branch| branch.name.as_str())
            .collect::<Vec<_>>(),
        vec!["main", "topic/apple", "topic/zebra"]
    );
    assert_eq!(
        visible_branch_entries(&branches, "main", "TOPIC APPLE")
            .iter()
            .map(|branch| branch.name.as_str())
            .collect::<Vec<_>>(),
        vec!["topic/apple"]
    );
}

#[test]
fn driver_errors_are_bounded_before_rendering() {
    let error = (0..20)
        .map(|line| format!("provider diagnostic line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let compact = compact_driver_error(&error);

    assert_eq!(compact.lines().count(), 7);
    assert!(compact.ends_with('…'));
    assert!(!compact.contains("provider diagnostic line 6"));

    let long = compact_driver_error(&"x".repeat(2_000));
    assert_eq!(long.chars().count(), 800);
    assert!(long.ends_with('…'));
}

#[test]
fn session_navigation_tracks_back_forward_and_new_branches() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let third = Uuid::new_v4();
    let branch = Uuid::new_v4();
    let mut navigation = SessionNavigation::default();

    navigation.visit(Some(first), second);
    navigation.visit(Some(second), third);
    assert_eq!(navigation.go_back(third), Some(second));
    assert_eq!(navigation.go_back(second), Some(first));
    assert_eq!(navigation.go_forward(first), Some(second));

    navigation.visit(Some(second), branch);
    assert_eq!(navigation.go_forward(branch), None);
    assert_eq!(navigation.go_back(branch), Some(second));
}

#[test]
fn session_navigation_prunes_deleted_tasks() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let third = Uuid::new_v4();
    let mut navigation = SessionNavigation::default();

    navigation.visit(Some(first), second);
    navigation.visit(Some(second), third);
    assert_eq!(navigation.go_back(third), Some(second));

    navigation.remove(first);
    navigation.remove(third);
    assert_eq!(navigation.go_back(second), None);
    assert_eq!(navigation.go_forward(second), None);
}

#[test]
fn task_notification_tags_route_to_the_corresponding_task() {
    let session_id = Uuid::new_v4();
    let tag = task_notification_tag(session_id);

    assert_eq!(task_id_from_notification_tag(&tag), Some(session_id));
    assert_eq!(task_id_from_notification_tag("raku-task:not-a-uuid"), None);
    assert_eq!(task_id_from_notification_tag(&session_id.to_string()), None);
}

#[test]
fn conversation_navigation_rail_visibility_uses_all_three_gates() {
    assert!(should_show_navigation_rail(true, 2, 872.0));
    assert!(!should_show_navigation_rail(false, 2, 872.0));
    assert!(!should_show_navigation_rail(true, 1, 872.0));
    assert!(!should_show_navigation_rail(true, 2, 871.0));
}

#[test]
fn conversation_navigation_rail_height_caps_at_eighty_percent() {
    assert_eq!(navigation_rail_height(10, 600.0), 120.0);
    // Every turn keeps its full 12px scroll position; only the viewport is
    // capped, so the remaining turns are reached by scrolling the rail.
    assert_eq!(navigation_rail_height(100, 600.0), 480.0);
    assert!(navigation_rail_height(100, 600.0) <= 600.0 * 0.80);
    assert_eq!(
        NAVIGATION_RAIL_TURN_HEIGHT - NAVIGATION_RAIL_TICK_HEIGHT,
        10.0
    );
}

#[test]
fn conversation_navigation_rail_fades_point_toward_hidden_turns() {
    assert_eq!(
        navigation_rail_fade_visibility(px(0.0), px(120.0)),
        (false, true)
    );
    assert_eq!(
        navigation_rail_fade_visibility(px(-40.0), px(120.0)),
        (true, true)
    );
    assert_eq!(
        navigation_rail_fade_visibility(px(-120.0), px(120.0)),
        (true, false)
    );
    assert_eq!(
        navigation_rail_fade_visibility(px(0.0), px(0.0)),
        (false, false)
    );
}

#[test]
fn conversation_navigation_tick_scale_follows_hover_falloff() {
    assert_eq!(navigation_rail_scale(0, None), 0.25);
    assert_eq!(navigation_rail_scale(4, Some(4)), 1.0);
    assert_eq!(navigation_rail_scale(3, Some(4)), 0.68);
    assert_eq!(navigation_rail_scale(2, Some(4)), 0.44);
    assert_eq!(navigation_rail_scale(1, Some(4)), 0.25);
}

#[test]
fn conversation_navigation_active_turn_follows_the_scroll_top_and_tail() {
    let turn_rows = [0, 4, 9];
    assert_eq!(active_navigation_turn_index(&turn_rows, 0, false), Some(0));
    assert_eq!(active_navigation_turn_index(&turn_rows, 3, false), Some(0));
    assert_eq!(active_navigation_turn_index(&turn_rows, 4, false), Some(1));
    assert_eq!(active_navigation_turn_index(&turn_rows, 8, false), Some(1));
    assert_eq!(active_navigation_turn_index(&turn_rows, 4, true), Some(2));
    assert_eq!(active_navigation_turn_index(&[], 0, false), None);
}

#[test]
fn conversation_navigation_preview_uses_each_prompt_and_latest_response() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    session.begin_turn("  First\n\nprompt  ");
    session.push_message(MessageRole::Assistant, "Interim update");
    session.push_message(MessageRole::Assistant, "Final answer");
    session.finish_active_turn(TurnStatus::Completed);
    session.begin_turn("Second prompt");
    let rows = [Message(0), Message(1), Message(2), Message(3)];

    let turns = transcript_navigation_turns(&session, &rows);
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].message_index, 0);
    assert_eq!(turns[0].row_index, 0);
    assert_eq!(turns[0].prompt, "First prompt");
    assert_eq!(turns[0].response, "Final answer");
    assert_eq!(turns[1].row_index, 3);
    assert!(turns[1].response.is_empty());
    assert_eq!(
        navigation_preview_snippet("one   two\nthree", 20),
        "one two three"
    );
}

#[test]
fn conversation_navigation_preview_does_not_change_during_a_running_turn() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    let session_id = session.id;
    session.begin_turn("Streaming prompt");
    append_text_delta_to_session(
        std::slice::from_mut(&mut session),
        session_id,
        false,
        "Partial".to_owned(),
    );
    let rows = [Message(0), Message(1)];
    let before = transcript_navigation_turns(&session, &rows);

    append_text_delta_to_session(
        std::slice::from_mut(&mut session),
        session_id,
        true,
        " response".to_owned(),
    );
    let during = transcript_navigation_turns(&session, &rows);

    assert_eq!(before, during);
    assert_eq!(during[0].response, "");

    session.finish_active_turn(TurnStatus::Completed);
    let completed = transcript_navigation_turns(&session, &rows);
    assert_eq!(completed[0].response, "Partial response");
}

#[test]
fn separator_only_text_between_tool_calls_does_not_create_a_message() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
    let session_id = session.id;
    session.begin_turn("Prompt");
    append_text_delta_to_session(
        std::slice::from_mut(&mut session),
        session_id,
        false,
        "\n\n".to_owned(),
    );
    assert_eq!(session.messages.len(), 1, "only the user prompt");

    // A real text block may follow the separator directly.
    append_text_delta_to_session(
        std::slice::from_mut(&mut session),
        session_id,
        false,
        "Answer".to_owned(),
    );
    assert_eq!(session.messages.len(), 2);
    assert_eq!(session.messages[1].content, "Answer");

    // Whitespace that continues an open message is still part of it.
    append_text_delta_to_session(
        std::slice::from_mut(&mut session),
        session_id,
        true,
        "\n\n".to_owned(),
    );
    assert_eq!(session.messages.len(), 2);
    assert_eq!(session.messages[1].content, "Answer\n\n");
}

#[test]
fn panel_widths_preserve_main_content_when_the_window_narrows() {
    let (sidebar, right_panel) = fitted_panel_widths(980.0, true, true, 420.0, 720.0);

    assert_eq!(sidebar, 340.0);
    assert_eq!(right_panel, 280.0);
    assert_eq!(980.0 - sidebar - right_panel, 360.0);
}

#[test]
fn hidden_panels_do_not_consume_layout_width() {
    let (sidebar, right_panel) = fitted_panel_widths(980.0, false, true, 420.0, 720.0);

    assert_eq!(sidebar, 0.0);
    assert_eq!(right_panel, 620.0);
}

#[test]
fn file_tree_width_preserves_a_usable_editor() {
    assert_eq!(fitted_file_tree_width(460.0, 184.0), 184.0);
    assert_eq!(fitted_file_tree_width(460.0, 400.0), 320.0);
    assert_eq!(fitted_file_tree_width(280.0, 184.0), 140.0);
    assert_eq!(fitted_file_tree_width(280.0, f32::NAN), 140.0);
}

#[test]
fn first_file_editor_opening_reserves_500_pixels() {
    assert_eq!(widened_panel_width_for_file_editor(460.0, 184.0), 684.0);
    assert_eq!(widened_panel_width_for_file_editor(720.0, 184.0), 720.0);
    assert_eq!(widened_panel_width_for_file_editor(460.0, 360.0), 860.0);
}

#[test]
fn first_review_opening_reserves_diff_and_tree_space() {
    assert_eq!(widened_panel_width_for_review(460.0), 820.0);
    assert_eq!(widened_panel_width_for_review(920.0), 920.0);
}

#[test]
fn anchor_end_space_keeps_a_short_new_turn_at_the_viewport_top() {
    assert_eq!(
        transcript_anchor_end_space(gpui::px(700.0), gpui::px(180.0)),
        gpui::px(520.0)
    );
    assert_eq!(
        transcript_anchor_end_space(gpui::px(700.0), gpui::px(900.0)),
        gpui::px(0.0)
    );
}

#[test]
fn scroll_to_bottom_only_appears_while_the_tail_is_below_the_viewport() {
    let viewport_bottom = px(700.0);

    assert_eq!(
        should_show_scroll_to_bottom(false, false, true, viewport_bottom, None, Pixels::ZERO),
        Some(false)
    );
    assert_eq!(
        should_show_scroll_to_bottom(
            true,
            true,
            true,
            viewport_bottom,
            Some(px(900.0)),
            Pixels::ZERO,
        ),
        Some(false)
    );
    // Disclosure pinning keeps `is_scrolled` true and a splice can leave the
    // tail temporarily unmeasured, but a collapsed transcript that fits the
    // viewport has nowhere to scroll back to.
    assert_eq!(
        should_show_scroll_to_bottom(true, false, false, viewport_bottom, None, Pixels::ZERO),
        Some(false)
    );
    assert_eq!(
        should_show_scroll_to_bottom(
            true,
            false,
            true,
            viewport_bottom,
            Some(px(701.0)),
            Pixels::ZERO,
        ),
        Some(true)
    );
    assert_eq!(
        should_show_scroll_to_bottom(
            true,
            false,
            true,
            viewport_bottom,
            Some(px(500.0)),
            px(200.0),
        ),
        Some(false)
    );
    // A stream commit remeasures the tail rows, so the frame after each one has
    // no bounds to read. Answering "show" there strobes the button against the
    // measured frames between commits; the caller holds its last answer instead.
    assert_eq!(
        should_show_scroll_to_bottom(true, false, true, viewport_bottom, None, Pixels::ZERO),
        None
    );
}

#[test]
fn scrolling_back_onto_the_tail_is_told_apart_from_an_unmeasured_tail() {
    let viewport_bottom = px(700.0);

    // Landed on the tail: the reply's last row ends at the viewport bottom,
    // with or without the anchor's reserved end space below it.
    assert_eq!(
        transcript_rests_at_tail(viewport_bottom, Some(px(700.0)), Pixels::ZERO),
        Some(true)
    );
    assert_eq!(
        transcript_rests_at_tail(viewport_bottom, Some(px(500.0)), px(200.0)),
        Some(true)
    );
    // Stopped short of it, so the stream must not reclaim the view.
    assert_eq!(
        transcript_rests_at_tail(viewport_bottom, Some(px(701.0)), Pixels::ZERO),
        Some(false)
    );
    // Unmeasured this frame: unknown, not "stopped short" — concluding the
    // latter would drop the re-engage whenever a scroll settles on a commit.
    assert_eq!(
        transcript_rests_at_tail(viewport_bottom, None, Pixels::ZERO),
        None
    );
}

#[test]
fn pending_expansion_reasserts_the_user_message_anchor() {
    let rows = gpui::ListState::new(3, gpui::ListAlignment::Bottom, gpui::px(0.0));
    rows.scroll_to(gpui::ListOffset {
        item_ix: 0,
        offset_in_item: gpui::px(42.0),
    });

    assert!(maintain_transcript_anchor(&rows, 0, true, gpui::px(320.0),));
    let anchored = rows.logical_scroll_top();
    assert_eq!(anchored.item_ix, 0);
    assert_eq!(anchored.offset_in_item, gpui::Pixels::ZERO);
    assert!(!maintain_transcript_anchor(
        &rows,
        0,
        true,
        gpui::Pixels::ZERO,
    ));
}

#[test]
fn settling_an_anchored_turn_splices_without_resetting_its_prompt() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("hi");
    session.push_message(MessageRole::Assistant, "Hello.");
    session.finish_active_turn(TurnStatus::Completed);

    let turn_id = session.begin_turn("give me a quick overview");
    session.status = SessionStatus::Working;
    session.transcript_blocks.push(TranscriptBlock {
        after_message: session.messages.len(),
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Inspecting the project".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "Here is the overview.");

    let running = folded_transcript_row_kinds(&session, &HashSet::new());
    let anchor_row = running
        .iter()
        .position(|kind| *kind == Message(2))
        .expect("the second prompt is visible");
    let rows = ListState::new(running.len(), ListAlignment::Top, px(2048.0));
    rows.scroll_to(gpui::ListOffset {
        item_ix: anchor_row,
        offset_in_item: Pixels::ZERO,
    });

    session.status = SessionStatus::Idle;
    session.finish_active_turn(TurnStatus::Completed);
    let settled = folded_transcript_row_kinds(&session, &HashSet::new());
    let (range, new_count) = transcript_row_splice(&running, &settled)
        .expect("settlement folds the live work and removes its working row");

    assert!(
        range.start > anchor_row,
        "only rows after the anchored prompt should be folded"
    );
    rows.splice(range, new_count);
    assert_eq!(rows.item_count(), settled.len());
    let retained_anchor = rows.logical_scroll_top();
    assert_eq!(
        retained_anchor.item_ix, anchor_row,
        "an exact settlement splice must retain the sent-row anchor"
    );
    assert_eq!(retained_anchor.offset_in_item, Pixels::ZERO);
}

#[test]
fn only_later_user_messages_start_followup_turns() {
    let messages = vec![
        Message::new(MessageRole::User, "first"),
        Message::new(MessageRole::Assistant, "answer"),
        Message::new(MessageRole::User, "follow-up"),
        Message::new(MessageRole::Assistant, "answer"),
    ];
    assert!(!message_starts_followup_turn(&messages, 0));
    assert!(!message_starts_followup_turn(&messages, 1));
    assert!(message_starts_followup_turn(&messages, 2));
    assert!(!message_starts_followup_turn(&messages, 3));
}

#[test]
fn only_the_turn_opening_prompt_is_a_rewind_boundary() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("first prompt");
    session.push_message(MessageRole::Assistant, "working on it");
    // A steer the provider folded into the live turn.
    session.push_user_message_with_presentation("actually, also this", None, Vec::new());
    session.push_message(MessageRole::Assistant, "answer");
    session.finish_active_turn(TurnStatus::Interrupted);
    session.begin_turn("second prompt");

    assert!(message_opens_turn(&session.messages, 0));
    assert!(!message_opens_turn(&session.messages, 1));
    assert!(
        !message_opens_turn(&session.messages, 2),
        "a steer shares the turn's checkpoint, so it cannot be rewound to on its own"
    );
    assert!(!message_opens_turn(&session.messages, 3));
    assert!(message_opens_turn(&session.messages, 4));
}

#[test]
fn only_a_failed_latest_turn_retries_from_its_opening_prompt() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
    session.begin_turn("first prompt");
    session.push_error_message("Claude could not complete this turn", None);
    session.finish_active_turn(TurnStatus::Failed);
    session.begin_turn("second prompt");
    session.push_message(MessageRole::Assistant, "working on it");
    session.push_user_message_with_presentation("also this", None, Vec::new());
    session.push_message(
        MessageRole::Assistant,
        "Failed to authenticate: OAuth token revoked.",
    );

    assert_eq!(
        failed_latest_turn_opening(&session, 5),
        None,
        "a running turn has nothing to retry yet"
    );

    session.finish_active_turn(TurnStatus::Failed);
    assert_eq!(
        failed_latest_turn_opening(&session, 5),
        Some(2),
        "a retry resubmits the turn's opening prompt, not the steer"
    );
    assert_eq!(failed_latest_turn_opening(&session, 3), Some(2));
    assert_eq!(
        failed_latest_turn_opening(&session, 1),
        None,
        "retrying an earlier turn would discard the turns after it"
    );

    session.begin_turn("third prompt");
    session.push_message(MessageRole::Assistant, "done");
    session.finish_active_turn(TurnStatus::Completed);
    assert_eq!(failed_latest_turn_opening(&session, 7), None);
    session.begin_turn("fourth prompt");
    session.finish_active_turn(TurnStatus::Interrupted);
    assert_eq!(
        failed_latest_turn_opening(&session, 8),
        None,
        "a turn the user stopped is not a failure"
    );
}

#[test]
fn message_edit_is_available_without_a_git_repository() {
    let checkpoint = Checkpoint {
        turn_count: 1,
        git_ref: String::new(),
        status: CheckpointStatus::Unavailable,
        files: Vec::new(),
        additions: 0,
        deletions: 0,
        created_at: 0,
    };
    assert_eq!(
        super::MessageEditWorkspace::for_checkpoint(Some(&checkpoint), false),
        Some(super::MessageEditWorkspace::KeepFiles),
    );
}

#[test]
fn message_edit_does_not_bypass_a_missing_or_failed_git_checkpoint() {
    assert_eq!(
        super::MessageEditWorkspace::for_checkpoint(None, false),
        None
    );
    for status in [CheckpointStatus::Ready, CheckpointStatus::Error] {
        let checkpoint = Checkpoint {
            turn_count: 1,
            git_ref: String::new(),
            status,
            files: Vec::new(),
            additions: 0,
            deletions: 0,
            created_at: 0,
        };
        assert_eq!(
            super::MessageEditWorkspace::for_checkpoint(Some(&checkpoint), false),
            None,
        );
        assert_eq!(
            super::MessageEditWorkspace::for_checkpoint(Some(&checkpoint), true),
            Some(super::MessageEditWorkspace::RestoreCheckpoint),
        );
    }
}

#[test]
fn stream_batches_commit_full_adjacent_text_and_preserve_event_order() {
    let runtime_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let mut events = VecDeque::from([
        DriverEvent::TextDelta("first ".into()),
        DriverEvent::RuntimeEventCursorAdvanced(RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 1,
        }),
        DriverEvent::TextDelta("line\nsecond line".into()),
        DriverEvent::RuntimeEventCursorAdvanced(RuntimeEventCursor {
            runtime_id,
            epoch,
            sequence: 2,
        }),
        DriverEvent::Activity {
            id: None,
            kind: ActivityKind::Tool,
            title: "Tool".into(),
            detail: None,
            complete: true,
        },
        DriverEvent::TextDelta("after tool".into()),
    ]);

    assert!(matches!(
        pop_stream_batch(&mut events, StreamDeltaKind::Text),
        Some(DriverEvent::TextDelta(text)) if text == "first line\nsecond line"
    ));
    assert!(matches!(
        events.pop_front(),
        Some(DriverEvent::RuntimeEventCursorAdvanced(cursor)) if cursor.sequence == 2
    ));
    assert!(matches!(events.front(), Some(DriverEvent::Activity { .. })));
    assert!(matches!(
        events.get(1),
        Some(DriverEvent::TextDelta(text)) if text == "after tool"
    ));
}

#[test]
fn reasoning_batches_preserve_block_ids_and_lifecycle_boundaries() {
    let delta = |id: &str, text: &str| DriverEvent::ReasoningBlockDelta {
        id: id.into(),
        delta: text.into(),
    };
    let mut events = VecDeque::from([
        delta("one", "**Checking "),
        delta("one", "settings**"),
        delta("two", "**Initializing daemon**"),
        DriverEvent::ReasoningCompleted {
            id: "two".into(),
            timestamp_ms: 8000,
            content: None,
        },
        delta("two", "late"),
    ]);
    assert!(
        matches!(pop_stream_batch(&mut events, StreamDeltaKind::ReasoningBlock),
        Some(DriverEvent::ReasoningBlockDelta { id, delta }) if id == "one" && delta == "**Checking settings**")
    );
    assert!(
        matches!(pop_stream_batch(&mut events, StreamDeltaKind::ReasoningBlock),
        Some(DriverEvent::ReasoningBlockDelta { id, delta }) if id == "two" && delta == "**Initializing daemon**")
    );
    assert!(matches!(
        events.front(),
        Some(DriverEvent::ReasoningCompleted { .. })
    ));
    assert_eq!(events.len(), 2);
}

#[test]
fn stream_parts_keep_targeting_the_running_session_after_selection_changes() {
    let project_id = uuid::Uuid::new_v4();
    let mut running = AgentSession::new(project_id, ProviderKind::Codex);
    running.begin_turn("background task");
    running.status = SessionStatus::Working;
    let running_id = running.id;
    let visible = AgentSession::new(project_id, ProviderKind::Claude);
    let visible_id = visible.id;
    let mut sessions = vec![running, visible];

    append_text_delta_to_session(&mut sessions, running_id, false, "first".into());
    // Navigation changes only which task is rendered. The runtime keeps
    // emitting with its own task ID while another task is visible.
    let selected_session = visible_id;
    append_text_delta_to_session(&mut sessions, running_id, true, " second".into());

    assert_eq!(selected_session, visible_id);
    assert_eq!(sessions[0].messages[1].content, "first second");
    assert!(sessions[0].messages[1].streaming);
    assert!(sessions[1].messages.is_empty());
}

#[test]
fn reasoning_and_tools_share_one_ordered_activity_block() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("Build it");

    push_transcript_activity(
        &mut session,
        ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Inspecting the project".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            true,
        ),
        false,
    );
    push_transcript_activity(
        &mut session,
        ActivityItem::new(None, ActivityKind::Command, "Ran tests", None, false),
        true,
    );

    assert_eq!(session.transcript_blocks.len(), 1);
    assert_eq!(session.transcript_blocks[0].activities.len(), 2);
    assert_eq!(
        session.transcript_blocks[0]
            .activities
            .iter()
            .map(|activity| activity.kind)
            .collect::<Vec<_>>(),
        [ActivityKind::Reasoning, ActivityKind::Command]
    );

    session.push_message(MessageRole::Assistant, "Interim update");
    push_transcript_activity(
        &mut session,
        ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Checking the result".into(),
                started_at_ms: 3_000,
                finished_at_ms: 4_000,
                headline: None,
            },
            false,
        ),
        false,
    );
    assert_eq!(
        session.transcript_blocks.len(),
        2,
        "assistant text keeps later work at its own transcript position"
    );
}

#[test]
fn idle_reaping_releases_finished_sessions_but_never_a_running_turn() {
    let project_id = uuid::Uuid::new_v4();
    let fresh = Duration::from_secs(60);
    let stale = Duration::from_secs(60 * 60);

    let idle = AgentSession::new(project_id, ProviderKind::Codex);
    assert!(session_is_reapable(Some(&idle), stale, false));
    assert!(!session_is_reapable(Some(&idle), fresh, false));
    assert!(!session_is_reapable(Some(&idle), stale, true));

    let mut working = AgentSession::new(project_id, ProviderKind::Codex);
    working.begin_turn("a long tool call");
    working.status = SessionStatus::Working;
    assert!(!session_is_reapable(Some(&working), stale, false));

    // An approval can sit unanswered far longer than the idle window; its agent
    // is blocked on the user, not abandoned.
    let mut waiting = AgentSession::new(project_id, ProviderKind::Codex);
    waiting.begin_turn("needs approval");
    waiting.status = SessionStatus::Waiting;
    assert!(!session_is_reapable(Some(&waiting), stale, false));

    let mut failed = AgentSession::new(project_id, ProviderKind::Codex);
    failed.begin_turn("failed turn");
    failed.finish_active_turn(TurnStatus::Failed);
    failed.status = SessionStatus::Failed;
    assert!(session_is_reapable(Some(&failed), stale, false));

    // A runtime whose session is already gone is pure leak.
    assert!(session_is_reapable(None, stale, false));
}

#[test]
fn turn_blocks_keep_their_message_boundaries() {
    // user, assistant text, tool row, assistant text, reasoning row,
    // assistant text
    let rows = transcript_row_kinds(4, &[2, 3]);
    assert_eq!(
        rows,
        vec![
            Message(0),
            Message(1),
            TurnBlock(0),
            Message(2),
            TurnBlock(1),
            Message(3)
        ]
    );
}

#[test]
fn blocks_follow_the_latest_message_without_a_reply() {
    let rows = transcript_row_kinds(2, &[2]);
    assert_eq!(rows, vec![Message(0), Message(1), TurnBlock(0)]);
}

#[test]
fn plain_transcript_maps_one_to_one() {
    let rows = transcript_row_kinds(4, &[]);
    assert_eq!(rows, vec![Message(0), Message(1), Message(2), Message(3)]);
}

#[test]
fn multiple_blocks_at_one_boundary_preserve_event_order() {
    let rows = transcript_row_kinds(2, &[1, 1]);
    assert_eq!(
        rows,
        vec![Message(0), TurnBlock(0), TurnBlock(1), Message(1)]
    );
}

/// Row *kinds* and row *count* are derived from the same list, and
/// `transcript_row` looks a row up by index in the cached kinds. If the two
/// ever disagree — or the cache is left empty — every row silently falls back
/// to `Message(n)` and all reasoning and tool activity vanish from the
/// transcript. That is exactly the bug this guards.
/// Expanding a disclosure pins a short transcript to the bottom of its
/// viewport. Doing that needs the document's real height — treating an
/// unmeasured list as zero-height asks for a leading space of the entire
/// viewport, which pushes every row off screen and leaves the transcript blank
/// until the reader scrolls it back.
#[test]
fn a_disclosure_never_forces_a_scroll_it_cannot_measure() {
    // Unmeasured: no scroll at all.
    assert_eq!(disclosure_leading_space(px(718.0), None), None);

    // Short content sits at the bottom, with the remainder as leading space.
    assert_eq!(
        disclosure_leading_space(px(718.0), Some(px(200.0))),
        Some(px(518.0))
    );

    // Content taller than the viewport needs no leading space, and never a
    // negative one.
    assert_eq!(
        disclosure_leading_space(px(718.0), Some(px(5_000.0))),
        Some(Pixels::ZERO)
    );
}

/// Expanding a disclosure re-measures exactly one row by splicing it in place.
/// That splice went dead while the row-kind cache was empty, so this pins the
/// behaviour it depends on: replacing one row with one row must not disturb the
/// list's contents.
#[test]
fn splicing_one_row_in_place_preserves_the_list() {
    let list = ListState::new(6, ListAlignment::Bottom, px(2048.0));
    assert_eq!(list.item_count(), 6);

    list.splice(3..4, 1);
    assert_eq!(
        list.item_count(),
        6,
        "a 1-for-1 splice must keep the row count"
    );

    // The tail remeasure path splices a trailing window.
    list.splice(3..6, 3);
    assert_eq!(list.item_count(), 6);

    // A range at the very end is still valid.
    list.splice(5..6, 1);
    assert_eq!(list.item_count(), 6);
}

#[test]
fn row_kinds_and_row_count_describe_the_same_rows() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![
            ActivityItem::from_reasoning(
                ReasoningBlock {
                    content: "Looking around".into(),
                    started_at_ms: 1_000,
                    finished_at_ms: 2_000,
                    headline: None,
                },
                true,
            ),
            ActivityItem::new(None, ActivityKind::Command, "Ran tests", None, true),
        ],
    });
    session.push_message(MessageRole::Assistant, "Done.");
    session.finish_active_turn(TurnStatus::Completed);

    let kinds = folded_transcript_row_kinds(&session, &HashSet::from([turn_id]));
    // The work the agent did must be reachable by index, not just counted.
    assert!(
        kinds.iter().any(|kind| matches!(kind, TurnBlock(_))),
        "reasoning and activity must survive into the rendered rows: {kinds:?}"
    );
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| matches!(kind, TurnBlock(_)))
            .count(),
        1,
        "reasoning and tools share one activity cluster: {kinds:?}"
    );
    // Every index below the count resolves to a real row.
    for index in 0..kinds.len() {
        assert!(kinds.get(index).is_some());
    }
    // Collapsed, that same work is one fold row — reachable, not lost.
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![
            Message(0),
            TurnFold(turn_id),
            Message(1),
            ResponseFooter(turn_id, 1),
        ]
    );
}

#[test]
fn changed_files_attach_to_the_response_footer() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let first_turn = session.begin_turn("Build it");
    session.push_message(MessageRole::Assistant, "Done.");
    session.finish_active_turn(TurnStatus::Completed);
    attach_changed_files(
        &mut session,
        vec![CheckpointFile {
            path: "src/app.rs".into(),
            additions: 12,
            deletions: 3,
        }],
    );

    session.begin_turn("One more thing");
    session.status = SessionStatus::Connecting;

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![
            Message(0),
            Message(1),
            ResponseFooter(first_turn, 1),
            Message(2),
            WorkingIndicator,
        ],
        "the footer containing the card must remain before the next prompt"
    );
    assert_eq!(response_footer_message_index(&session, first_turn), Some(1));
}

#[test]
fn response_hover_owns_every_response_row_but_not_the_prompt() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Inspected the project",
            None,
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "Done.");
    session.finish_active_turn(TurnStatus::Completed);

    assert_eq!(response_row_turn_id(&session, Message(0)), None);
    for row in [
        TurnBlock(0),
        TurnFold(turn_id),
        Message(1),
        ResponseFooter(turn_id, 1),
        ChangedFiles(turn_id),
    ] {
        assert_eq!(response_row_turn_id(&session, row), Some(turn_id));
    }
    assert_eq!(response_row_turn_id(&session, WorkingIndicator), None);
}

#[test]
fn changed_files_remain_visible_when_an_interrupted_turn_has_no_answer() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Make the change");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Edited a file",
            None,
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "");
    session.finish_active_turn(TurnStatus::Interrupted);
    attach_changed_files(
        &mut session,
        vec![CheckpointFile {
            path: "src/lib.rs".into(),
            additions: 1,
            deletions: 0,
        }],
    );

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), TurnFold(turn_id), ChangedFiles(turn_id)]
    );
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::from([turn_id])),
        vec![
            Message(0),
            TurnFold(turn_id),
            TurnBlock(0),
            Message(1),
            ChangedFiles(turn_id),
        ]
    );
    assert_eq!(response_footer_message_index(&session, turn_id), None);
}

#[test]
fn changed_files_surface_appears_only_for_a_ready_nonempty_checkpoint() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.push_message(MessageRole::Assistant, "Done.");
    session.finish_active_turn(TurnStatus::Completed);

    attach_changed_files(&mut session, Vec::new());
    assert!(
        !folded_transcript_row_kinds(&session, &HashSet::new()).contains(&ChangedFiles(turn_id))
    );

    attach_changed_files(
        &mut session,
        vec![CheckpointFile {
            path: "src/main.rs".into(),
            additions: 2,
            deletions: 1,
        }],
    );
    assert_eq!(response_footer_message_index(&session, turn_id), Some(1));
    assert!(
        !folded_transcript_row_kinds(&session, &HashSet::new()).contains(&ChangedFiles(turn_id)),
        "a response with visible text hosts the card inside its footer"
    );
    session.turns[0]
        .checkpoint
        .as_mut()
        .expect("checkpoint")
        .status = CheckpointStatus::Unavailable;
    assert!(
        !folded_transcript_row_kinds(&session, &HashSet::new()).contains(&ChangedFiles(turn_id))
    );
    assert_eq!(response_footer_message_index(&session, turn_id), Some(1));
}

#[test]
fn checkpoint_completion_invalidates_the_cached_transcript_rows() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.push_message(MessageRole::Assistant, "Done.");
    session.finish_active_turn(TurnStatus::Completed);
    let before = transcript_rows_fingerprint(&session, &HashSet::new());

    attach_changed_files(
        &mut session,
        vec![CheckpointFile {
            path: "src/main.rs".into(),
            additions: 2,
            deletions: 1,
        }],
    );

    assert_ne!(
        transcript_rows_fingerprint(&session, &HashSet::new()),
        before
    );
    assert_eq!(response_footer_message_index(&session, turn_id), Some(1));
    assert!(
        !folded_transcript_row_kinds(&session, &HashSet::new()).contains(&ChangedFiles(turn_id)),
        "checkpoint completion changes the existing footer row's height"
    );
}

#[test]
fn an_inline_checkpoint_keeps_followup_row_identity() {
    let turn_id = Uuid::new_v4();
    let previous = vec![
        Message(0),
        Message(1),
        ResponseFooter(turn_id, 1),
        Message(2),
        WorkingIndicator,
    ];
    let with_checkpoint = previous.clone();

    assert_eq!(
        transcript_row_splice(&previous, &with_checkpoint),
        None,
        "the card remeasures its footer instead of shifting the following prompt"
    );
}

/// `refresh_transcript_row_kinds` skips the fold while this fingerprint holds
/// still, so anything that moves the rows has to move the fingerprint too.
/// Missing one leaves the transcript rendering stale rows, which drops every
/// reasoning block and tool activity from the session.
#[test]
fn the_row_fingerprint_moves_whenever_the_fold_does() {
    let mut base = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = base.begin_turn("Build it");
    base.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Looking around".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            true,
        )],
    });
    base.push_message(MessageRole::Assistant, "I found the relevant code.");
    base.transcript_blocks.push(TranscriptBlock {
        after_message: 2,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Ran tests",
            None,
            true,
        )],
    });
    base.push_message(MessageRole::Assistant, "Done. The change is ready.");
    base.finish_active_turn(TurnStatus::Completed);

    let settled = HashSet::new();
    // Both states, because a mutation inside the fold only moves rows once the
    // reader opens it — and those rows have to be right when they do.
    let rows = |session: &AgentSession| {
        (
            folded_transcript_row_kinds(session, &settled),
            folded_transcript_row_kinds(session, &HashSet::from([turn_id])),
        )
    };
    let baseline_rows = rows(&base);
    let baseline_fingerprint = transcript_rows_fingerprint(&base, &settled);

    // Expansion lives outside the session, so check it against the same base.
    assert_ne!(
        transcript_rows_fingerprint(&base, &HashSet::from([turn_id])),
        baseline_fingerprint,
        "expanding a turn fold"
    );

    let mutations: Vec<(&str, fn(&mut AgentSession))> = vec![
        ("a new message", |session| {
            session.push_message(MessageRole::User, "One more thing");
        }),
        ("a new transcript block", |session| {
            session.transcript_blocks.push(TranscriptBlock {
                after_message: session.messages.len(),
                turn_id: session.turns.first().map(|turn| turn.id),
                activities: vec![ActivityItem::new(
                    None,
                    ActivityKind::Command,
                    "Ran tests",
                    None,
                    true,
                )],
            });
        }),
        // `update_activity` re-anchors the block it is still appending to, so
        // the anchor cannot be treated as fixed at insertion.
        ("an existing block re-anchored", |session| {
            session.transcript_blocks[0].after_message = 2;
        }),
        ("a turn returning to running", |session| {
            session.turns[0].status = TurnStatus::Running;
        }),
        ("a message reassigned to no turn", |session| {
            session.messages[1].turn_id = None;
        }),
        // A blank part is work, not answer, so where the answer starts — and
        // with it everything the fold swallows — turns on the content itself.
        ("the final text part left blank", |session| {
            session.messages[2].content.clear();
        }),
    ];

    for (description, mutate) in mutations {
        let mut session = base.clone();
        mutate(&mut session);
        assert_ne!(
            rows(&session),
            baseline_rows,
            "{description} should change the rows — the case no longer proves anything"
        );
        assert_ne!(
            transcript_rows_fingerprint(&session, &settled),
            baseline_fingerprint,
            "{description} changed the rows but not the fingerprint, so the \
             cached rows would go stale"
        );
    }

    // The point of the guard: streamed text lands in an existing message
    // without moving a single row, and must not trigger a refold.
    let mut streamed = base.clone();
    streamed.messages[2].content.push_str(" Let me know.");
    assert_eq!(
        transcript_rows_fingerprint(&streamed, &settled),
        baseline_fingerprint,
        "appending to a message leaves the rows exactly where they were"
    );
}

#[test]
fn a_settled_turn_folds_all_of_its_work_above_the_answer() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Looking around".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "I found the relevant code.");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 2,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Ran tests",
            None,
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "Done. The change is ready.");
    session.finish_active_turn(TurnStatus::Completed);

    let (_, collapsed_work) = folded_transcript_rows(&session, &HashSet::new());
    assert!(collapsed_work.is_empty());
    let (_, expanded_work) = folded_transcript_rows(&session, &HashSet::from([turn_id]));
    assert_eq!(
        expanded_work,
        HashSet::from([TurnBlock(0), Message(1), TurnBlock(1)]),
        "interim commentary and tools share the work section; the final answer does not"
    );

    // The summary opens the turn and everything the agent did before its
    // answer sits behind it — reasoning, tool activity and interim commentary
    // alike. A divider between two pieces of work would read as a cut-off
    // response.
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![
            Message(0),
            TurnFold(turn_id),
            Message(2),
            ResponseFooter(turn_id, 2),
        ]
    );
    // Expanding restores the turn's real order in place.
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::from([turn_id])),
        vec![
            Message(0),
            TurnFold(turn_id),
            TurnBlock(0),
            Message(1),
            TurnBlock(1),
            Message(2),
            ResponseFooter(turn_id, 2),
        ]
    );
}

/// Providers split one answer across several text parts. They arrive with no
/// work between them, so they are all answer and none of them folds.
#[test]
fn consecutive_trailing_text_parts_all_stay_out_of_the_fold() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Looking around".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "First half of the answer.");
    session.push_message(MessageRole::Assistant, "Second half of the answer.");
    session.finish_active_turn(TurnStatus::Completed);

    let (_, work_rows) = folded_transcript_rows(&session, &HashSet::from([turn_id]));
    assert_eq!(
        work_rows,
        HashSet::from([TurnBlock(0)]),
        "every trailing answer part must stay outside the work section"
    );

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![
            Message(0),
            TurnFold(turn_id),
            Message(1),
            Message(2),
            ResponseFooter(turn_id, 2),
        ]
    );
}

/// An interrupted turn that never produced text has nothing to stay visible,
/// so the whole turn folds behind its summary rather than spilling raw work.
#[test]
fn a_turn_without_an_answer_folds_completely() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Ran tests",
            None,
            true,
        )],
    });
    // The streaming placeholder never received any text.
    session.push_message(MessageRole::Assistant, "");
    session.finish_active_turn(TurnStatus::Interrupted);

    let (_, work_rows) = folded_transcript_rows(&session, &HashSet::from([turn_id]));
    assert_eq!(work_rows, HashSet::from([TurnBlock(0), Message(1)]));

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), TurnFold(turn_id)]
    );
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::from([turn_id])),
        vec![Message(0), TurnFold(turn_id), TurnBlock(0), Message(1)]
    );
}

#[test]
fn assistant_response_footer_is_owned_by_the_terminal_part_and_copies_the_visible_answer() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Looking around".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "Interim commentary.");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 2,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Ran tests",
            None,
            true,
        )],
    });
    session.push_message(MessageRole::Assistant, "First half of the answer.");
    session.push_message(MessageRole::Assistant, "Second half of the answer.");
    session.finish_active_turn(TurnStatus::Completed);
    session.messages[3].created_at = 100;
    session.turns.last_mut().unwrap().completed_at = Some(200);

    assert_eq!(assistant_response_footer_index(&session, 1), Some(3));
    assert_eq!(assistant_response_footer_index(&session, 3), Some(3));
    assert_eq!(assistant_response_footer(&session, 1), None);
    // The interim commentary hides behind the "Worked for X" fold, so copying
    // the message must skip it and combine only the trailing answer parts.
    assert_eq!(
        assistant_response_footer(&session, 3).as_deref(),
        Some("First half of the answer.\n\nSecond half of the answer.")
    );
    assert_eq!(assistant_response_footer_time(&session, 1), None);
    assert_eq!(assistant_response_footer_time(&session, 3), Some(200));
    assert!(
        session.messages[1..]
            .iter()
            .all(|message| message.turn_id == Some(turn_id))
    );
}

#[test]
fn response_footer_follows_trailing_tool_activity() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Inspect it");
    session.push_message(MessageRole::Assistant, "I’ll inspect the implementation.");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 2,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::new(
            None,
            ActivityKind::Command,
            "Searched the source",
            None,
            true,
        )],
    });
    session.finish_active_turn(TurnStatus::Interrupted);

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![
            Message(0),
            Message(1),
            TurnBlock(0),
            ResponseFooter(turn_id, 1),
        ]
    );
}

/// A blank part breaks the answer run the same way work does — the fold hides
/// the text before it, so the copied message must leave that text out too.
#[test]
fn assistant_response_footer_treats_a_blank_part_as_work() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.push_message(MessageRole::Assistant, "First text part.");
    session.push_message(MessageRole::Assistant, "  ");
    session.push_message(MessageRole::Assistant, "Final text part.");
    session.finish_active_turn(TurnStatus::Completed);

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![
            Message(0),
            TurnFold(turn_id),
            Message(3),
            ResponseFooter(turn_id, 3),
        ]
    );
    assert_eq!(
        assistant_response_footer(&session, 3).as_deref(),
        Some("Final text part.")
    );
}

#[test]
fn running_assistant_response_withholds_its_footer() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    session.begin_turn("Keep going");
    session.push_message(MessageRole::Assistant, "Interim text.");

    assert_eq!(assistant_response_footer_index(&session, 1), None);
    assert_eq!(assistant_response_footer(&session, 1), None);
}

#[test]
fn unkeyed_assistant_message_keeps_a_standalone_footer() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    session
        .messages
        .push(Message::new(MessageRole::Assistant, "Standalone response."));
    session.messages[0].created_at = 300;

    assert_eq!(assistant_response_footer_index(&session, 0), Some(0));
    assert_eq!(
        assistant_response_footer(&session, 0).as_deref(),
        Some("Standalone response.")
    );
    assert_eq!(assistant_response_footer_time(&session, 0), Some(300));
}

#[test]
fn turn_fold_visibility_splice_preserves_surrounding_message_rows() {
    let turn_id = Uuid::new_v4();
    let collapsed = vec![
        Message(0),
        TurnFold(turn_id),
        Message(2),
        ResponseFooter(turn_id, 2),
    ];
    let expanded = vec![
        Message(0),
        TurnFold(turn_id),
        TurnBlock(0),
        Message(1),
        TurnBlock(1),
        Message(2),
        ResponseFooter(turn_id, 2),
    ];

    let expand_splice = transcript_row_splice(&collapsed, &expanded);
    assert_eq!(expand_splice, Some((2..2, 3)));
    assert_eq!(
        transcript_row_splice(&expanded, &collapsed),
        Some((2..5, 0))
    );
    assert_eq!(transcript_row_splice(&collapsed, &collapsed), None);
}

#[test]
fn running_turn_keeps_its_ordered_work_visible() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    let turn_id = session.begin_turn("Keep going");
    session.transcript_blocks.push(TranscriptBlock {
        after_message: 1,
        turn_id: Some(turn_id),
        activities: vec![ActivityItem::from_reasoning(
            ReasoningBlock {
                content: "Still thinking".into(),
                started_at_ms: 1_000,
                finished_at_ms: 2_000,
                headline: None,
            },
            false,
        )],
    });
    session.push_message(MessageRole::Assistant, "Interim update");

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), TurnBlock(0), Message(1)]
    );
}

#[test]
fn plain_settled_response_does_not_add_an_empty_work_fold() {
    let project_id = Uuid::new_v4();
    let mut session = AgentSession::new(project_id, ProviderKind::Codex);
    let turn_id = session.begin_turn("Answer directly");
    session.push_message(MessageRole::Assistant, "The answer.");
    session.finish_active_turn(TurnStatus::Completed);

    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), Message(1), ResponseFooter(turn_id, 1)]
    );
}

#[test]
fn worked_duration_uses_readable_units() {
    assert_eq!(format_worked_duration(1), "1 second");
    assert_eq!(format_worked_duration(28), "28 seconds");
    assert_eq!(format_worked_duration(60), "1 minute");
    assert_eq!(format_worked_duration(88), "1 minute 28 seconds");
    assert_eq!(format_worked_duration(7_320), "2 hours 2 minutes");
}

#[test]
fn relative_time_labels_stay_compact() {
    use super::sidebar::format_time_ago;

    assert_eq!(format_time_ago(0), "just now");
    assert_eq!(format_time_ago(59), "just now");
    assert_eq!(format_time_ago(300), "5m");
    assert_eq!(format_time_ago(7_200), "2h");
    assert_eq!(format_time_ago(420 * 86_400), "420d");
}

#[test]
fn time_label_wakes_only_for_running_turns() {
    use super::next_time_label_change;

    assert_eq!(next_time_label_change(&[]), None);
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.last_reply_at = Some(1_000);
    assert_eq!(next_time_label_change(std::slice::from_ref(&session)), None);

    session.begin_turn("go");
    session.status = SessionStatus::Working;
    assert_eq!(
        next_time_label_change(std::slice::from_ref(&session)),
        Some(1)
    );

    session.finish_active_turn(TurnStatus::Completed);
    session.status = SessionStatus::Idle;
    assert_eq!(next_time_label_change(std::slice::from_ref(&session)), None);
}

#[test]
fn working_elapsed_stays_compact() {
    assert_eq!(format_working_elapsed(0), "0s");
    assert_eq!(format_working_elapsed(9), "9s");
    assert_eq!(format_working_elapsed(59), "59s");
    assert_eq!(format_working_elapsed(60), "1m");
    assert_eq!(format_working_elapsed(65), "1m 5s");
    assert_eq!(format_working_elapsed(3_600), "1h");
    assert_eq!(format_working_elapsed(3_720), "1h 2m");
}

/// The working indicator is on screen for the whole live turn: from before
/// the first chunk, below streamed content once chunks arrive, through the
/// permission pause — and gone the moment the session stops being busy.
#[test]
fn a_busy_turn_pins_the_working_indicator_after_the_last_row() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("Build it");
    session.status = SessionStatus::Working;

    let (_, work_rows) = folded_transcript_rows(&session, &HashSet::from([turn_id]));
    assert!(
        work_rows.is_empty(),
        "live turns have no settled work section"
    );

    // No chunks yet: the indicator alone follows the prompt.
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), WorkingIndicator]
    );

    // Streamed content pushes it down, never off.
    session.push_message(MessageRole::Assistant, "Starting on it.");
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), Message(1), WorkingIndicator]
    );

    // A pending permission keeps the turn — and the indicator — alive.
    session.status = SessionStatus::Waiting;
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), Message(1), WorkingIndicator]
    );

    // A driver error can fail the session while its last turn is still
    // marked running. Busy-ness is the only input that moved, so the
    // fingerprint must move with it or the stale indicator lingers.
    session.status = SessionStatus::Working;
    let busy_fingerprint = transcript_rows_fingerprint(&session, &HashSet::new());
    session.status = SessionStatus::Failed;
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), Message(1)]
    );
    assert_ne!(
        transcript_rows_fingerprint(&session, &HashSet::new()),
        busy_fingerprint,
        "dropping the busy status changed the rows but not the fingerprint"
    );

    // A settled turn swaps the indicator for its final transcript shape.
    session.status = SessionStatus::Working;
    session.finish_active_turn(TurnStatus::Completed);
    session.status = SessionStatus::Idle;
    assert_eq!(
        folded_transcript_row_kinds(&session, &HashSet::new()),
        vec![Message(0), Message(1), ResponseFooter(turn_id, 1)]
    );
}

#[test]
fn model_picker_highlight_wraps_at_both_ends() {
    // Nothing highlighted yet: down opens on the first row, up on the last.
    assert_eq!(next_picker_highlight(None, 3, "down"), Some(0));
    assert_eq!(next_picker_highlight(None, 3, "up"), Some(2));

    assert_eq!(next_picker_highlight(Some(0), 3, "down"), Some(1));
    assert_eq!(next_picker_highlight(Some(2), 3, "down"), Some(0));
    assert_eq!(next_picker_highlight(Some(0), 3, "up"), Some(2));

    // Keys the filter field owns must not move the cursor.
    assert_eq!(next_picker_highlight(Some(1), 3, "home"), None);
    assert_eq!(next_picker_highlight(Some(1), 3, "enter"), None);

    // An empty result list has nothing to land on.
    assert_eq!(next_picker_highlight(None, 0, "down"), None);
}

#[test]
fn settings_navigation_contains_only_supported_pages() {
    use super::SettingsPage;

    let expected = vec![
        SettingsPage::Appearance,
        SettingsPage::Providers,
        SettingsPage::SideChat,
        SettingsPage::Subagents,
        SettingsPage::TextGeneration,
        SettingsPage::Skills,
        SettingsPage::Backups,
    ];
    assert_eq!(
        visible_settings_pages()
            .map(|(page, ..)| page)
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn switched_off_providers_leave_the_picker_except_for_their_locked_session() {
    use super::ModelPickerTab;
    use super::composer::visible_picker_models;
    use crate::model::{FavoriteModel, ProviderModel, ProviderProbe};

    let probe = |provider: ProviderKind, model: &str| ProviderProbe {
        provider,
        installed: true,
        path: Some(std::path::PathBuf::from(format!("/bin/{}", provider.id()))),
        models: vec![ProviderModel::new(model, model)],
        agent_presets: Vec::new(),
    };
    let probes = [
        probe(ProviderKind::Claude, "claude-sonnet-5"),
        probe(ProviderKind::Codex, "gpt-5.6-sol"),
    ];
    let favorites = [FavoriteModel {
        provider: ProviderKind::Claude,
        model: "claude-sonnet-5".into(),
    }];
    let disabled = [ProviderKind::Claude];

    // Provider tab and favorites both stop offering the switched-off provider.
    let models = visible_picker_models(
        &probes,
        &favorites,
        &disabled,
        None,
        ModelPickerTab::Provider(ProviderKind::Claude),
        "",
    );
    assert!(models.is_empty());
    let models = visible_picker_models(
        &probes,
        &favorites,
        &disabled,
        None,
        ModelPickerTab::Favorites,
        "",
    );
    assert!(models.is_empty());
    let models = visible_picker_models(
        &probes,
        &favorites,
        &disabled,
        None,
        ModelPickerTab::Provider(ProviderKind::Codex),
        "",
    );
    assert_eq!(models.len(), 1);

    // Search cannot resurface it either.
    let models = visible_picker_models(
        &probes,
        &favorites,
        &disabled,
        None,
        ModelPickerTab::Provider(ProviderKind::Codex),
        "claude",
    );
    assert!(models.is_empty());

    // A session already locked to the provider keeps its models.
    let models = visible_picker_models(
        &probes,
        &favorites,
        &disabled,
        Some(ProviderKind::Claude),
        ModelPickerTab::Provider(ProviderKind::Claude),
        "",
    );
    assert_eq!(models.len(), 1);
}

#[test]
fn model_picker_subtitle_deduplicates_the_provider_name() {
    use super::composer::model_picker_subtitle;

    assert_eq!(model_picker_subtitle(ProviderKind::Pi, Some("Pi")), "Pi");
    assert_eq!(
        model_picker_subtitle(ProviderKind::Pi, Some("OpenAI")),
        "OpenAI · Pi"
    );
}

#[test]
fn tab_cycle_walks_favorites_then_usable_providers_in_rail_order() {
    use super::ModelPickerTab;
    use super::composer::visible_picker_tabs;
    use crate::model::{ProviderModel, ProviderProbe};

    let probe = |provider: ProviderKind, installed: bool| ProviderProbe {
        provider,
        installed,
        path: installed.then(|| std::path::PathBuf::from(format!("/bin/{}", provider.id()))),
        models: vec![ProviderModel::new("model", "model")],
        agent_presets: Vec::new(),
    };
    let probes = [
        probe(ProviderKind::Claude, true),
        probe(ProviderKind::Codex, true),
        probe(ProviderKind::Pi, false),
    ];

    // Uninstalled providers never join the cycle; favorites leads.
    assert_eq!(
        visible_picker_tabs(&probes, &[], None),
        vec![
            ModelPickerTab::Favorites,
            ModelPickerTab::Provider(ProviderKind::Claude),
            ModelPickerTab::Provider(ProviderKind::Codex),
        ]
    );

    // Switched-off providers leave the cycle like they leave the rail.
    assert_eq!(
        visible_picker_tabs(&probes, &[ProviderKind::Claude], None),
        vec![
            ModelPickerTab::Favorites,
            ModelPickerTab::Provider(ProviderKind::Codex),
        ]
    );

    // A locked session cycles between favorites and its own provider only,
    // even when that provider was switched off after the session started.
    assert_eq!(
        visible_picker_tabs(&probes, &[ProviderKind::Claude], Some(ProviderKind::Claude)),
        vec![
            ModelPickerTab::Favorites,
            ModelPickerTab::Provider(ProviderKind::Claude),
        ]
    );
}

#[test]
fn the_picker_is_empty_only_once_detection_has_answered() {
    use super::composer::picker_has_no_providers;
    use crate::model::{ProviderModel, ProviderProbe};

    let probe = |provider: ProviderKind, installed: bool| ProviderProbe {
        provider,
        installed,
        path: installed.then(|| std::path::PathBuf::from(format!("/bin/{}", provider.id()))),
        models: vec![ProviderModel::new("model", "model")],
        agent_presets: Vec::new(),
    };
    // What every probe looks like before detection answers: seeded with a
    // fallback catalog and not yet installed.
    let undetected = [
        probe(ProviderKind::Claude, false),
        probe(ProviderKind::Codex, false),
    ];
    let detected = [
        probe(ProviderKind::Claude, true),
        probe(ProviderKind::Codex, false),
    ];

    // An unsettled first pass reads as "not known yet", so the composer keeps
    // showing the remembered model instead of flashing an empty state.
    assert!(!picker_has_no_providers(&undetected, &[], None, false));
    // Once it settles, the same probes really do mean nothing is installed.
    assert!(picker_has_no_providers(&undetected, &[], None, true));
    // One detected CLI is enough to keep the picker populated...
    assert!(!picker_has_no_providers(&detected, &[], None, true));
    // ...until it is switched off, which empties the picker just as surely as
    // never having been installed.
    assert!(picker_has_no_providers(
        &detected,
        &[ProviderKind::Claude],
        None,
        true
    ));
    // A session already locked to that provider keeps it, switched off or not.
    assert!(!picker_has_no_providers(
        &detected,
        &[ProviderKind::Claude],
        Some(ProviderKind::Claude),
        true
    ));
}

#[test]
fn the_rail_draws_only_installed_providers_the_settings_left_on() {
    use super::composer::picker_rail_shows_provider;
    use crate::model::{ProviderModel, ProviderProbe};

    let probe = |provider: ProviderKind, installed: bool| ProviderProbe {
        provider,
        installed,
        path: installed.then(|| std::path::PathBuf::from(format!("/bin/{}", provider.id()))),
        models: vec![ProviderModel::new("model", "model")],
        agent_presets: Vec::new(),
    };
    let probes = [
        probe(ProviderKind::Claude, true),
        probe(ProviderKind::Codex, true),
        probe(ProviderKind::Pi, false),
    ];

    // An undetected CLI and a switched-off provider both leave the rail
    // outright, rather than sitting in it dimmed.
    assert!(!picker_rail_shows_provider(
        &probes,
        &[],
        None,
        ProviderKind::Pi
    ));
    assert!(!picker_rail_shows_provider(
        &probes,
        &[ProviderKind::Claude],
        None,
        ProviderKind::Claude
    ));

    // A provider only the *current* session locks out stays drawn: that is a
    // fact about this session, not about what the user configured.
    assert!(picker_rail_shows_provider(
        &probes,
        &[],
        Some(ProviderKind::Codex),
        ProviderKind::Claude
    ));

    // ...and the locked session keeps its own tab even once it is switched
    // off, since the picker is its only route to another model.
    assert!(picker_rail_shows_provider(
        &probes,
        &[ProviderKind::Claude],
        Some(ProviderKind::Claude),
        ProviderKind::Claude
    ));
}

#[test]
fn parallel_subagent_calls_share_one_block_apart_from_other_work() {
    let mut session = AgentSession::new(uuid::Uuid::new_v4(), ProviderKind::Pi);
    session.begin_turn("Audit the project");
    let subagent = |id: &str| {
        ActivityItem::new(Some(id.into()), ActivityKind::Tool, "Subagent", None, false)
            .with_tool_name(Some("subagent"))
    };
    push_transcript_activity(&mut session, subagent("call-1"), false);
    push_transcript_activity(&mut session, subagent("call-2"), true);
    assert_eq!(session.transcript_blocks.len(), 1);
    assert_eq!(session.transcript_blocks[0].activities.len(), 2);
    assert_eq!(
        super::components::activity_summary(&session.transcript_blocks[0].activities),
        "Running 2 subagents"
    );
    assert_eq!(
        super::components::live_activity_label(&session).as_deref(),
        Some("Running subagents")
    );

    // Other work after them starts its own block; the subagents keep theirs
    // so it stays visible when ordinary work folds.
    push_transcript_activity(
        &mut session,
        ActivityItem::new(
            Some("read".into()),
            ActivityKind::FileRead,
            "Read",
            None,
            true,
        ),
        true,
    );
    assert_eq!(session.transcript_blocks.len(), 2);
}

#[test]
fn compaction_milestones_survive_folding_roundtrip_and_later_activity() {
    use raku_protocol::compaction::{CompactionStatus, CompactionTrigger, ContextCompaction};
    let mut session = AgentSession::new(uuid::Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("Keep the public API stable");
    push_transcript_activity(
        &mut session,
        ActivityItem::new(
            Some("read".into()),
            ActivityKind::FileRead,
            "Read",
            None,
            true,
        ),
        false,
    );
    let mut first = ContextCompaction::new("msg_first", Some(CompactionTrigger::Auto), 1000);
    first.summary = Some("Keep the public API stable".into());
    first.finish(CompactionStatus::Completed, 1500);
    push_transcript_activity(&mut session, ActivityItem::from_compaction(first), true);
    push_transcript_activity(
        &mut session,
        ActivityItem::new(
            Some("test".into()),
            ActivityKind::Command,
            "Test",
            None,
            true,
        ),
        true,
    );
    session.push_message(MessageRole::Assistant, "Done");
    session.finish_active_turn(TurnStatus::Completed);
    let mut restored: AgentSession =
        serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
    restored.migrate_legacy_state();
    assert_eq!(restored.transcript_blocks.len(), 3);
    let (rows, work) = folded_transcript_rows(&restored, &std::collections::HashSet::new());
    assert!(
        rows.contains(&TurnBlock(1)),
        "a compaction milestone must stay visible after work folds"
    );
    assert!(!rows.contains(&TurnBlock(0)));
    assert!(!rows.contains(&TurnBlock(2)));
    assert!(!work.contains(&TurnBlock(1)));
    let mut second = ContextCompaction::new("msg_second", Some(CompactionTrigger::Manual), 2000);
    second.finish(CompactionStatus::Completed, 2500);
    super::streaming::update_session_activity(
        &mut restored,
        None,
        ActivityItem::from_compaction(second),
    );
    assert_eq!(
        restored.transcript_blocks[1].activities[0]
            .compaction
            .as_ref()
            .unwrap()
            .summary
            .as_deref(),
        Some("Keep the public API stable")
    );
    assert_eq!(restored.transcript_blocks.len(), 4);
}

#[test]
fn image_generation_preserves_order_and_stays_visible_after_work_folds() {
    use super::StreamPhase;
    use super::streaming::update_session_activity;
    let mut session = AgentSession::new(uuid::Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("Generate an image");
    push_transcript_activity(
        &mut session,
        ActivityItem::new(
            Some("read".into()),
            ActivityKind::FileRead,
            "Read",
            None,
            true,
        ),
        false,
    );
    update_session_activity(
        &mut session,
        Some(StreamPhase::Activity),
        ActivityItem::new(
            Some("image".into()),
            ActivityKind::ImageGeneration,
            "Generating image",
            None,
            false,
        ),
    );
    push_transcript_activity(
        &mut session,
        ActivityItem::new(
            Some("test".into()),
            ActivityKind::Command,
            "Test",
            None,
            true,
        ),
        true,
    );
    let (_, inserted) = update_session_activity(
        &mut session,
        Some(StreamPhase::Activity),
        ActivityItem::new(
            Some("image".into()),
            ActivityKind::ImageGeneration,
            "Generated image",
            None,
            true,
        )
        .with_image_urls(vec!["waku-blob:12345678.png".into()]),
    );
    assert!(
        !inserted,
        "completion updates the original ordered image row"
    );
    session.push_message(MessageRole::Assistant, "Here is your image");
    session.finish_active_turn(TurnStatus::Completed);
    let mut restored: AgentSession =
        serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
    restored.migrate_legacy_state();
    assert_eq!(restored.transcript_blocks.len(), 3);
    let image = &restored.transcript_blocks[1].activities[0];
    assert!(image.complete);
    assert_eq!(image.image_urls, ["waku-blob:12345678.png"]);
    let (rows, work) = folded_transcript_rows(&restored, &std::collections::HashSet::new());
    assert!(rows.contains(&TurnBlock(1)));
    assert!(!rows.contains(&TurnBlock(0)));
    assert!(!rows.contains(&TurnBlock(2)));
    assert!(!work.contains(&TurnBlock(1)));
}

#[test]
fn image_generation_repeated_in_the_answer_folds_without_losing_history() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    let turn_id = session.begin_turn("生成一张在空中飞的猫的图片");
    push_transcript_activity(
        &mut session,
        ActivityItem::new(
            Some("generated-image".into()),
            ActivityKind::ImageGeneration,
            "Generated image",
            None,
            true,
        )
        .with_output(Some("/tmp/raku images/flying cat.jpg".into()))
        .with_image_urls(vec!["waku-blob:20396cfb694f8312.jpg".into()]),
        false,
    );
    session.push_message(
        MessageRole::Assistant,
        "已为您生成图片：\n\n![在空中飞翔的猫](file:///tmp/raku%20images/flying%20cat.jpg)\n\n图片已保存。",
    );

    let (running, _) = folded_transcript_rows(&session, &HashSet::new());
    assert!(running.contains(&TurnBlock(0)), "live output stays visible");
    session.finish_active_turn(TurnStatus::Completed);
    let (collapsed, _) = folded_transcript_rows(&session, &HashSet::new());
    assert!(!collapsed.contains(&TurnBlock(0)));
    assert!(collapsed.contains(&TurnFold(turn_id)));
    assert!(collapsed.contains(&Message(1)));

    let (expanded, work) = folded_transcript_rows(&session, &HashSet::from([turn_id]));
    assert!(work.contains(&TurnBlock(0)));
    assert!(
        expanded.iter().position(|row| *row == TurnBlock(0))
            < expanded.iter().position(|row| *row == Message(1)),
        "expanding work restores the original provider order"
    );
    assert_eq!(
        session.transcript_blocks[0].activities[0].image_urls.len(),
        1
    );
}

#[test]
fn image_generation_only_folds_when_every_output_is_actually_displayed() {
    for (answer, images, failed, folds) in [
        ("![cat](/tmp/cat.jpg)", 1, false, true),
        ("![cat](waku-blob:12345678.jpg)", 1, false, true),
        ("[Download](/tmp/cat.jpg)", 1, false, false),
        ("`![cat](/tmp/cat.jpg)`", 1, false, false),
        ("```md\n![cat](/tmp/cat.jpg)\n```", 1, false, false),
        ("$![cat](/tmp/cat.jpg)$", 1, false, false),
        ("# ![cat](/tmp/cat.jpg)", 1, false, false),
        (
            "| Image |\n| --- |\n| ![cat](/tmp/cat.jpg) |",
            1,
            false,
            false,
        ),
        ("> ![cat](/tmp/cat.jpg)", 1, false, true),
        ("![other](/tmp/other.jpg)", 1, false, false),
        ("![cat](/tmp/cat.jpg)", 2, false, false),
        ("![cat](/tmp/cat.jpg)", 1, true, false),
    ] {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session.begin_turn("Generate images");
        let mut urls = vec!["waku-blob:12345678.jpg".into()];
        if images == 2 {
            urls.push("waku-blob:abcdef12.jpg".into());
        }
        push_transcript_activity(
            &mut session,
            ActivityItem::new(None, ActivityKind::ImageGeneration, "Image", None, true)
                .with_output(Some("/tmp/cat.jpg".into()))
                .with_image_urls(urls)
                .with_failed(failed),
            false,
        );
        session.push_message(MessageRole::Assistant, answer);
        session.finish_active_turn(TurnStatus::Completed);
        let (rows, _) = folded_transcript_rows(&session, &HashSet::new());
        assert_eq!(
            !rows.contains(&TurnBlock(0)),
            folds,
            "answer={answer:?}, images={images}, failed={failed}"
        );
    }
}

#[test]
fn image_generation_identity_changes_invalidate_the_row_cache() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("Generate an image");
    push_transcript_activity(
        &mut session,
        ActivityItem::new(None, ActivityKind::ImageGeneration, "Image", None, true)
            .with_image_urls(vec!["waku-blob:12345678.jpg".into()]),
        false,
    );
    session.push_message(MessageRole::Assistant, "![cat](/tmp/cat.jpg)");
    session.finish_active_turn(TurnStatus::Completed);
    let before = transcript_rows_fingerprint(&session, &HashSet::new());
    assert!(folded_transcript_row_kinds(&session, &HashSet::new()).contains(&TurnBlock(0)));
    session.transcript_blocks[0].activities[0].output = Some("/tmp/cat.jpg".into());
    assert_ne!(
        before,
        transcript_rows_fingerprint(&session, &HashSet::new())
    );
    assert!(!folded_transcript_row_kinds(&session, &HashSet::new()).contains(&TurnBlock(0)));
}

#[test]
fn compact_command_only_matches_exact_command_and_keeps_focus_instructions() {
    use super::compaction::compact_invocation;
    assert_eq!(compact_invocation("/compact"), Some(None));
    assert_eq!(
        compact_invocation("/compact  keep the API stable\n and the tests"),
        Some(Some("keep the API stable\n and the tests"))
    );
    assert_eq!(compact_invocation("/compaction"), None);
    assert_eq!(compact_invocation("explain /compact"), None);
}

#[test]
fn request_resolved_clears_matching_prompt_and_restores_session_status() {
    use super::host_tools::{PendingApproval, PendingApprovalKind};
    use super::streaming::resolve_pending_request;
    use raku_protocol::model::PendingPermission;
    use std::collections::VecDeque;
    use std::time::Instant;

    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
    session.begin_turn("Test");
    session.status = SessionStatus::Waiting;

    let mut approvals = VecDeque::from([PendingApproval {
        requested_at: Instant::now(),
        kind: PendingApprovalKind::Provider(PendingPermission {
            request_id: "perm-1".into(),
            title: "Approval".into(),
            detail: "ls".into(),
            options: Vec::new(),
        }),
    }]);
    let mut user_input = Some(PendingUserInput::new(
        "input-1".into(),
        vec![UserInputQuestion {
            id: "q1".into(),
            header: "Question".into(),
            question: "Token?".into(),
            options: Vec::new(),
            multi_select: false,
            fixed_options: false,
            placeholder: None,
            prefill: None,
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: false,
            secret: true,
        }],
        UserInputDelivery::CancellableRequest,
    ));

    // Unrelated ID leaves both prompts and Waiting status untouched.
    let (cleared_input, status_changed) = resolve_pending_request(
        &mut approvals,
        &mut user_input,
        false,
        Some(&mut session),
        "other-id",
    );
    assert!(!cleared_input);
    assert!(!status_changed);
    assert!(!approvals.is_empty());
    assert!(user_input.is_some());
    assert_eq!(session.status, SessionStatus::Waiting);

    // Resolving permission while user_input remains open keeps Waiting status.
    let (cleared_input, status_changed) = resolve_pending_request(
        &mut approvals,
        &mut user_input,
        false,
        Some(&mut session),
        "perm-1",
    );
    assert!(!cleared_input);
    assert!(!status_changed);
    assert!(approvals.is_empty());
    assert!(user_input.is_some());
    assert_eq!(session.status, SessionStatus::Waiting);

    // Resolving remaining user_input restores Working because turn is active.
    let (cleared_input, status_changed) = resolve_pending_request(
        &mut approvals,
        &mut user_input,
        false,
        Some(&mut session),
        "input-1",
    );
    assert!(cleared_input);
    assert!(status_changed);
    assert!(user_input.is_none());
    assert_eq!(session.status, SessionStatus::Working);

    // Non-blocking message-delivery questions are answered as chat follow-ups and
    // must not be cleared by an early `serverRequest/resolved` event.
    let mut async_input = Some(PendingUserInput::new(
        "async-1".into(),
        vec![UserInputQuestion {
            id: "q2".into(),
            header: "Question".into(),
            question: "Pick one".into(),
            options: Vec::new(),
            multi_select: false,
            fixed_options: false,
            placeholder: None,
            prefill: None,
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: false,
            secret: false,
        }],
        UserInputDelivery::Message,
    ));
    let (cleared_input, status_changed) = resolve_pending_request(
        &mut approvals,
        &mut async_input,
        false,
        Some(&mut session),
        "async-1",
    );
    assert!(!cleared_input);
    assert!(!status_changed);
    assert!(async_input.is_some());
}

#[test]
fn estimate_markdown_height_covers_prose_wrapping_cjk_code_headings_and_tables() {
    let metrics = MarkdownMetrics::BODY;
    assert_eq!(estimate_markdown_height("   \n\t ", 720.0, metrics), 0.0);

    let single = estimate_markdown_height("Hello world", 720.0, metrics);
    assert_eq!(single, metrics.line_height);

    let two_paragraphs = estimate_markdown_height("First paragraph\n\nSecond paragraph", 720.0, metrics);
    assert_eq!(
        two_paragraphs,
        metrics.line_height * 2.0 + metrics.block_gap
    );

    let long_prose = "word ".repeat(80);
    let wide = estimate_markdown_height(&long_prose, 720.0, metrics);
    let narrow = estimate_markdown_height(&long_prose, 280.0, metrics);
    assert!(wide > metrics.line_height);
    assert!(narrow > wide);

    let cjk = "你好世界".repeat(30);
    let cjk_height = estimate_markdown_height(&cjk, 400.0, metrics);
    assert!(
        cjk_height >= metrics.line_height * 4.0,
        "expected wide CJK glyphs to wrap across multiple lines, got {cjk_height}"
    );

    let code = "```rust\nfn a() {}\nfn b() {}\nfn c() {}\n```";
    let code_height = estimate_markdown_height(code, 720.0, metrics);
    assert_eq!(code_height, 47.0 + 3.0 * metrics.code_line_height);

    let heading = estimate_markdown_height("# Heading", 720.0, metrics);
    let heading_size = (metrics.text_size * 1.45).round();
    let heading_line_height = (heading_size * 1.42).round();
    assert_eq!(heading, 4.0 + heading_line_height);

    let table = "| A | B |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |";
    let table_height = estimate_markdown_height(table, 720.0, metrics);
    assert_eq!(table_height, 8.0 + 3.0 * 30.0);
}

#[test]
fn transcript_row_height_cache_hits_and_invalidates_on_layout_changes() {
    let mut cache = TranscriptRowHeightCache::default();
    let session_a = Uuid::new_v4();
    let session_b = Uuid::new_v4();
    let turn_id = Uuid::new_v4();
    let sig = TranscriptLayoutSignature {
        width_px: 720,
        transcript_font_bits: 14.0f32.to_bits(),
        code_font_bits: 13.0f32.to_bits(),
        render_math: true,
    };
    let key = TranscriptRowHeightKey::TurnFold {
        turn_id,
        is_first: false,
        is_last: false,
    };

    cache.insert(sig, session_a, key, px(42.0));
    assert_eq!(cache.get(sig, session_a, &key), Some(px(42.0)));
    assert_eq!(cache.get(sig, session_b, &key), None);

    let narrower = TranscriptLayoutSignature { width_px: 500, ..sig };
    assert_eq!(cache.get(narrower, session_a, &key), None);

    let larger_font = TranscriptLayoutSignature {
        transcript_font_bits: 16.0f32.to_bits(),
        ..sig
    };
    assert_eq!(cache.get(larger_font, session_a, &key), None);

    let no_math = TranscriptLayoutSignature {
        render_math: false,
        ..sig
    };
    assert_eq!(cache.get(no_math, session_a, &key), None);

    cache.clear();
    assert_eq!(cache.get(sig, session_a, &key), None);
}

#[test]
fn estimate_transcript_row_height_matches_row_kinds_and_caps_user_messages() {
    let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Claude);
    let turn_id = Uuid::new_v4();
    let user_long = "Line of user prompt\n".repeat(60);
    session.messages.push(Message {
        id: Uuid::new_v4(),
        turn_id: Some(turn_id),
        role: MessageRole::User,
        content: user_long,
        display_content: None,
        created_at: 1,
        streaming: false,
        error: None,
        attachments: Vec::new(),
        tokens: Vec::new(),
        speaker: None,
        reply_to: None,
    });
    session.messages.push(Message {
        id: Uuid::new_v4(),
        turn_id: Some(turn_id),
        role: MessageRole::Assistant,
        content: "   \n  ".into(),
        display_content: None,
        created_at: 2,
        streaming: false,
        error: None,
        attachments: Vec::new(),
        tokens: Vec::new(),
        speaker: None,
        reply_to: None,
    });
    session.messages.push(Message {
        id: Uuid::new_v4(),
        turn_id: Some(turn_id),
        role: MessageRole::Assistant,
        content: "First answer line.\n\nSecond answer line.".into(),
        display_content: None,
        created_at: 3,
        streaming: false,
        error: None,
        attachments: Vec::new(),
        tokens: Vec::new(),
        speaker: None,
        reply_to: None,
    });

    let kinds = vec![
        Message(0),
        TurnFold(turn_id),
        Message(1),
        Message(2),
        ResponseFooter(turn_id, 2),
    ];
    let empty_set = HashSet::new();
    let empty_map = std::collections::HashMap::new();
    let empty_bools = std::collections::HashMap::new();
    let estimate = |index: usize| {
        estimate_row_height_with(TranscriptRowEstimateInputs {
            session: &session,
            kinds: &kinds,
            index,
            content_width: 720.0,
            body_metrics: MarkdownMetrics::BODY,
            user_metrics: MarkdownMetrics::USER_MESSAGE,
            compact_metrics: MarkdownMetrics::COMPACT,
            expanded_error_details: &empty_set,
            activities_expanded: &empty_bools,
            expanded_activity_items: &empty_map,
            expanded_changed_files: &empty_set,
            has_pending_follow_up: false,
        })
    };

    // Long user message is capped at USER_MESSAGE_MAX_HEIGHT + wrapper padding + footer.
    let user_height = estimate(0);
    assert_eq!(
        user_height,
        px(22.0 + super::components::USER_MESSAGE_MAX_HEIGHT + 30.0 + 8.0)
    );

    // TurnFold uses compact fixed line height + padding.
    assert_eq!(
        estimate(1),
        px(8.0 + MarkdownMetrics::BODY.line_height.max(24.0) + 8.0)
    );

    // Blank assistant row collapses to 0px.
    assert_eq!(estimate(2), Pixels::ZERO);

    // Assistant message reflects its markdown body + wrapper padding.
    assert_eq!(
        estimate(3),
        px(8.0 + 8.0 + MarkdownMetrics::BODY.line_height * 2.0 + MarkdownMetrics::BODY.block_gap + 8.0)
    );

    // Terminal ResponseFooter has pt(0), 27px footer, pb(22).
    assert_eq!(estimate(4), px(27.0 + 22.0));
}

#[gpui::test]
fn one_click_outside_the_composer_leaves_the_field_unfocused(cx: &mut gpui::TestAppContext) {
    use super::composer::composer_card;
    use crate::input::ComposerInput;
    use gpui::{Context, Entity, FocusHandle, Render, Window, div, prelude::*};

    struct Harness {
        composer: Entity<ComposerInput>,
        transcript: FocusHandle,
        button: FocusHandle,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .items_start()
                .child(
                    composer_card(self.composer.read(cx).focus(), &self.transcript)
                        .w(px(300.))
                        .p(px(10.))
                        .child(self.composer.clone()),
                )
                .child(div().size(px(40.)).track_focus(&self.transcript))
                .child(div().size(px(40.)).track_focus(&self.button))
        }
    }

    cx.update(crate::input::init);
    let (view, cx) = cx.add_window_view(|window, cx| {
        // Mirror Raku's fallback when a focused surface disappears.
        cx.on_focus_lost(window, |this: &mut Harness, window, cx| {
            window.focus(&this.composer.read(cx).focus(), cx);
        })
        .detach();
        Harness {
            composer: cx.new(|cx| ComposerInput::new(window, cx)),
            transcript: cx.focus_handle(),
            button: cx.focus_handle(),
        }
    });
    let (field, transcript, button) = cx.read_entity(&view, |view, cx| {
        (
            view.composer.read(cx).focus(),
            view.transcript.clone(),
            view.button.clone(),
        )
    });
    cx.update(|window, cx| window.focus(&field, cx));
    cx.run_until_parked();

    // Click the blank margin beyond the card, transcript and button.
    cx.simulate_click(gpui::point(px(400.), px(5.)), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.update(|window, _| !field.is_focused(window)));
    assert!(cx.update(|window, _| transcript.is_focused(window)));

    cx.simulate_click(gpui::point(px(5.), px(5.)), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.update(|window, _| field.is_focused(window)));

    cx.simulate_click(gpui::point(px(350.), px(5.)), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.update(|window, _| button.is_focused(window)));
}

#[gpui::test]
fn bottom_aligned_list_with_size_hints_preserves_extent_and_reaches_top(
    cx: &mut gpui::TestAppContext,
) {
    use gpui::{IntoElement as _, ParentElement as _, Styled as _};

    struct HintedListHarness {
        list_state: ListState,
    }

    impl gpui::Render for HintedListHarness {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            gpui::div()
                .w(px(320.0))
                .h(px(240.0))
                .child(
                    gpui::list(self.list_state.clone(), |_, _, _| {
                        gpui::div().w_full().h(px(80.0)).into_any_element()
                    })
                    .size_full(),
                )
        }
    }

    let list_state = ListState::new(0, ListAlignment::Bottom, px(120.0));
    list_state.reset(40);
    list_state.set_size_hints(0..40, (0..40).map(|_| Some(px(80.0))));

    let (harness, cx) = cx.add_window_view(|_, _| HintedListHarness {
        list_state: list_state.clone(),
    });
    cx.run_until_parked();

    // Total content is 40 * 80 = 3200px in a 240px viewport => max_offset = 2960px immediately,
    // even though only the bottom rows and overdraw were measured.
    let max_offset = list_state.max_offset_for_scrollbar().y;
    assert_eq!(max_offset, px(2960.0));
    assert_eq!(list_state.scroll_px_offset_for_scrollbar().y, -px(2960.0));

    // Scrolling all the way to the top via scrollbar offset must reach item 0.
    harness.update(cx, |view, cx| {
        view.list_state
            .set_offset_from_scrollbar(gpui::point(Pixels::ZERO, Pixels::ZERO));
        cx.notify();
    });
    cx.run_until_parked();

    assert_eq!(list_state.logical_scroll_top().item_ix, 0);
    assert_eq!(list_state.scroll_px_offset_for_scrollbar().y, Pixels::ZERO);
}
