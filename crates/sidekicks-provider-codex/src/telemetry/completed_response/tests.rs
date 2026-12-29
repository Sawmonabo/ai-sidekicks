use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use sidekicks_contracts::wire::text::{BoundedText, FreeFormText};
use sidekicks_provider::driver::diagnostics::RecordedEvents;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

use super::{CodexCompletedResponse, read_codex_completed_responses};

const REFUSED_COUNTER: &str = "driver.telemetry.recordRefused";

/// The thread this file's records are on.
const THREAD: &str = "thread-r";

/// The counts this file's completed response carries.
const COUNTS: UsageAxisCounts = UsageAxisCounts {
    input: Some(1000),
    cached_input: Some(200),
    cache_write_input: Some(50),
    output: Some(100),
    reasoning_output: Some(30),
    total: Some(1100),
};

// Killed by matching on the record's `event_name`, by reading integer counts only, by reading
// every `response.completed` record, by reading the observed time in another unit, and by logging
// the record's own attributes.
#[test]
fn a_mixed_export_yields_its_one_completed_response_and_logs_it_without_identity() {
    let resource = one_resource(vec![
        vec![
            LogRecord {
                observed_time_unix_nano: 1_762_600_000_123_456_789,
                ..codex_record(completed_response_attributes(THREAD, &COUNTS))
            },
            sse_record("response.completed", vec![text("duration_ms", "12")]),
            sse_record(
                "response.completed",
                vec![
                    text("duration_ms", "9"),
                    text("error.message", "stream closed"),
                ],
            ),
        ],
        vec![
            sse_record("response.output_text.delta", vec![text("duration_ms", "1")]),
            codex_record(
                [
                    vec![text("event.name", "codex.tool_result")],
                    shared_attributes(THREAD),
                ]
                .concat(),
            ),
            codex_record(
                [
                    vec![
                        text("event.name", "codex.turn_cost"),
                        text("usage.estimated_usd", "0.25"),
                    ],
                    shared_attributes(THREAD),
                ]
                .concat(),
            ),
        ],
    ]);
    let recorded = RecordedEvents::default();
    let mut responses = Vec::new();
    recorded.record_during(|| responses = read_codex_completed_responses(&resource, None));

    assert_eq!(
        responses,
        [CodexCompletedResponse {
            conversation_id: THREAD.to_owned(),
            turn_id: None,
            request_model: true,
            effort: None,
            model_id: FreeFormText::new("gpt-5.6-luna".to_owned()).expect("the model fits"),
            service_tier: BoundedText::new("priority".to_owned()),
            counts: COUNTS,
            observed_at_ms: 1_762_600_000_123,
            provider_account_id: None,
        }]
    );
    assert!(recorded.counters().is_empty(), "{:?}", recorded.texts());

    let logged = RecordedEvents::default();
    logged.record_during(|| responses[0].log_read_for_price());
    let texts = logged.texts();
    assert!(texts.iter().any(|text| text == THREAD), "{texts:?}");
    assert!(texts.iter().any(|text| text == "gpt-5.6-luna"), "{texts:?}");
    assert!(
        texts
            .iter()
            .all(|text| !text.contains("person-email-value") && !text.contains("account-id-value")),
        "{texts:?}"
    );
}

// Every malformed record is discarded, with the faulted field and no raw attribute value
// carried into diagnostics.
#[test]
fn malformed_telemetry_records_are_refused_whole_without_logging_values() {
    let cases = [
        ("input_token_count", None, None),
        ("model", None, None),
        ("conversation.id", None, None),
        (
            "input_token_count",
            Some(Value::StringValue("+12509".to_owned())),
            Some("+12509"),
        ),
        (
            "cached_token_count",
            Some(Value::IntValue(-11359)),
            Some("-11359"),
        ),
        (
            "reasoning_token_count",
            Some(Value::StringValue("private-text".to_owned())),
            Some("private-text"),
        ),
    ];
    let records = cases.iter().map(|(field, replacement, _)| {
        let mut attributes = completed_response_attributes(THREAD, &COUNTS);
        attributes.retain(|attribute| attribute.key != *field);
        if let Some(value) = replacement {
            attributes.push(attribute(field, value.clone()));
        }
        codex_record(attributes)
    });
    let resource = one_resource(vec![records.collect()]);
    let recorded = RecordedEvents::default();
    let mut responses = Vec::new();
    recorded.record_during(|| responses = read_codex_completed_responses(&resource, None));

    assert!(responses.is_empty(), "{responses:?}");
    assert_eq!(recorded.counters(), vec![REFUSED_COUNTER; cases.len()]);
    assert_eq!(
        recorded.field_on(REFUSED_COUNTER, "details"),
        cases
            .each_ref()
            .map(|(field, _, _)| format!("{{\"field\":\"{field}\"}}"))
    );
    let texts = recorded.texts();
    for bad_value in cases.into_iter().filter_map(|(_, _, value)| value) {
        assert!(
            texts.iter().all(|text| !text.contains(bad_value)),
            "{texts:?}"
        );
    }
}

/// A record as Codex's log bridge sends it: tracing's call-site name in `event_name`, the event's
/// own name among the attributes.
pub(crate) fn codex_record(attributes: Vec<KeyValue>) -> LogRecord {
    LogRecord {
        event_name: "event core/src/client.rs:2753".to_owned(),
        attributes,
        ..Default::default()
    }
}

/// The attributes of a completed response on `thread_id` carrying `counts`, as Codex logs them:
/// input, output and total as digit strings, the rest as integers, an absent count left out.
pub(crate) fn completed_response_attributes(
    thread_id: &str,
    counts: &UsageAxisCounts,
) -> Vec<KeyValue> {
    let mut attributes = vec![
        text("event.name", "codex.sse_event"),
        text("event.kind", "response.completed"),
        text("service_tier", "priority"),
    ];
    let digits = [
        ("input_token_count", counts.input),
        ("output_token_count", counts.output),
        ("tool_token_count", counts.total),
    ];
    for (key, count) in digits {
        if let Some(count) = count {
            attributes.push(text(key, &count.to_string()));
        }
    }
    let integers = [
        ("cached_token_count", counts.cached_input),
        ("cache_write_token_count", counts.cache_write_input),
        ("reasoning_token_count", counts.reasoning_output),
    ];
    for (key, count) in integers {
        if let Some(count) = count {
            let count = i64::try_from(count).expect("a test's count fits");
            attributes.push(attribute(key, Value::IntValue(count)));
        }
    }
    attributes.extend(shared_attributes(thread_id));
    attributes
}

// The attributes every record of Codex's on `thread_id` carries, the person's identity among them.
fn shared_attributes(thread_id: &str) -> Vec<KeyValue> {
    vec![
        text("conversation.id", thread_id),
        text("model", "gpt-5.6-luna"),
        text("user.email", "person-email-value"),
        text("user.account_id", "account-id-value"),
        text("auth_mode", "Chatgpt"),
        text("originator", "codex_cli_rs"),
        text("event.timestamp", "2026-11-05T12:00:00.000Z"),
    ]
}

fn sse_record(kind: &str, extra: Vec<KeyValue>) -> LogRecord {
    let mut attributes = vec![
        text("event.name", "codex.sse_event"),
        text("event.kind", kind),
    ];
    attributes.extend(extra);
    attributes.extend(shared_attributes(THREAD));
    codex_record(attributes)
}

fn one_resource(scopes: Vec<Vec<LogRecord>>) -> ResourceLogs {
    ResourceLogs {
        scope_logs: scopes
            .into_iter()
            .map(|log_records| ScopeLogs {
                log_records,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn attribute(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue { value: Some(value) }),
        ..Default::default()
    }
}

fn text(key: &str, value: &str) -> KeyValue {
    attribute(key, Value::StringValue(value.to_owned()))
}
