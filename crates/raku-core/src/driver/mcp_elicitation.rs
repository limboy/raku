//! Shared MCP 2025-11-25 form and URL elicitation translation.

use std::collections::{HashMap, HashSet};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::model::{
    DriverEvent, NoticeLevel, UserInputAnswer, UserInputDelivery, UserInputOption,
    UserInputQuestion,
};

use super::DriverEventSender;

pub(crate) fn is_url_mode(request: &Value) -> bool {
    request.get("mode").and_then(Value::as_str) == Some("url")
}

pub(crate) fn requested_schema(request: &Value) -> Option<&Value> {
    request
        .get("requested_schema")
        .or_else(|| request.get("requestedSchema"))
        .filter(|schema| schema.is_object())
}

fn requested_schema_mut(request: &mut Value) -> Option<&mut Value> {
    if request.get("requested_schema").is_some() {
        request.get_mut("requested_schema")
    } else {
        request.get_mut("requestedSchema")
    }
    .filter(|schema| schema.is_object())
}

pub(crate) fn build_pending(request: &Value) -> Option<(Vec<UserInputQuestion>, Value)> {
    let questions = questions(request)?;
    let mut pending = request.clone();
    if questions.len() == 1
        && questions[0].id == "action"
        && questions[0].options.len() == 2
        && (is_url_mode(request)
            || requested_schema(request)
                .and_then(|schema| schema.get("properties"))
                .and_then(Value::as_object)
                .is_none_or(|properties| properties.is_empty()))
    {
        pending["_raku_accept_label"] = json!(questions[0].options[0].label);
        pending["_raku_decline_label"] = json!(questions[0].options[1].label);
    }
    Some((questions, pending))
}

pub(crate) fn prepare_pending(
    request_id: &str,
    request: &Value,
    events: &DriverEventSender,
    pending_inputs: &Mutex<HashMap<String, Value>>,
) -> bool {
    let Some((questions, pending)) = build_pending(request) else {
        return false;
    };
    pending_inputs.lock().insert(request_id.to_owned(), pending);
    let _ = events.send(DriverEvent::UserInputRequested {
        request_id: request_id.to_owned(),
        questions,
        delivery: UserInputDelivery::CancellableRequest,
    });
    true
}

#[allow(dead_code)]
pub(crate) fn retry_pending(
    request_id: &str,
    request: &Value,
    answers: &[UserInputAnswer],
    notice: String,
    events: &DriverEventSender,
    pending_inputs: &Mutex<HashMap<String, Value>>,
) -> bool {
    let mut request = request.clone();
    if let Some(properties) = requested_schema_mut(&mut request)
        .and_then(|schema| schema.get_mut("properties"))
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
        level: NoticeLevel::Warning,
        message: notice,
    });
    prepare_pending(request_id, &request, events, pending_inputs)
}

pub(crate) fn questions(request: &Value) -> Option<Vec<UserInputQuestion>> {
    let message = request
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Provide the requested information");
    let header = request
        .get("title")
        .or_else(|| request.get("mcp_server_name"))
        .or_else(|| request.get("serverName"))
        .and_then(Value::as_str)
        .unwrap_or("MCP");
    match request.get("mode").and_then(Value::as_str) {
        Some("url") => {
            let url = request.get("url").and_then(Value::as_str)?;
            let parsed = url::Url::parse(url).ok()?;
            if !matches!(parsed.scheme(), "https" | "http") {
                return None;
            }
            return Some(confirmation(message, header, Some(url.to_owned())));
        }
        None | Some("form" | "openai/form" | "openaiForm") => {}
        Some(_) => return None,
    }
    let schema = requested_schema(request)?;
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
        .or_else(|| request.get("propertyOrder"))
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
            secret: false,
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
        secret: false,
    }]
}

fn scalar_label(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
        _ => None,
    }
}

pub(crate) fn elicitation_response(request: &Value, answers: &[UserInputAnswer]) -> Value {
    if answers.is_empty() {
        return json!({"action": "cancel"});
    }
    let url_mode = is_url_mode(request);
    if url_mode
        || requested_schema(request).is_some_and(|schema| {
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
                json!({"action": "accept", "content": {}})
            }
        } else if answer == Some(decline) {
            json!({"action": "decline"})
        } else {
            json!({"action": "cancel"})
        };
    }
    let Some(schema) = requested_schema(request) else {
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

pub(super) fn property_value(property: &Value, values: &[String]) -> Option<Value> {
    property_value_inner(property, values)
}

fn property_value_inner(property: &Value, values: &[String]) -> Option<Value> {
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
                    .map(|value| property_value_inner(items, std::slice::from_ref(value)))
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
    fn supports_codex_camel_case_form_and_url_elicitations_and_rejects_user_verification() {
        let form = json!({
            "threadId": "thread-1",
            "turnId": "turn-1",
            "serverName": "jira",
            "mode": "form",
            "message": "Select project",
            "propertyOrder": ["count", "project"],
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string", "title": "Project"},
                    "count": {"type": "integer", "default": 5}
                },
                "required": ["project"]
            }
        });
        let qs = questions(&form).unwrap();
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0].id, "count");
        assert_eq!(qs[0].header, "jira");
        assert!(qs[0].optional);
        assert_eq!(qs[1].id, "project");
        assert!(!qs[1].optional);
        let response = elicitation_response(
            &form,
            &[UserInputAnswer {
                question_id: "project".into(),
                answers: vec!["RAKU".into()],
            }],
        );
        assert_eq!(
            response,
            json!({"action": "accept", "content": {"project": "RAKU"}})
        );

        let url = json!({
            "serverName": "github",
            "mode": "url",
            "message": "Sign in",
            "url": "https://github.com/login/device",
            "elicitationId": "elicit-1"
        });
        let url_qs = questions(&url).unwrap();
        assert_eq!(
            url_qs[0].external_url.as_deref(),
            Some("https://github.com/login/device")
        );

        let unsupported = json!({
            "serverName": "auth",
            "mode": "openai/userVerification",
            "title": "Verify",
            "description": "Tap security key",
            "challenge": "abc"
        });
        assert!(questions(&unsupported).is_none());
    }
}
