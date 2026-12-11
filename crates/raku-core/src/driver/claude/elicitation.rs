//! MCP form/URL elicitations over Claude's stream-json control channel.

use super::*;
use super::super::mcp_elicitation;
#[cfg(test)]
use super::super::mcp_elicitation::{property_value, questions};

pub(super) fn request_elicitation(
    value: &Value,
    events: &DriverEventSender,
    commands: &Sender<CommandMessage>,
    state: &ClaudeStreamState,
) -> bool {
    let Some(request) = value
        .get("request")
        .filter(|request| request.get("subtype").and_then(Value::as_str) == Some("elicitation"))
    else {
        return false;
    };
    let Some(request_id) = value.get("request_id").and_then(Value::as_str) else {
        return true;
    };
    if !mcp_elicitation::prepare_pending(request_id, request, events, &state.pending_user_inputs) {
        // Unsupported/malformed schemas must settle rather than deadlock the
        // MCP tool or pretend the user supplied values the UI cannot express.
        let _ = commands.send(CommandMessage::Raw(json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": {"action": "cancel"}}
        })));
        let _ = events.send(DriverEvent::ExtensionNotice {
            level: crate::model::NoticeLevel::Warning,
            message: tr!("errors.claude_mcp_form_unsupported"),
        });
        return true;
    }
    true
}

pub(super) fn retry_elicitation(
    request_id: &str,
    request: &Value,
    answers: &[UserInputAnswer],
    events: &DriverEventSender,
    pending_inputs: &Mutex<HashMap<String, Value>>,
) -> bool {
    mcp_elicitation::retry_pending(
        request_id,
        request,
        answers,
        tr!("errors.claude_mcp_answer_invalid"),
        events,
        pending_inputs,
    )
}

pub(super) fn elicitation_response(request: &Value, answers: &[UserInputAnswer]) -> Value {
    mcp_elicitation::elicitation_response(request, answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_preserve_server_order_and_return_typed_wire_values() {
        let request = json!({"message": "Configure search", "requested_schema": {"properties": {
            "limit": {"type": "integer", "default": 3},
            "enabled": {"type": "boolean"},
            "tags": {"type": "array", "items": {"type": "string", "enum": ["a", "b"]}}
        }, "required": ["limit"]}, "property_order": ["tags", "enabled", "limit", "tags", "unknown"]});
        let form = questions(&request).unwrap();
        assert_eq!(
            form.iter()
                .map(|question| question.id.as_str())
                .collect::<Vec<_>>(),
            ["tags", "enabled", "limit"]
        );
        assert!(form[0].multi_select && form[0].fixed_options);
        assert_eq!(form[2].prefill.as_deref(), Some("3"));
        let answers = [
            ("limit", vec!["4"]),
            ("enabled", vec!["false"]),
            ("tags", vec!["b", "a"]),
        ]
        .into_iter()
        .map(|(id, values)| UserInputAnswer {
            question_id: id.into(),
            answers: values.into_iter().map(str::to_owned).collect(),
        })
        .collect::<Vec<_>>();
        assert_eq!(
            elicitation_response(&request, &answers),
            json!({"action": "accept", "content": {"limit": 4, "enabled": false, "tags": ["b", "a"]}})
        );
        assert_eq!(
            elicitation_response(&request, &[]),
            json!({"action": "cancel"})
        );
        assert!(property_value(&json!({"type":"integer"}), &["wrong".into()]).is_none());
        assert!(property_value(&json!({"type":"string","enum":["a"]}), &["b".into()]).is_none());
    }

    #[test]
    fn url_requests_require_a_user_answer_and_support_decline() {
        let request = json!({"mode":"url","message":"Sign in","url":"https://example.com/auth"});
        let form = questions(&request).unwrap();
        assert_eq!(
            form[0].external_url.as_deref(),
            Some("https://example.com/auth")
        );
        assert!(form[0].fixed_options);
        for (label, action) in [("Continue", "accept"), ("Decline", "decline")] {
            assert_eq!(
                elicitation_response(
                    &request,
                    &[UserInputAnswer {
                        question_id: "action".into(),
                        answers: vec![label.into()]
                    }]
                ),
                json!({"action":action})
            );
        }
        assert!(questions(&json!({"mode":"url","url":"javascript:alert(1)"})).is_none());
    }

    #[test]
    fn titled_choices_optional_fields_and_empty_forms_are_supported() {
        let request = json!({"requested_schema":{"type":"object","properties":{
            "choice":{"type":"string","oneOf":[{"const":"a","title":"First option"}]}
        }}});
        let form = questions(&request).unwrap();
        assert!(form[0].optional);
        assert_eq!(form[0].options[0].label, "a");
        assert_eq!(
            form[0].options[0].description.as_deref(),
            Some("First option")
        );
        assert_eq!(
            elicitation_response(
                &request,
                &[UserInputAnswer {
                    question_id: "choice".into(),
                    answers: Vec::new()
                }]
            ),
            json!({"action":"accept","content":{}})
        );
        let empty = json!({"message":"Confirm connection","requested_schema":{"type":"object"}});
        assert_eq!(questions(&empty).unwrap().len(), 1);
        assert_eq!(
            elicitation_response(
                &empty,
                &[UserInputAnswer {
                    question_id: "action".into(),
                    answers: vec!["Continue".into()]
                }]
            ),
            json!({"action":"accept","content":{}})
        );
    }

    #[test]
    fn invalid_typed_answers_keep_the_form_open_for_correction() {
        let request = json!({"requested_schema":{"properties":{"limit":{"type":"integer","minimum":1,"maximum":10}},"required":["limit"]}});
        let answers = [UserInputAnswer {
            question_id: "limit".into(),
            answers: vec!["20".into()],
        }];
        assert_eq!(
            elicitation_response(&request, &answers),
            json!({"action":"cancel"})
        );
        let (events, received) = crate::driver::test_event_channel();
        let pending = Mutex::new(HashMap::new());
        assert!(retry_elicitation(
            "form", &request, &answers, &events, &pending
        ));
        let updates = received.try_iter().collect::<Vec<_>>();
        assert!(matches!(updates[0], DriverEvent::ExtensionNotice { .. }));
        assert!(
            matches!(&updates[1],DriverEvent::UserInputRequested {questions,..} if questions[0].prefill.as_deref() == Some("20"))
        );
        assert!(pending.lock().contains_key("form"));
    }

    #[test]
    fn fixed_option_defaults_and_retry_preserve_multi_select_and_cleared_optionals() {
        let request = json!({
            "requested_schema": {
                "properties": {
                    "enabled": {"type": "boolean", "default": true},
                    "tags": {
                        "type": "array",
                        "items": {"type": "string", "enum": ["a", "b", "c"]},
                        "default": ["a", "c"]
                    },
                    "note": {"type": "string", "default": "initial"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 10}
                },
                "required": ["limit"]
            }
        });
        let form = questions(&request).unwrap();
        let find = |id| form.iter().find(|q| q.id == id).unwrap();
        assert_eq!(find("enabled").prefill, None);
        assert_eq!(find("enabled").prefilled_selections, vec!["true"]);
        assert_eq!(find("tags").prefill, None);
        assert_eq!(find("tags").prefilled_selections, vec!["a", "c"]);
        assert_eq!(find("note").prefill.as_deref(), Some("initial"));

        let answers = vec![
            UserInputAnswer {
                question_id: "enabled".into(),
                answers: vec!["false".into()],
            },
            UserInputAnswer {
                question_id: "tags".into(),
                answers: vec!["b".into(), "c".into()],
            },
            UserInputAnswer {
                question_id: "note".into(),
                answers: Vec::new(),
            },
            UserInputAnswer {
                question_id: "limit".into(),
                answers: vec!["99".into()],
            },
        ];
        let (events, received) = crate::driver::test_event_channel();
        let pending = Mutex::new(HashMap::new());
        assert!(retry_elicitation(
            "form", &request, &answers, &events, &pending
        ));
        let updates = received.try_iter().collect::<Vec<_>>();
        let DriverEvent::UserInputRequested { questions, .. } = &updates[1] else {
            panic!("expected reopened form");
        };
        let find_retry = |id| questions.iter().find(|q| q.id == id).unwrap();
        assert_eq!(find_retry("enabled").prefilled_selections, vec!["false"]);
        assert_eq!(find_retry("enabled").prefill, None);
        assert_eq!(find_retry("tags").prefilled_selections, vec!["b", "c"]);
        assert_eq!(find_retry("tags").prefill, None);
        assert_eq!(find_retry("note").prefill, None);
        assert_eq!(find_retry("limit").prefill.as_deref(), Some("99"));
    }

    #[test]
    fn number_enums_and_whitespace_padded_scalars_are_accepted() {
        let request = json!({
            "requested_schema": {
                "properties": {
                    "scale": {"type": "number", "enum": [1, 2, 3], "default": 2.0},
                    "tier": {"type": "number", "oneOf": [{"const": 5, "title": "Five"}]},
                    "count": {"type": "integer"},
                    "flag": {"type": "boolean"}
                },
                "required": ["scale", "tier", "count", "flag"]
            }
        });
        let form = questions(&request).unwrap();
        let scale = form.iter().find(|q| q.id == "scale").unwrap();
        assert_eq!(scale.prefilled_selections, vec!["2"]);
        let answers = vec![
            UserInputAnswer {
                question_id: "scale".into(),
                answers: vec!["1".into()],
            },
            UserInputAnswer {
                question_id: "tier".into(),
                answers: vec!["5".into()],
            },
            UserInputAnswer {
                question_id: "count".into(),
                answers: vec![" 42 ".into()],
            },
            UserInputAnswer {
                question_id: "flag".into(),
                answers: vec![" true ".into()],
            },
        ];
        assert_eq!(
            elicitation_response(&request, &answers),
            json!({"action": "accept", "content": {"scale": 1, "tier": 5, "count": 42, "flag": true}})
        );
    }
}
