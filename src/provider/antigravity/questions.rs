//! agy's `ask_question` form.
//!
//! agy asks through `elicitation/create` when the client offers forms, and
//! otherwise prints the questions as message text and ends the turn. The
//! form has two properties per question: `q<n>`, a select whose titled
//! choices are numbered from "1" (an array when several may be picked), and
//! `q<n>_other`, a free-text answer. It is shown as the shared `user_input`
//! request, which every client renders as question cards.

use serde_json::{json, Map, Value};

pub(in crate::provider) struct QuestionForm {
    questions: Vec<Question>,
}

struct Question {
    id: String,
    text: String,
    multiple: bool,
    /// Value and label of each choice.
    choices: Vec<(String, String)>,
}

impl QuestionForm {
    /// `None` when the elicitation is not entirely made of agy's questions.
    pub(in crate::provider) fn parse(params: &Value) -> Option<Self> {
        let properties = params.pointer("/requestedSchema/properties")?.as_object()?;
        let mut questions = Vec::new();
        for (id, property) in properties {
            if let Some(question) = id.strip_suffix("_other") {
                properties.get(question)?;
                continue;
            }
            let number: u32 = id.strip_prefix('q')?.parse().ok()?;
            properties.get(&other_key(id))?;
            questions.push((number, Question::parse(id, property)?));
        }
        // Property names sort `q10` before `q2`.
        questions.sort_by_key(|(number, _)| *number);
        (!questions.is_empty()).then(|| Self {
            questions: questions
                .into_iter()
                .map(|(_, question)| question)
                .collect(),
        })
    }

    /// The `user_input` request's details.
    pub(in crate::provider) fn details(&self) -> Value {
        let questions: Vec<Value> = self
            .questions
            .iter()
            .map(|question| {
                let options: Vec<Value> = question
                    .choices
                    .iter()
                    .map(|(_, label)| json!({ "label": label }))
                    .collect();
                json!({
                    "id": question.id,
                    "question": question.text,
                    "options": options,
                    "multiSelect": question.multiple,
                    "isOther": true,
                })
            })
            .collect();
        json!({ "questions": questions })
    }

    /// The form content for `user_input` answers, which name choices by
    /// label; any other text is the free-form answer.
    pub(in crate::provider) fn content(&self, data: &Value) -> Value {
        let mut content = Map::new();
        for question in &self.questions {
            let mut picks = Vec::new();
            let mut other = Vec::new();
            let answers = data
                .get("answers")
                .and_then(|answers| answers.get(&question.id))
                .and_then(|answer| answer.get("answers"))
                .and_then(Value::as_array);
            for answer in answers.into_iter().flatten().filter_map(Value::as_str) {
                match question.choices.iter().find(|(_, label)| label == answer) {
                    Some((value, _)) => picks.push(value.as_str()),
                    None => other.push(answer),
                }
            }
            if question.multiple && !picks.is_empty() {
                content.insert(question.id.clone(), json!(picks));
            } else if let Some(pick) = picks.first() {
                content.insert(question.id.clone(), json!(pick));
            }
            if !other.is_empty() {
                content.insert(other_key(&question.id), json!(other.join(", ")));
            }
        }
        Value::Object(content)
    }
}

impl Question {
    fn parse(id: &str, property: &Value) -> Option<Self> {
        let (multiple, choices) = match property.get("type")?.as_str()? {
            "string" => (false, property.get("oneOf")?),
            "array" => (true, property.pointer("/items/anyOf")?),
            _ => return None,
        };
        let text = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
        };
        let choices = choices
            .as_array()?
            .iter()
            .map(|choice| Some((text(choice, "const")?, text(choice, "title")?)))
            .collect::<Option<Vec<_>>>()?;
        (!choices.is_empty()).then_some(Self {
            id: id.to_owned(),
            text: text(property, "title")?,
            multiple,
            choices,
        })
    }
}

fn other_key(id: &str) -> String {
    format!("{id}_other")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(title: &str) -> Value {
        json!({ "type": "string", "title": title,
            "oneOf": [{ "const": "1", "title": "Red" }, { "const": "2", "title": "Blue" }] })
    }

    fn form(properties: Value) -> Option<QuestionForm> {
        QuestionForm::parse(&json!({
            "mode": "form",
            "requestedSchema": { "type": "object", "properties": properties },
        }))
    }

    #[test]
    fn questions_keep_agys_order_past_nine() {
        let other = json!({ "type": "string", "title": "Other" });
        let details = form(json!({
            "q1": select("first"), "q1_other": other,
            "q10": select("tenth"), "q10_other": other,
            "q2": select("second"), "q2_other": other,
        }))
        .unwrap()
        .details();
        let order: Vec<_> = details["questions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|question| question["question"].as_str().unwrap())
            .collect();
        assert_eq!(order, ["first", "second", "tenth"]);
    }

    #[test]
    fn other_forms_are_not_questions() {
        let other = json!({ "type": "string", "title": "Other" });
        assert!(form(json!({})).is_none());
        assert!(form(json!({ "q1": select("no free text") })).is_none());
        assert!(form(json!({ "q1_other": other })).is_none());
        assert!(form(json!({ "q1": { "type": "string" }, "q1_other": other })).is_none());
        assert!(form(json!({
            "q1": select("first"), "q1_other": other, "email": { "type": "string" },
        }))
        .is_none());
    }
}
