//! Tool-server forms and browser requests on the questions card. Each field of a form has
//! one question, in schema order. A browser request has a single confirmation, whose answer
//! never sends the address or any other content back to the server.

use std::iter;
use std::slice;

use serde_json::{Map, Value, json};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::question::{
    QuestionAnswer, QuestionClose, QuestionDefault, QuestionKind, QuestionOption, QuestionPrompt,
    read_typed_flag, read_typed_number,
};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::wire::number::Number;
use sidekicks_contracts::wire::text::NonEmptyText;
use url::Url;

use crate::driver::question_answers::read_question_answer_texts;
use crate::mcp::elicitation_form::option_sets::{
    ElicitationOption, ElicitationOptionSetReading, read_elicitation_field_option_set,
};
use crate::port::question::QuestionReply;
use crate::record_readers::{read_non_empty_string, read_non_empty_text};

pub(crate) mod option_sets;

// 2^63, the first whole number past `i64`; `i64::MAX as f64` rounds up to it.
const PAST_I64_MAX: f64 = 9_223_372_036_854_775_808.0;

// One field of a form, with the question text it is asked by.
struct ElicitationField<'params> {
    name: &'params str,
    property: &'params Value,
    members: &'params Map<String, Value>,
    text: NonEmptyText,
    takes_several_answers: bool,
    is_required: bool,
}

/// Reads one question per form field or a single browser confirmation. Each question names
/// the asking server in its header. The parameters come from untrusted tool-server output.
pub fn read_elicitation_questions(
    params: &Value,
    header: Option<NonEmptyText>,
) -> Vec<QuestionPrompt> {
    read_pages(params, header, |_, _| {})
}

/// Read a provider's form and bind the displayed pages to the wire fields in
/// order. A titled choice sends its underlying value, which the card omits.
pub fn read_provider_elicitation(
    provider: &ProviderId,
    params: &Value,
    server: Option<NonEmptyText>,
) -> (Vec<QuestionPrompt>, Sha256Hex) {
    let mut fields = Vec::new();
    let pages = read_pages(params, server.clone(), |name, choices| {
        let options: Vec<_> = match choices {
            ElicitationOptionSetReading::Read { options } => options
                .iter()
                .map(|option| json!([option.label, option.value]))
                .collect(),
            ElicitationOptionSetReading::Absent | ElicitationOptionSetReading::Dropped { .. } => {
                Vec::new()
            }
        };
        // The page itself already binds the answer type and multiplicity.
        fields.push(json!([name, options]));
    });
    let server = server.map(NonEmptyText::into_string);
    let digest = digest_canonical_json(&json!([provider, server, fields]))
        .expect("a flat list of field and option keys has bounded JSON depth");
    (pages, digest)
}

fn read_pages(
    params: &Value,
    header: Option<NonEmptyText>,
    mut observe: impl FnMut(&str, &ElicitationOptionSetReading),
) -> Vec<QuestionPrompt> {
    let no_members = Map::new();
    let payload = params.as_object().unwrap_or(&no_members);
    let message = read_non_empty_text(payload, "message");
    let fields = read_elicitation_fields(payload);
    if fields.is_empty() {
        let (kind, description, required) = if is_form_mode(payload.get("mode")) {
            (QuestionKind::Text, None, None)
        } else if let Some(address) = browser_address(params) {
            (QuestionKind::Url, Some(address), Some(true))
        } else {
            return Vec::new();
        };
        return message
            .map(|message| QuestionPrompt {
                header,
                text: message,
                kind,
                heading: None,
                description,
                options: Vec::new(),
                several_answers: false,
                secret: false,
                path: false,
                required,
                default: None,
                minimum: None,
                maximum: None,
                step: None,
                unit: None,
                placeholder: None,
            })
            .into_iter()
            .collect();
    }
    fields
        .into_iter()
        .map(|field| {
            let option_set =
                read_elicitation_field_option_set(field.property, field.takes_several_answers);
            observe(field.name, &option_set);
            let default = read_starting_answer(&field, &option_set);
            let kind = read_field_kind(field.members, &option_set);
            let (minimum, maximum) = if kind.is_numeric() {
                read_number_range(field.members)
            } else {
                (None, None)
            };
            let options = match option_set {
                ElicitationOptionSetReading::Read { options } => options
                    .iter()
                    .map(|option| QuestionOption {
                        label: to_non_empty_text(option.label.as_str()),
                        description: None,
                        preview: None,
                    })
                    .collect(),
                ElicitationOptionSetReading::Absent => Vec::new(),
                ElicitationOptionSetReading::Dropped {
                    reason,
                    declared_count,
                } => {
                    tracing::warn!(
                        server = header.as_ref().map(NonEmptyText::as_str),
                        field = field.name,
                        reason,
                        declared_count,
                        "a tool server's choices could not be shown; the field is asked as text"
                    );
                    Vec::new()
                }
            };
            QuestionPrompt {
                header: header.clone(),
                text: field.text,
                kind,
                heading: message.clone(),
                description: None,
                options,
                several_answers: field.takes_several_answers,
                secret: false,
                path: false,
                required: Some(field.is_required),
                default,
                minimum,
                maximum,
                step: None,
                unit: None,
                placeholder: None,
            }
        })
        .collect()
}

/// The form's `content`: each answered field under its own name, a picked label as the value it
/// stands for and typed text as the field's own type. `answers` holds one per question, in the
/// order [`read_elicitation_questions`] asked them; a skipped one leaves the field out.
pub fn compose_elicitation_content(
    params: &Value,
    answers: &[QuestionAnswer],
) -> Map<String, Value> {
    let no_members = Map::new();
    let payload = params.as_object().unwrap_or(&no_members);
    let mut content = Map::new();
    for (index, field) in read_elicitation_fields(payload).iter().enumerate() {
        let option_set =
            read_elicitation_field_option_set(field.property, field.takes_several_answers);
        let mut values = read_question_answer_texts(answers.get(index))
            .into_iter()
            .map(|pick| match &option_set {
                ElicitationOptionSetReading::Read { options } => {
                    let picked = options.iter().find(|option| option.label.as_str() == pick);
                    Value::from(picked.map_or(pick, |option| option.value.as_str()))
                }
                ElicitationOptionSetReading::Absent
                | ElicitationOptionSetReading::Dropped { .. } => {
                    read_typed_answer(field.members, pick)
                }
            });
        let Some(first) = values.next() else {
            continue;
        };
        let answer = if field.takes_several_answers {
            Value::Array(iter::once(first).chain(values).collect())
        } else {
            first
        };
        content.insert(field.name.to_owned(), answer);
    }
    content
}

/// Only an accepted form returns content. A browser confirmation, decline or cancellation
/// returns just the selected action.
pub fn compose_elicitation_result(params: &Value, reply: &QuestionReply) -> Value {
    match reply {
        QuestionReply::Answers(_) if !is_form_mode(params.get("mode")) => {
            json!({"action":"accept"})
        }
        QuestionReply::Answers(answers) => json!({
            "action": "accept",
            "content": compose_elicitation_content(params, answers),
        }),
        QuestionReply::Close(QuestionClose::Declined) => json!({ "action": "decline" }),
        QuestionReply::Close(QuestionClose::Canceled) => json!({ "action": "cancel" }),
    }
}

/// Whether the card can ask this form or show the server's address for explicit consent.
pub fn is_supported_elicitation(params: &Value) -> bool {
    is_form_mode(params.get("mode")) || browser_address(params).is_some()
}

fn browser_address(params: &Value) -> Option<NonEmptyText> {
    if params.get("mode")?.as_str()? != "url" {
        return None;
    }
    let address = Url::parse(params.get("url")?.as_str()?).ok()?;
    if address.scheme() != "https" || !address.username().is_empty() || address.password().is_some()
    {
        return None;
    }
    NonEmptyText::new(address.into())
}

/// The names of the fields [`read_elicitation_questions`] asks of `params`, one per question in
/// the order it asks them, so a field's name gives its question's page; a property that is no
/// object or is asked by nothing is not among them.
pub fn read_elicitation_field_names(params: &Value) -> Vec<&str> {
    params.as_object().map_or_default(|payload| {
        read_elicitation_fields(payload)
            .into_iter()
            .map(|field| field.name)
            .collect()
    })
}

// The fields of a `form` elicitation, one naming no `mode` among them, in the order its schema
// lists its properties; none for any other mode. A field asked by nothing (no title, description,
// name or form message) is left out here, so the questions and the content pair every answer with
// the same field.
fn read_elicitation_fields(payload: &Map<String, Value>) -> Vec<ElicitationField<'_>> {
    if !is_form_mode(payload.get("mode")) {
        return Vec::new();
    }
    let Some(schema) = payload.get("requestedSchema").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required_names = schema.get("required").and_then(Value::as_array);
    let message = read_non_empty_string(payload, "message");
    properties
        .iter()
        .filter_map(|(name, property)| {
            let members = property.as_object()?;
            let text = read_non_empty_string(members, "title")
                .or_else(|| read_non_empty_string(members, "description"))
                .or_else(|| Some(name.as_str()).filter(|field_name| !field_name.is_empty()))
                .or(message)?;
            Some(ElicitationField {
                name: name.as_str(),
                property,
                members,
                text: to_non_empty_text(text),
                takes_several_answers: members.get("type").and_then(Value::as_str) == Some("array"),
                is_required: required_names.is_some_and(|required_names| {
                    required_names
                        .iter()
                        .any(|required| required.as_str() == Some(name.as_str()))
                }),
            })
        })
        .collect()
}

// The answer a field starts from: an option field's preselected value as its option's label, a
// typed field's value as declared. None where the form declares none, or one the card could not
// draw, such as a value that is no option of the field.
fn read_starting_answer(
    field: &ElicitationField<'_>,
    option_set: &ElicitationOptionSetReading,
) -> Option<QuestionDefault> {
    let declared = field.members.get("default")?;
    match option_set {
        ElicitationOptionSetReading::Read { options } => {
            let values = if let Value::Array(values) = declared {
                values.as_slice()
            } else {
                slice::from_ref(declared)
            };
            let labels = values
                .iter()
                .map(|value| read_option_label(options, value))
                .collect::<Option<Vec<NonEmptyText>>>()?;
            if field.takes_several_answers {
                Some(QuestionDefault::Labels(labels))
            } else {
                labels
                    .into_iter()
                    .next()
                    .map(|label| QuestionDefault::Text(label.into_string()))
            }
        }
        ElicitationOptionSetReading::Absent | ElicitationOptionSetReading::Dropped { .. } => {
            match declared {
                Value::Array(values) => values
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .and_then(|text| NonEmptyText::new(text.to_owned()))
                    })
                    .collect::<Option<Vec<NonEmptyText>>>()
                    .map(QuestionDefault::Labels),
                Value::String(text) => Some(QuestionDefault::Text(text.clone())),
                Value::Bool(flag) => Some(QuestionDefault::Flag(*flag)),
                Value::Number(number) => number
                    .as_f64()
                    .and_then(Number::new)
                    .map(QuestionDefault::Number),
                Value::Null | Value::Object(_) => None,
            }
        }
    }
}

// The kind of answer a field takes: a pick where its options could be shown, else what its schema
// type names, text for a string, a dropped option set or no type.
fn read_field_kind(
    members: &Map<String, Value>,
    option_set: &ElicitationOptionSetReading,
) -> QuestionKind {
    if matches!(option_set, ElicitationOptionSetReading::Read { .. }) {
        return QuestionKind::Choice;
    }
    match members.get("type").and_then(Value::as_str) {
        Some("number") => QuestionKind::Number,
        Some("integer") => QuestionKind::Integer,
        Some("boolean") => QuestionKind::Flag,
        Some(_) | None => QuestionKind::Text,
    }
}

// The label of the option whose value is `value`, or `None` when no option has it.
fn read_option_label(options: &[ElicitationOption], value: &Value) -> Option<NonEmptyText> {
    options
        .iter()
        .find(|option| value.as_str() == Some(option.value.as_str()))
        .map(|option| to_non_empty_text(option.label.as_str()))
}

// A number field's bounds, where the form sets them. Bounds that cross bound no number, so both
// are dropped and the field asks unbounded rather than the whole card failing.
fn read_number_range(members: &Map<String, Value>) -> (Option<Number>, Option<Number>) {
    let minimum = read_number_bound(members, "minimum");
    let maximum = read_number_bound(members, "maximum");
    match (minimum, maximum) {
        (Some(minimum), Some(maximum)) if minimum > maximum => (None, None),
        range => range,
    }
}

// A number field's bound, where the form sets one.
fn read_number_bound(members: &Map<String, Value>, bound: &str) -> Option<Number> {
    members.get(bound)?.as_f64().and_then(Number::new)
}

// Typed text as the type the field declares; text that is no such value goes as typed, for the
// server to refuse.
fn read_typed_answer(members: &Map<String, Value>, text: &str) -> Value {
    match members.get("type").and_then(Value::as_str) {
        Some("number" | "integer") => {
            read_typed_number(text).map_or_else(|| Value::from(text), write_number)
        }
        Some("boolean") => read_typed_flag(text).map_or_else(|| Value::from(text), Value::Bool),
        Some(_) | None => Value::from(text),
    }
}

// A finite number as the answer's JSON: a whole one within `i64` is written as an integer literal,
// so an integer field gets an integer.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the number is whole and within i64, so the cast is exact"
)]
fn write_number(number: f64) -> Value {
    if number.fract() == 0.0 && (-PAST_I64_MAX..PAST_I64_MAX).contains(&number) {
        Value::from(number as i64)
    } else {
        Value::from(number)
    }
}

// Whether an elicitation's `mode` names a form: absent, since MCP makes a form's optional, or
// `form`.
fn is_form_mode(mode: Option<&Value>) -> bool {
    mode.is_none_or(|mode| mode.as_str() == Some("form"))
}

// Text a reader already found non-empty, as the contract's non-empty text.
fn to_non_empty_text(text: &str) -> NonEmptyText {
    NonEmptyText::new(text.to_owned()).expect("the text holds at least one character")
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::question::QuestionAnswer;
    use sidekicks_contracts::wire::list::BoundedVec;
    use sidekicks_contracts::wire::text::NonEmptyText;

    use super::{compose_elicitation_content, read_elicitation_questions};

    fn typed(text: &str) -> QuestionAnswer {
        QuestionAnswer::Typed {
            text: NonEmptyText::new(text.to_owned()).unwrap(),
        }
    }

    fn picked(label: &str) -> QuestionAnswer {
        QuestionAnswer::Picked {
            text: None,
            labels: BoundedVec::new(vec![NonEmptyText::new(label.to_owned()).unwrap()]).unwrap(),
        }
    }

    fn form(properties: &Value, message: Option<&str>) -> Value {
        let mut params = json!({
            "mode": "form",
            "requestedSchema": {"type": "object", "properties": properties},
        });
        if let Some(message) = message {
            params["message"] = json!(message);
        }
        params
    }

    #[rstest]
    #[case::typed_picked_and_skipped_fields_in_form_order(
        form(
            &json!({
                "count": {"type": "integer", "title": "How many"},
                "severity": {"oneOf": [
                    {"const": "p1", "title": "Urgent"},
                    {"const": "p2", "title": "Normal"},
                ]},
                "note": {"type": "string"},
            }),
            Some("File the bug"),
        ),
        vec![typed("5"), picked("Urgent"), QuestionAnswer::Skipped {}],
        &["How many", "severity", "note"],
        r#"{"count":5,"severity":"p1"}"#
    )]
    #[case::fields_in_the_order_the_schema_lists_them(
        form(
            &json!({"b": {"type": "string"}, "2": {"type": "string"}, "1": {"type": "string"}}),
            None,
        ),
        vec![typed("bee"), typed("two"), typed("one")],
        &["b", "2", "1"],
        r#"{"b":"bee","2":"two","1":"one"}"#
    )]
    #[case::a_number_only_in_decimal(
        form(
            &json!({
                "spaced": {"type": "number"},
                "hex": {"type": "number"},
                "inf": {"type": "number"},
            }),
            None,
        ),
        vec![typed("\u{a0}2.5\u{feff}"), typed("0x10"), typed("inf")],
        &["spaced", "hex", "inf"],
        r#"{"spaced":2.5,"hex":"0x10","inf":"inf"}"#
    )]
    #[case::a_field_asked_by_nothing_before_a_field(
        form(&json!({"": {}, "size": {"type": "string"}}), None),
        vec![typed("large")],
        &["size"],
        r#"{"size":"large"}"#
    )]
    fn asks_each_field_and_answers_it_under_its_own_name(
        #[case] params: Value,
        #[case] answers: Vec<QuestionAnswer>,
        #[case] expected_texts: &[&str],
        #[case] expected_content: &str,
    ) {
        let questions = read_elicitation_questions(&params, None);
        let texts: Vec<&str> = questions
            .iter()
            .map(|question| question.text.as_str())
            .collect();
        assert_eq!(texts, expected_texts);

        let content = compose_elicitation_content(&params, &answers);
        assert_eq!(Value::Object(content).to_string(), expected_content);
    }
}
