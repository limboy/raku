//! MCP form/URL elicitations over Claude's stream-json control channel.

use super::*;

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
    if !publish_request(request_id, request, events, &state.pending_user_inputs) {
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

fn publish_request(
    request_id: &str,
    request: &Value,
    events: &DriverEventSender,
    pending_inputs: &Mutex<HashMap<String, Value>>,
) -> bool {
    let Some(questions) = questions(request) else {
        return false;
    };
    let mut pending = request.clone();
    if questions.len() == 1
        && questions[0].id == "action"
        && questions[0].options.len() == 2
        && (request.get("mode").and_then(Value::as_str) == Some("url")
            || request
                .pointer("/requested_schema/properties")
                .and_then(Value::as_object)
                .is_none_or(|properties| properties.is_empty()))
    {
        pending["_raku_accept_label"] = json!(questions[0].options[0].label);
        pending["_raku_decline_label"] = json!(questions[0].options[1].label);
    }
    pending_inputs.lock().insert(request_id.to_owned(), pending);
    let _ = events.send(DriverEvent::UserInputRequested {
        request_id: request_id.to_owned(),
        questions,
        delivery: UserInputDelivery::CancellableRequest,
    });
    true
}

pub(super) fn retry_elicitation(
    request_id: &str,
    request: &Value,
    answers: &[UserInputAnswer],
    events: &DriverEventSender,
    pending_inputs: &Mutex<HashMap<String, Value>>,
) -> bool {
    let mut request = request.clone();
    if let Some(properties) = request
        .pointer_mut("/requested_schema/properties")
        .and_then(Value::as_object_mut)
    {
        for (name, property) in properties {
            let Some(property) = property.as_object_mut() else {
                continue;
            };
            let submitted = answers
                .iter()
                .find(|answer| &answer.question_id == name)
                .map(|answer| {
                    answer
                        .answers
                        .iter()
                        .filter(|value| !value.is_empty())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if submitted.is_empty() {
                property.remove("default");
            } else if property.get("type").and_then(Value::as_str) == Some("array") {
                property.insert("default".into(), json!(submitted));
            } else {
                property.insert("default".into(), json!(submitted[0]));
            }
        }
    }
    let _ = events.send(DriverEvent::ExtensionNotice {
        level: crate::model::NoticeLevel::Warning,
        message: tr!("errors.claude_mcp_answer_invalid"),
    });
    publish_request(request_id, &request, events, pending_inputs)
}

fn questions(request: &Value) -> Option<Vec<UserInputQuestion>> {
    let message = request
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Provide the requested information");
    let header = request
        .get("title")
        .or_else(|| request.get("mcp_server_name"))
        .and_then(Value::as_str)
        .unwrap_or("MCP");
    if request.get("mode").and_then(Value::as_str) == Some("url") {
        let url = request.get("url").and_then(Value::as_str)?;
        let parsed = url::Url::parse(url).ok()?;
        if !matches!(parsed.scheme(), "https" | "http") {
            return None;
        }
        return Some(confirmation(message, header, Some(url.to_owned())));
    }
    let schema = request
        .get("requested_schema")
        .filter(|schema| schema.is_object())?;
    let empty = serde_json::Map::new();
    let properties = match schema.get("properties") {
        Some(properties) => properties.as_object()?,
        None => &empty,
    };
    if properties.is_empty() {
        return Some(confirmation(message, header, None));
    }
    let mut names = request
        .get("property_order")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|name| properties.contains_key(*name))
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    names.retain(|name| seen.insert(*name));
    names.extend(
        properties
            .keys()
            .map(String::as_str)
            .filter(|name| seen.insert(*name)),
    );
    let mut questions = Vec::new();
    for name in names {
        let property = &properties[name];
        if !property.is_object() {
            return None;
        }
        let kind = property
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("string");
        if !matches!(kind, "string" | "number" | "integer" | "boolean" | "array") {
            return None;
        }
        let multi_select = kind == "array";
        let enum_schema = if multi_select {
            property.get("items")?
        } else {
            property
        };
        if multi_select && enum_schema.get("type").and_then(Value::as_str) != Some("string") {
            return None;
        }
        let enums = enum_schema.get("enum").and_then(Value::as_array);
        let titled_enums = enum_schema
            .get("oneOf")
            .or_else(|| enum_schema.get("anyOf"))
            .and_then(Value::as_array);
        if multi_select && enums.is_none() && titled_enums.is_none() {
            return None;
        }
        let mut options = Vec::new();
        for (index, value) in enums.into_iter().flatten().enumerate() {
            // Keep wire enum values as labels: responses must not send a
            // display title in place of the schema's actual value.
            let label = scalar_label(value)?;
            let description = enum_schema
                .get("enumNames")
                .and_then(Value::as_array)
                .and_then(|names| names.get(index))
                .and_then(Value::as_str)
                .map(str::to_owned);
            options.push(UserInputOption { label, description });
        }
        for entry in titled_enums.into_iter().flatten() {
            options.push(UserInputOption {
                label: scalar_label(entry.get("const")?)?,
                description: entry
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
        if kind == "boolean" && options.is_empty() {
            options = ["true", "false"]
                .into_iter()
                .map(|label| UserInputOption {
                    label: label.into(),
                    description: None,
                })
                .collect();
        }
        let title = property
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(name);
        let description = property.get("description").and_then(Value::as_str);
        let text = match description {
            Some(description) => format!("{message}\n\n{title}\n{description}"),
            None => format!("{message}\n\n{title}"),
        };
        let (prefill, prefilled_selections) = if options.is_empty() {
            (
                property.get("default").and_then(scalar_label),
                Vec::new(),
            )
        } else if multi_select {
            let mut seen_defaults = HashSet::new();
            let defaults = property
                .get("default")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(scalar_label)
                .filter(|label| {
                    options.iter().any(|option| option.label == *label)
                        && seen_defaults.insert(label.clone())
                })
                .collect();
            (None, defaults)
        } else {
            let default_label = property.get("default").and_then(|default| {
                if let Some(label) = scalar_label(default)
                    && options.iter().any(|option| option.label == label)
                {
                    return Some(label);
                }
                default.as_f64().and_then(|target| {
                    options.iter().find_map(|option| {
                        option
                            .label
                            .parse::<f64>()
                            .ok()
                            .filter(|candidate| *candidate == target)
                            .map(|_| option.label.clone())
                    })
                })
            });
            (None, default_label.into_iter().collect())
        };
        questions.push(UserInputQuestion {
            id: name.to_owned(),
            header: header.to_owned(),
            question: text,
            fixed_options: !options.is_empty(),
            options,
            multi_select,
            placeholder: property
                .get("format")
                .and_then(Value::as_str)
                .map(str::to_owned),
            prefill,
            prefilled_selections,
            external_url: None,
            optional: !schema
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|required| required.as_str() == Some(name))),
        });
    }
    Some(questions)
}

fn confirmation(
    message: &str,
    header: &str,
    external_url: Option<String>,
) -> Vec<UserInputQuestion> {
    vec![UserInputQuestion {
        id: "action".into(),
        header: header.into(),
        question: message.to_owned(),
        options: vec![
            UserInputOption {
                label: tr!("user_input.elicitation_continue"),
                description: external_url
                    .as_ref()
                    .map(|_| tr!("user_input.elicitation_url_completed")),
            },
            UserInputOption {
                label: tr!("user_input.elicitation_decline"),
                description: None,
            },
        ],
        multi_select: false,
        fixed_options: true,
        placeholder: None,
        prefill: None,
        prefilled_selections: Vec::new(),
        external_url,
        optional: false,
    }]
}

fn scalar_label(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        _ => None,
    }
}

pub(super) fn elicitation_response(request: &Value, answers: &[UserInputAnswer]) -> Value {
    if answers.is_empty() {
        return json!({"action": "cancel"});
    }
    let url_mode = request.get("mode").and_then(Value::as_str) == Some("url");
    if url_mode
        || request.get("requested_schema").is_some_and(|schema| {
            schema
                .get("properties")
                .and_then(Value::as_object)
                .is_none_or(|properties| properties.is_empty())
        })
    {
        let answer = answers
            .iter()
            .find(|answer| answer.question_id == "action")
            .and_then(|answer| answer.answers.first())
            .map(String::as_str);
        let accept = request
            .get("_raku_accept_label")
            .and_then(Value::as_str)
            .unwrap_or("Continue");
        let decline = request
            .get("_raku_decline_label")
            .and_then(Value::as_str)
            .unwrap_or("Decline");
        return if answer == Some(accept) {
            if url_mode {
                json!({"action": "accept"})
            } else {
                json!({"action":"accept","content":{}})
            }
        } else if answer == Some(decline) {
            json!({"action": "decline"})
        } else {
            json!({"action": "cancel"})
        };
    }
    let Some(schema) = request.get("requested_schema") else {
        return json!({"action": "cancel"});
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return json!({"action": "cancel"});
    };
    let required = schema.get("required").and_then(Value::as_array);
    let mut content = serde_json::Map::new();
    for (name, property) in properties {
        let values = answers
            .iter()
            .find(|answer| &answer.question_id == name)
            .map(|answer| answer.answers.as_slice())
            .unwrap_or_default();
        if values.is_empty() || values.iter().all(|value| value.is_empty()) {
            if required.is_some_and(|names| names.iter().any(|value| value.as_str() == Some(name)))
            {
                return json!({"action": "cancel"});
            }
            continue;
        }
        let Some(value) = property_value(property, values) else {
            return json!({"action": "cancel"});
        };
        content.insert(name.clone(), value);
    }
    json!({"action": "accept", "content": content})
}

fn json_values_equal(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    if (a.is_f64() || b.is_f64())
        && let (Some(left), Some(right)) = (a.as_f64(), b.as_f64())
    {
        return left == right;
    }
    false
}

fn property_value(property: &Value, values: &[String]) -> Option<Value> {
    let kind = property
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("string");
    let first = values.first()?;
    let trimmed = first.trim();
    let mut value = match kind {
        "string" => json!(first),
        "boolean" => json!(trimmed.parse::<bool>().ok()?),
        "integer" => json!(trimmed.parse::<i64>().ok()?),
        "number" => Value::Number(serde_json::Number::from_f64(trimmed.parse::<f64>().ok()?)?),
        "array" => {
            let items = property.get("items")?;
            if property
                .get("minItems")
                .and_then(Value::as_u64)
                .is_some_and(|min| values.len() < min as usize)
                || property
                    .get("maxItems")
                    .and_then(Value::as_u64)
                    .is_some_and(|max| values.len() > max as usize)
            {
                return None;
            }
            return Some(Value::Array(
                values
                    .iter()
                    .map(|value| property_value(items, std::slice::from_ref(value)))
                    .collect::<Option<Vec<_>>>()?,
            ));
        }
        _ => return None,
    };
    if let Some(number) = value.as_f64()
        && (property
            .get("minimum")
            .and_then(Value::as_f64)
            .is_some_and(|min| number < min)
            || property
                .get("maximum")
                .and_then(Value::as_f64)
                .is_some_and(|max| number > max))
    {
        return None;
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if property
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|min| length < min)
            || property
                .get("maxLength")
                .and_then(Value::as_u64)
                .is_some_and(|max| length > max)
        {
            return None;
        }
    }
    if let Some(enums) = property.get("enum").and_then(Value::as_array) {
        let matched = enums.iter().find(|entry| json_values_equal(entry, &value))?;
        value = matched.clone();
    }
    if let Some(enums) = property
        .get("oneOf")
        .or_else(|| property.get("anyOf"))
        .and_then(Value::as_array)
    {
        let matched = enums
            .iter()
            .filter_map(|entry| entry.get("const"))
            .find(|entry| json_values_equal(entry, &value))?;
        value = matched.clone();
    }
    Some(value)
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
