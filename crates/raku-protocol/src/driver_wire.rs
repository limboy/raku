use anyhow::{Context as _, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::WireDriverEvent;
use crate::model::{
    ActivityKind, DriverEvent, PermissionOption, UserInputDelivery, UserInputQuestion,
};

pub fn decode_enum<T: DeserializeOwned>(value: &str) -> anyhow::Result<T> {
    serde_json::from_value(Value::String(value.to_owned()))
        .with_context(|| format!("invalid protocol enum value {value:?}"))
}

pub fn encode_enum<T: Serialize>(value: T) -> anyhow::Result<String> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("protocol enum did not serialize as a string"))
}

pub fn event_to_wire(event: DriverEvent) -> anyhow::Result<WireDriverEvent> {
    let (kind, payload) = match event {
        DriverEvent::RuntimeEventCursorAdvanced(_) => {
            bail!("client-only runtime cursors cannot be sent by the daemon")
        }
        DriverEvent::Connected { provider_cursor } => {
            ("connected", serde_json::to_value(provider_cursor)?)
        }
        DriverEvent::AgentPresetSelected(preset) => {
            ("agentPresetSelected", serde_json::to_value(preset)?)
        }
        DriverEvent::PermissionModeUpdated { mode, plan_mode } => (
            "permissionModeUpdated",
            json!({"mode": mode, "planMode": plan_mode}),
        ),
        DriverEvent::AutoTitleUpdated(title) => ("autoTitleUpdated", serde_json::to_value(title)?),
        DriverEvent::AvailableCommands(commands) => {
            ("availableCommands", serde_json::to_value(commands)?)
        }
        DriverEvent::TurnStarted => ("turnStarted", Value::Null),
        DriverEvent::TurnParked => ("turnParked", Value::Null),
        DriverEvent::TurnOutputReset => ("turnOutputReset", Value::Null),
        DriverEvent::ConversationReset => ("conversationReset", Value::Null),
        DriverEvent::TextDelta(text) => ("textDelta", Value::String(text)),
        DriverEvent::ReasoningDelta(text) => ("reasoningDelta", Value::String(text)),
        DriverEvent::ReasoningStarted { id, timestamp_ms } => (
            "reasoningStarted",
            json!({ "id": id, "timestampMs": timestamp_ms }),
        ),
        DriverEvent::ReasoningBlockDelta { id, delta } => {
            ("reasoningBlockDelta", json!({ "id": id, "delta": delta }))
        }
        DriverEvent::ReasoningCompleted {
            id,
            timestamp_ms,
            content,
        } => (
            "reasoningCompleted",
            json!({ "id": id, "timestampMs": timestamp_ms, "content": content }),
        ),
        DriverEvent::Activity {
            id,
            kind,
            title,
            detail,
            complete,
        } => (
            "activity",
            json!({
                "id": id,
                "kind": kind,
                "title": title,
                "detail": detail,
                "complete": complete,
            }),
        ),
        DriverEvent::CompactionUpdated(compaction) => {
            ("compactionUpdated", serde_json::to_value(compaction)?)
        }
        DriverEvent::RichActivity(activity) => ("richActivity", serde_json::to_value(activity)?),
        DriverEvent::BackgroundWork(work) => ("backgroundWork", serde_json::to_value(work)?),
        DriverEvent::Permission {
            request_id,
            title,
            detail,
            options,
        } => (
            "permission",
            json!({
                "requestId": request_id,
                "title": title,
                "detail": detail,
                "options": options,
            }),
        ),
        DriverEvent::SubagentRequested(request) => {
            ("subagentRequested", serde_json::to_value(request)?)
        }
        DriverEvent::HostToolRequested(request) => {
            ("hostToolRequested", serde_json::to_value(request)?)
        }
        DriverEvent::DaemonToolRequested(_) => {
            anyhow::bail!("daemon tool requests are handled locally and never serialized")
        }
        DriverEvent::PlanProposed { request_id } => {
            ("planProposed", json!({ "requestId": request_id }))
        }
        DriverEvent::UserInputRequested {
            request_id,
            questions,
            delivery,
        } => (
            "userInputRequested",
            json!({
                "requestId": request_id,
                "questions": questions,
                "delivery": delivery,
            }),
        ),
        DriverEvent::RequestResolved { request_id } => {
            ("requestResolved", json!({ "requestId": request_id }))
        }
        DriverEvent::SteerAccepted { message } => ("steerAccepted", json!({ "message": message })),
        DriverEvent::SteerRejected { message, reason } => (
            "steerRejected",
            json!({ "message": message, "reason": reason }),
        ),
        DriverEvent::SteerWithdrawn { message } => {
            ("steerWithdrawn", json!({ "message": message }))
        }
        DriverEvent::SessionCostUpdated(cost) => ("sessionCostUpdated", json!(cost)),
        DriverEvent::ExtensionNotice { level, message } => (
            "extensionNotice",
            json!({ "level": level, "message": message }),
        ),
        DriverEvent::ExtensionStatus { key, text } => {
            ("extensionStatus", json!({ "key": key, "text": text }))
        }
        DriverEvent::UsageUpdated {
            context_tokens,
            context_window,
        } => (
            "usageUpdated",
            json!({
                "contextTokens": context_tokens,
                "contextWindow": context_window,
            }),
        ),
        DriverEvent::PlanUsageUpdated(usage) => ("planUsageUpdated", serde_json::to_value(usage)?),
        DriverEvent::GoalUpdated(goal) => ("goalUpdated", serde_json::to_value(goal)?),
        DriverEvent::LaunchManifest(manifest) => {
            ("launchManifest", serde_json::to_value(manifest)?)
        }
        DriverEvent::PromptInjected(injection) => {
            ("promptInjected", serde_json::to_value(injection)?)
        }
        DriverEvent::RakuToolsUpdated(tools) => ("rakuToolsUpdated", serde_json::to_value(tools)?),
        DriverEvent::ContextBreakdownUpdated(breakdown) => {
            ("contextBreakdownUpdated", serde_json::to_value(breakdown)?)
        }
        DriverEvent::ContextBreakdownFailed(error) => {
            ("contextBreakdownFailed", Value::String(error))
        }
        DriverEvent::PromptSuggestionUpdated {
            completion_token,
            text,
        } => (
            "promptSuggestionUpdated",
            json!({
                "completionToken": completion_token,
                "text": text,
            }),
        ),
        DriverEvent::TurnFinished {
            success,
            summary,
            completion_token,
        } => (
            "turnFinished",
            json!({
                "success": success,
                "summary": summary,
                "completionToken": completion_token,
            }),
        ),
        DriverEvent::Error(error) => ("error", Value::String(error)),
        DriverEvent::ProcessExited => ("processExited", Value::Null),
    };
    Ok(WireDriverEvent::new(kind, payload))
}

pub fn event_from_wire(event: WireDriverEvent) -> anyhow::Result<DriverEvent> {
    let payload = event.payload;
    Ok(match event.kind.as_str() {
        "connected" => DriverEvent::Connected {
            provider_cursor: serde_json::from_value(payload)?,
        },
        "agentPresetSelected" => DriverEvent::AgentPresetSelected(serde_json::from_value(payload)?),
        "permissionModeUpdated" => DriverEvent::PermissionModeUpdated {
            mode: serde_json::from_value(payload.get("mode").cloned().unwrap_or(Value::Null))?,
            plan_mode: payload
                .get("planMode")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "autoTitleUpdated" => DriverEvent::AutoTitleUpdated(serde_json::from_value(payload)?),
        "availableCommands" => DriverEvent::AvailableCommands(serde_json::from_value(payload)?),
        "turnStarted" => DriverEvent::TurnStarted,
        "turnParked" => DriverEvent::TurnParked,
        "turnOutputReset" => DriverEvent::TurnOutputReset,
        "conversationReset" => DriverEvent::ConversationReset,
        "textDelta" => DriverEvent::TextDelta(serde_json::from_value(payload)?),
        "reasoningDelta" => DriverEvent::ReasoningDelta(serde_json::from_value(payload)?),
        "reasoningStarted" => {
            let value: ReasoningLifecycleWire = serde_json::from_value(payload)?;
            DriverEvent::ReasoningStarted {
                id: value.id,
                timestamp_ms: value.timestamp_ms,
            }
        }
        "reasoningBlockDelta" => {
            let value: ReasoningDeltaWire = serde_json::from_value(payload)?;
            DriverEvent::ReasoningBlockDelta {
                id: value.id,
                delta: value.delta,
            }
        }
        "reasoningCompleted" => {
            let value: ReasoningLifecycleWire = serde_json::from_value(payload)?;
            DriverEvent::ReasoningCompleted {
                id: value.id,
                timestamp_ms: value.timestamp_ms,
                content: value.content,
            }
        }
        "activity" => {
            let activity: ActivityWire = serde_json::from_value(payload)?;
            DriverEvent::Activity {
                id: activity.id,
                kind: activity.kind,
                title: activity.title,
                detail: activity.detail,
                complete: activity.complete,
            }
        }
        "compactionUpdated" => DriverEvent::CompactionUpdated(serde_json::from_value(payload)?),
        "richActivity" => DriverEvent::RichActivity(serde_json::from_value(payload)?),
        "backgroundWork" => DriverEvent::BackgroundWork(serde_json::from_value(payload)?),
        "permission" => {
            let permission: PermissionWire = serde_json::from_value(payload)?;
            DriverEvent::Permission {
                request_id: permission.request_id,
                title: permission.title,
                detail: permission.detail,
                options: permission.options,
            }
        }
        "subagentRequested" => DriverEvent::SubagentRequested(serde_json::from_value(payload)?),
        "hostToolRequested" => DriverEvent::HostToolRequested(serde_json::from_value(payload)?),
        "planProposed" => DriverEvent::PlanProposed {
            request_id: payload
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "userInputRequested" => {
            let request: UserInputWire = serde_json::from_value(payload)?;
            DriverEvent::UserInputRequested {
                request_id: request.request_id,
                questions: request.questions,
                delivery: request.delivery,
            }
        }
        "requestResolved" => {
            let resolved: RequestResolvedWire = serde_json::from_value(payload)?;
            DriverEvent::RequestResolved {
                request_id: resolved.request_id,
            }
        }
        "steerAccepted" => {
            let steer: AcceptedSteerWire = serde_json::from_value(payload)?;
            DriverEvent::SteerAccepted {
                message: steer.message,
            }
        }
        "steerRejected" => {
            let steer: RejectedSteerWire = serde_json::from_value(payload)?;
            DriverEvent::SteerRejected {
                message: steer.message,
                reason: steer.reason,
            }
        }
        "steerWithdrawn" => {
            let steer: AcceptedSteerWire = serde_json::from_value(payload)?;
            DriverEvent::SteerWithdrawn {
                message: steer.message,
            }
        }
        "sessionCostUpdated" => DriverEvent::SessionCostUpdated(serde_json::from_value(payload)?),
        "extensionNotice" => {
            let notice: ExtensionNoticeWire = serde_json::from_value(payload)?;
            DriverEvent::ExtensionNotice {
                level: notice.level,
                message: notice.message,
            }
        }
        "extensionStatus" => {
            let status: ExtensionStatusWire = serde_json::from_value(payload)?;
            DriverEvent::ExtensionStatus {
                key: status.key,
                text: status.text,
            }
        }
        "usageUpdated" => {
            let usage: UsageWire = serde_json::from_value(payload)?;
            DriverEvent::UsageUpdated {
                context_tokens: usage.context_tokens,
                context_window: usage.context_window,
            }
        }
        "planUsageUpdated" => DriverEvent::PlanUsageUpdated(serde_json::from_value(payload)?),
        "goalUpdated" => DriverEvent::GoalUpdated(serde_json::from_value(payload)?),
        "launchManifest" => DriverEvent::LaunchManifest(serde_json::from_value(payload)?),
        "promptInjected" => DriverEvent::PromptInjected(serde_json::from_value(payload)?),
        "rakuToolsUpdated" => DriverEvent::RakuToolsUpdated(serde_json::from_value(payload)?),
        "contextBreakdownUpdated" => {
            DriverEvent::ContextBreakdownUpdated(serde_json::from_value(payload)?)
        }
        "contextBreakdownFailed" => {
            DriverEvent::ContextBreakdownFailed(serde_json::from_value(payload)?)
        }
        "promptSuggestionUpdated" => {
            let suggestion: PromptSuggestionWire = serde_json::from_value(payload)?;
            DriverEvent::PromptSuggestionUpdated {
                completion_token: suggestion.completion_token,
                text: suggestion.text,
            }
        }
        "turnFinished" => {
            let finished: TurnFinishedWire = serde_json::from_value(payload)?;
            DriverEvent::TurnFinished {
                success: finished.success,
                summary: finished.summary,
                completion_token: finished.completion_token,
            }
        }
        "error" => DriverEvent::Error(serde_json::from_value(payload)?),
        "processExited" => DriverEvent::ProcessExited,
        kind => bail!("daemon sent an unsupported driver event {kind:?}"),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityWire {
    id: Option<String>,
    kind: ActivityKind,
    title: String,
    detail: Option<String>,
    complete: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReasoningLifecycleWire {
    id: String,
    timestamp_ms: u64,
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize)]
struct ReasoningDeltaWire {
    id: String,
    delta: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionWire {
    request_id: String,
    title: String,
    detail: String,
    options: Vec<PermissionOption>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserInputWire {
    request_id: String,
    questions: Vec<UserInputQuestion>,
    #[serde(default)]
    delivery: UserInputDelivery,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestResolvedWire {
    request_id: String,
}

#[derive(Deserialize)]
struct AcceptedSteerWire {
    message: String,
}

#[derive(Deserialize)]
struct RejectedSteerWire {
    message: String,
    reason: String,
}

#[derive(Deserialize)]
struct ExtensionNoticeWire {
    #[serde(default)]
    level: crate::model::NoticeLevel,
    message: String,
}

#[derive(Deserialize)]
struct ExtensionStatusWire {
    key: String,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageWire {
    context_tokens: Option<u64>,
    context_window: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptSuggestionWire {
    completion_token: u64,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnFinishedWire {
    success: bool,
    summary: Option<String>,
    #[serde(default)]
    completion_token: Option<u64>,
}

#[cfg(test)]
mod tests {
    #[test]
    fn claude_session_control_events_round_trip() {
        use super::{event_from_wire, event_to_wire};
        use crate::model::{DriverEvent, RuntimeMode};
        for event in [
            DriverEvent::PermissionModeUpdated {
                mode: Some(RuntimeMode::Auto),
                plan_mode: false,
            },
            DriverEvent::PermissionModeUpdated {
                mode: None,
                plan_mode: true,
            },
            DriverEvent::ConversationReset,
            DriverEvent::TurnOutputReset,
        ] {
            let expected = event_to_wire(event).unwrap();
            let decoded = event_from_wire(expected.clone()).unwrap();
            let actual = event_to_wire(decoded).unwrap();
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.payload, expected.payload);
        }
    }

    #[test]
    fn compaction_snapshots_roundtrip_without_losing_optional_metadata() {
        use crate::compaction::{CompactionStatus, CompactionTrigger, ContextCompaction};
        let mut item = ContextCompaction::new("native-id", Some(CompactionTrigger::Manual), 1000);
        item.summary = Some("Keep the API stable".into());
        item.before_tokens = Some(120000);
        item.after_tokens = Some(16000);
        item.after_tokens_estimated = true;
        item.finish(CompactionStatus::Completed, 2000);
        let wire = super::event_to_wire(crate::model::DriverEvent::CompactionUpdated(item.clone()))
            .unwrap();
        let decoded = super::event_from_wire(wire).unwrap();
        assert!(
            matches!(decoded, crate::model::DriverEvent::CompactionUpdated(restored) if restored == item)
        );
    }

    use super::*;
    use crate::model::{
        ThreadGoal, ThreadGoalStatus, UserInputDelivery, UserInputOption, UserInputQuestion,
    };

    #[test]
    fn raku_tool_context_round_trips_without_losing_the_definition_or_roster() {
        use crate::context_inspection::{RakuToolContext, RakuToolContextSource};
        let record = RakuToolContext {
            source: RakuToolContextSource::ToolDefinition,
            recorded_at_ms: 42,
            subagents: vec![crate::model::SubagentToolAgent {
                name: "explore".into(),
                description: "Search the code".into(),
            }],
            definitions: Some(vec![
                serde_json::json!({"name": "subagent", "description": "Use explore", "inputSchema": {"type": "object"}}),
            ]),
        };
        let wire = event_to_wire(DriverEvent::RakuToolsUpdated(Box::new(record.clone()))).unwrap();
        let DriverEvent::RakuToolsUpdated(restored) = event_from_wire(wire).unwrap() else {
            panic!("wrong event");
        };
        assert_eq!(*restored, record);
    }

    #[test]
    fn pi_session_events_round_trip_through_the_daemon_wire() {
        use crate::model::NoticeLevel;
        let wire = event_to_wire(DriverEvent::SessionCostUpdated(0.125)).unwrap();
        assert_eq!(wire.kind, "sessionCostUpdated");
        assert!(matches!(
            event_from_wire(wire).unwrap(),
            DriverEvent::SessionCostUpdated(cost) if cost == 0.125
        ));

        let wire = event_to_wire(DriverEvent::SteerWithdrawn {
            message: "redirect".into(),
        })
        .unwrap();
        assert!(matches!(
            event_from_wire(wire).unwrap(),
            DriverEvent::SteerWithdrawn { message } if message == "redirect"
        ));

        let wire = event_to_wire(DriverEvent::ExtensionNotice {
            level: NoticeLevel::Warning,
            message: "Command blocked".into(),
        })
        .unwrap();
        assert_eq!(wire.payload["level"], "warning");
        assert!(matches!(
            event_from_wire(wire).unwrap(),
            DriverEvent::ExtensionNotice { level: NoticeLevel::Warning, message }
                if message == "Command blocked"
        ));

        for text in [Some("Turn 3 running".to_owned()), None] {
            let wire = event_to_wire(DriverEvent::ExtensionStatus {
                key: "my-ext".into(),
                text: text.clone(),
            })
            .unwrap();
            assert!(matches!(
                event_from_wire(wire).unwrap(),
                DriverEvent::ExtensionStatus { key, text: decoded }
                    if key == "my-ext" && decoded == text
            ));
        }
    }

    #[test]
    fn goal_updates_round_trip_through_the_daemon_wire() {
        let wire = event_to_wire(DriverEvent::GoalUpdated(Some(ThreadGoal {
            objective: "Ship the feature".into(),
            status: ThreadGoalStatus::UsageLimited,
            token_budget: Some(50_000),
            tokens_used: 12_500,
            time_used_seconds: 90,
        })))
        .unwrap();
        assert_eq!(wire.kind, "goalUpdated");
        // The status spelling is Codex's own camelCase vocabulary.
        assert_eq!(wire.payload["status"], "usageLimited");

        let DriverEvent::GoalUpdated(Some(goal)) = event_from_wire(wire).unwrap() else {
            panic!("the event changed variants during its wire round trip");
        };
        assert_eq!(goal.objective, "Ship the feature");
        assert_eq!(goal.status, ThreadGoalStatus::UsageLimited);
        assert_eq!(goal.token_budget, Some(50_000));

        let cleared = event_to_wire(DriverEvent::GoalUpdated(None)).unwrap();
        assert!(matches!(
            event_from_wire(cleared).unwrap(),
            DriverEvent::GoalUpdated(None)
        ));
    }

    #[test]
    fn structured_user_input_round_trips_through_the_daemon_wire() {
        let wire = event_to_wire(DriverEvent::UserInputRequested {
            request_id: "request-1".into(),
            questions: vec![
                UserInputQuestion {
                    id: "deployment".into(),
                    header: "Environment".into(),
                    question: "Where should this deploy?".into(),
                    options: vec![UserInputOption {
                        label: "Preview".into(),
                        description: Some("Create a preview deployment".into()),
                    }],
                    multi_select: false,
                    fixed_options: true,
                    placeholder: None,
                    prefill: None,
                    prefilled_selections: Vec::new(),
                    external_url: None,
                    optional: false,
                    secret: true,
                },
                UserInputQuestion {
                    id: "notes".into(),
                    header: "Pi".into(),
                    question: "Edit the message".into(),
                    options: Vec::new(),
                    multi_select: false,
                    fixed_options: false,
                    placeholder: Some("Type notes".into()),
                    prefill: Some("Line 1\nLine 2\n".into()),
                    prefilled_selections: Vec::new(),
                    external_url: None,
                    optional: false,
                    secret: false,
                },
            ],
            delivery: UserInputDelivery::CancellableRequest,
        })
        .unwrap();
        assert_eq!(wire.kind, "userInputRequested");

        let DriverEvent::UserInputRequested {
            request_id,
            questions,
            delivery,
        } = event_from_wire(wire).unwrap()
        else {
            panic!("the event changed variants during its wire round trip");
        };
        assert_eq!(request_id, "request-1");
        assert_eq!(delivery, UserInputDelivery::CancellableRequest);
        assert_eq!(questions[0].id, "deployment");
        assert_eq!(questions[0].options[0].label, "Preview");
        assert!(questions[0].fixed_options);
        assert!(questions[0].secret);
        assert!(!questions[1].fixed_options);
        assert!(!questions[1].secret);
        assert_eq!(questions[1].placeholder.as_deref(), Some("Type notes"));
        assert_eq!(questions[1].prefill.as_deref(), Some("Line 1\nLine 2\n"));

        let resolved_wire = event_to_wire(DriverEvent::RequestResolved {
            request_id: "request-1".into(),
        })
        .unwrap();
        assert_eq!(resolved_wire.kind, "requestResolved");
        assert!(matches!(
            event_from_wire(resolved_wire).unwrap(),
            DriverEvent::RequestResolved { request_id } if request_id == "request-1"
        ));
    }

    #[test]
    fn host_tool_requested_round_trips_through_the_daemon_wire() {
        let req = crate::model::HostToolRequest {
            request_id: "ht-1".into(),
            call_id: Some("call-9".into()),
            tool: crate::model::HostToolKind::BrowserInspect,
            arguments: serde_json::json!({ "action": "list" }),
        };
        let wire = event_to_wire(DriverEvent::HostToolRequested(req.clone())).unwrap();
        assert_eq!(wire.kind, "hostToolRequested");
        let DriverEvent::HostToolRequested(decoded) = event_from_wire(wire).unwrap() else {
            panic!("expected HostToolRequested");
        };
        assert_eq!(decoded.request_id, req.request_id);
        assert_eq!(decoded.call_id, req.call_id);
        assert_eq!(decoded.tool, req.tool);
        assert_eq!(decoded.arguments, req.arguments);
    }

    #[test]
    fn prompt_suggestion_and_turn_finished_token_round_trip() {
        for text in [Some("run the unit tests".to_owned()), None] {
            let wire = event_to_wire(DriverEvent::PromptSuggestionUpdated {
                completion_token: 7,
                text: text.clone(),
            })
            .unwrap();
            assert_eq!(wire.kind, "promptSuggestionUpdated");
            assert_eq!(wire.payload["completionToken"], 7);
            let DriverEvent::PromptSuggestionUpdated {
                completion_token,
                text: decoded,
            } = event_from_wire(wire).unwrap()
            else {
                panic!("expected PromptSuggestionUpdated");
            };
            assert_eq!(completion_token, 7);
            assert_eq!(decoded, text);
        }

        let finished = event_to_wire(DriverEvent::TurnFinished {
            success: true,
            summary: None,
            completion_token: Some(12),
        })
        .unwrap();
        assert_eq!(finished.payload["completionToken"], 12);
        let DriverEvent::TurnFinished {
            success,
            summary,
            completion_token,
        } = event_from_wire(finished).unwrap()
        else {
            panic!("expected TurnFinished");
        };
        assert!(success);
        assert!(summary.is_none());
        assert_eq!(completion_token, Some(12));
    }
}
