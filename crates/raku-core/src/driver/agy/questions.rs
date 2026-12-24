//! ACP `elicitation/create` forms from `agy acp`.
//!
//! agy's `ask_question` tool arrives as one form whose fields are `q1`, `q2`,
//! …: options are numbered `const`s titled with the option text, and each
//! question carries a sibling `q1_other` field for a written answer. Shown
//! literally that would be a list of numbers plus an extra "Other" question,
//! so it is folded into Raku's own question shape here. Any other form (an MCP
//! server's elicitation) goes through the shared MCP translation.

use serde_json::{Map, Value, json};

use super::super::mcp_elicitation;
use crate::model::{UserInputAnswer, UserInputOption, UserInputQuestion};

const OTHER_SUFFIX: &str = "_other";

/// The questions to show for a form, with the request to keep until it is
/// answered. `None` when Raku cannot express the form.
pub(super) fn build_pending(params: &Value) -> Option<(Vec<UserInputQuestion>, Value)> {
    if let Some(fields) = ask_question_fields(params) {
        let questions = fields
            .iter()
            .enumerate()
            .map(|(index, field)| field.question(index, params))
            .collect();
        return Some((questions, params.clone()));
    }
    mcp_elicitation::build_pending(params)
}

/// The ACP result for the user's answers; no answers at all is a dismissal.
pub(super) fn response(params: &Value, answers: &[UserInputAnswer]) -> Value {
    let Some(fields) = ask_question_fields(params) else {
        return mcp_elicitation::elicitation_response(params, answers);
    };
    if answers.is_empty() {
        return cancelled();
    }
    let mut content = Map::new();
    for field in &fields {
        let Some(answer) = answers.iter().find(|answer| answer.question_id == field.id) else {
            continue;
        };
        field.write_answer(&answer.answers, &mut content);
    }
    // A question left out of `content` reads as skipped to agy.
    json!({ "action": "accept", "content": content })
}

pub(super) fn cancelled() -> Value {
    json!({ "action": "cancel" })
}

struct AskQuestionField<'a> {
    id: &'a str,
    schema: &'a Value,
    /// `(const, title)` for each option, in the agent's order.
    options: Vec<(&'a str, &'a str)>,
    multi_select: bool,
    /// Name of the sibling field that takes a written answer.
    other: Option<String>,
}

impl AskQuestionField<'_> {
    fn question(&self, index: usize, params: &Value) -> UserInputQuestion {
        let text = self
            .schema
            .get("title")
            .or_else(|| params.get("message"))
            .and_then(Value::as_str)
            .unwrap_or(self.id);
        let required = params
            .pointer("/requestedSchema/required")
            .and_then(Value::as_array)
            .is_some_and(|names| names.iter().any(|name| name.as_str() == Some(self.id)));
        UserInputQuestion {
            id: self.id.to_owned(),
            header: format!("Question {}", index + 1),
            question: text.to_owned(),
            options: self
                .options
                .iter()
                .map(|(_, title)| UserInputOption {
                    label: (*title).to_owned(),
                    description: None,
                })
                .collect(),
            multi_select: self.multi_select,
            fixed_options: !self.options.is_empty() && self.other.is_none(),
            placeholder: None,
            prefill: None,
            prefilled_selections: Vec::new(),
            external_url: None,
            optional: !required,
            secret: false,
        }
    }

    /// Writes chosen options back as their `const`s and anything else as the
    /// written answer.
    fn write_answer(&self, answers: &[String], content: &mut Map<String, Value>) {
        let mut chosen = Vec::new();
        let mut written = Vec::new();
        for answer in answers.iter().filter(|answer| !answer.trim().is_empty()) {
            match self.options.iter().find(|(_, title)| title == answer) {
                Some((value, _)) => chosen.push(json!(value)),
                None => written.push(answer.as_str()),
            }
        }
        if self.multi_select {
            if !chosen.is_empty() {
                content.insert(self.id.to_owned(), Value::Array(chosen));
            }
        } else if let Some(value) = chosen.into_iter().next() {
            content.insert(self.id.to_owned(), value);
        }
        if written.is_empty() {
            return;
        }
        let written = json!(written.join("\n"));
        if let Some(other) = &self.other {
            content.insert(other.clone(), written);
        } else if self.options.is_empty() {
            content.insert(self.id.to_owned(), written);
        }
    }
}

/// The form's questions when it has the exact shape `ask_question` produces.
fn ask_question_fields(params: &Value) -> Option<Vec<AskQuestionField<'_>>> {
    if !matches!(
        params.get("mode").and_then(Value::as_str),
        None | Some("form")
    ) {
        return None;
    }
    let properties = params
        .pointer("/requestedSchema/properties")
        .and_then(Value::as_object)?;
    let mut fields = Vec::new();
    for (name, schema) in properties {
        if let Some(base) = name.strip_suffix(OTHER_SUFFIX) {
            question_number(base)?;
            if !properties.contains_key(base) {
                return None;
            }
            continue;
        }
        let number = question_number(name)?;
        let multi_select = match schema.get("type").and_then(Value::as_str) {
            Some("string") => false,
            Some("array") => true,
            _ => return None,
        };
        let choices = if multi_select {
            schema.pointer("/items/anyOf")
        } else {
            schema.get("oneOf")
        };
        let options = match choices {
            Some(choices) => choices
                .as_array()?
                .iter()
                .map(|choice| {
                    let value = choice.get("const")?.as_str()?;
                    let title = choice.get("title").and_then(Value::as_str);
                    Some((value, title.unwrap_or(value)))
                })
                .collect::<Option<Vec<_>>>()?,
            None if multi_select => return None,
            None => Vec::new(),
        };
        let other = format!("{name}{OTHER_SUFFIX}");
        fields.push((
            number,
            AskQuestionField {
                id: name,
                schema,
                options,
                multi_select,
                other: properties.contains_key(&other).then_some(other),
            },
        ));
    }
    if fields.is_empty() {
        return None;
    }
    // JSON object order is not kept, and `q10` sorts before `q2` as text.
    fields.sort_by_key(|(number, _)| *number);
    Some(fields.into_iter().map(|(_, field)| field).collect())
}

fn question_number(name: &str) -> Option<u32> {
    name.strip_prefix('q')?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form() -> Value {
        let samples: Value =
            serde_json::from_str(include_str!("../fixtures/agy_acp_samples.json")).unwrap();
        samples["elicitation_create"]["params"].clone()
    }

    fn answer(id: &str, values: &[&str]) -> UserInputAnswer {
        UserInputAnswer {
            question_id: id.into(),
            answers: values.iter().map(|value| (*value).to_owned()).collect(),
        }
    }

    #[test]
    fn ask_question_form_shows_option_text_and_folds_in_the_other_field() {
        let (questions, _) = build_pending(&form()).unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].question, "What is your favourite color?");
        assert_eq!(questions[1].question, "Which fruits do you like?");
        let labels = |question: &UserInputQuestion| {
            question
                .options
                .iter()
                .map(|option| option.label.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&questions[0]), ["Red", "Blue"]);
        assert_eq!(labels(&questions[1]), ["Apple", "Pear", "Fig"]);
        assert!(!questions[0].multi_select && questions[1].multi_select);
        assert!(questions.iter().all(|q| !q.fixed_options && q.optional));
    }

    #[test]
    fn answers_return_option_numbers_and_written_text() {
        let form = form();
        assert_eq!(
            response(
                &form,
                &[answer("q1", &["Blue"]), answer("q2", &["Apple", "Fig"])]
            ),
            json!({"action": "accept", "content": {"q1": "2", "q2": ["1", "3"]}})
        );
        assert_eq!(
            response(&form, &[answer("q1", &["teal"]), answer("q2", &["mango"])]),
            json!({"action": "accept", "content": {"q1_other": "teal", "q2_other": "mango"}})
        );
        // A skipped question is left out; a dismissed form is cancelled.
        assert_eq!(
            response(&form, &[answer("q1", &["Red"]), answer("q2", &[])]),
            json!({"action": "accept", "content": {"q1": "1"}})
        );
        assert_eq!(response(&form, &[]), json!({"action": "cancel"}));
    }

    #[test]
    fn questions_keep_numeric_order_past_nine() {
        let properties = (1..=11)
            .map(|n| {
                (
                    format!("q{n}"),
                    json!({"type": "string", "title": n.to_string()}),
                )
            })
            .collect::<Map<_, _>>();
        let params = json!({"mode": "form", "requestedSchema": {"properties": properties}});
        let (questions, _) = build_pending(&params).unwrap();
        let order = questions
            .iter()
            .map(|q| q.question.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11"]
        );
    }

    #[test]
    fn other_forms_use_the_shared_mcp_translation() {
        let params = json!({
            "mode": "form",
            "message": "Pick a project",
            "requestedSchema": {
                "properties": {"project": {"type": "string", "title": "Project"}},
                "required": ["project"]
            }
        });
        let (questions, pending) = build_pending(&params).unwrap();
        assert_eq!(questions[0].id, "project");
        assert!(!questions[0].optional);
        assert_eq!(
            response(&pending, &[answer("project", &["raku"])]),
            json!({"action": "accept", "content": {"project": "raku"}})
        );
        assert!(build_pending(&json!({"mode": "unknown"})).is_none());
    }
}
