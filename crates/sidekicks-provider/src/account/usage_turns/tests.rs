//! Usage events project onto the original account and survive a rebuild with their prices.

use rusqlite::params;
use serde_json::{Value as Json, json};
use sidekicks_contracts::event::usage::UsageSightingSource;
use sidekicks_contracts::wire::instant::instant;
use sidekicks_store::database::schema::schema_parts;
use sidekicks_store::database::writer::test_file::test_envelope;
use sidekicks_store::events::test_log::{
    AT, SessionTestLog, run_write_statements, stored_envelope,
};

use super::*;
use crate::driver::test_registry::first_provider;

/// The lead run's model.
pub(crate) const LEAD_MODEL: &str = "claude-opus-4-5";
/// A daemon start before the one any test runs as, which a live append's row carries.
pub(crate) const EARLIER_START: &str = "2026-10-14T08:00:00.000Z";
const HELPER_MODEL: &str = "claude-haiku-4-5";

/// One turn's figures: the account and generation charged, the model and the five counts.
pub(crate) struct Turn<'a> {
    /// The account charged.
    pub(crate) account: &'a str,
    /// The account's credential generation charged.
    pub(crate) generation: u64,
    /// The model the turn ran on.
    pub(crate) model: &'a str,
    /// The helper the turn is attributed to.
    pub(crate) subagent: Option<&'a str>,
    /// Input, output, cache-read, cache-write and reasoning tokens.
    pub(crate) counts: [u64; 5],
}

/// A session log beside the accounts `account-a` and `account-b`, both of the first stand-in
/// provider.
pub(crate) fn log_with_accounts() -> SessionTestLog {
    let log = SessionTestLog::new(schema_parts());
    let provider = first_provider().to_string();
    for account in ["account-a", "account-b"] {
        log.writer
            .execute(
                "INSERT INTO provider_accounts (account_id, provider, credential_home_path,
                   billing_mode, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'subscription', ?4, ?4)",
                params![account, provider, format!("/homes/{account}"), AT],
            )
            .expect("the test registers its account");
    }
    log
}

// The envelope a live append stores for `turn` on the log's lead run.
fn recorded(log: &SessionTestLog, turn: &Turn<'_>) -> UnsequencedEventEnvelope {
    recorded_with(log, turn, &json!({}))
}

/// The envelope a live append stores for `turn` on the log's lead run, with each of `members`
/// also set on the payload.
pub(crate) fn recorded_with(
    log: &SessionTestLog,
    turn: &Turn<'_>,
    members: &Json,
) -> UnsequencedEventEnvelope {
    let [input, output, cache_read, cache_write, reasoning] = turn.counts;
    let mut payload = json!({
        "sessionId": log.session_id,
        "runId": log.run_id,
        "inputTokens": input,
        "outputTokens": output,
        "cacheReadTokens": cache_read,
        "cacheWriteTokens": cache_write,
        "reasoningTokens": reasoning,
        "containment": "confirmedSubtracted",
        "providerName": first_provider(),
        "providerAccountId": turn.account,
        "credentialGeneration": turn.generation,
        "modelId": turn.model,
    });
    if let Some(subagent) = turn.subagent {
        payload["subagentId"] = json!(subagent);
    }
    if let (Some(payload), Some(members)) = (payload.as_object_mut(), members.as_object()) {
        payload.extend(members.clone());
    }
    let event: SessionEvent =
        serde_json::from_value(json!({"type": "usage.tokenCount.recorded", "payload": payload}))
            .expect("the test writes a usage event");
    test_envelope(log.session_id, &event)
}

/// The `usage.cost.updated` envelope pricing each `(event, figure)` of `priced` at the exact
/// rates.
pub(crate) fn priced(
    log: &SessionTestLog,
    priced: &[(&UnsequencedEventEnvelope, u64)],
) -> UnsequencedEventEnvelope {
    let event: SessionEvent = serde_json::from_value(json!({
        "type": "usage.cost.updated",
        "payload": {
            "sessionId": log.session_id,
            "costUsdMicros": priced.iter().map(|(_, figure)| figure).sum::<u64>(),
            "costSource": "derivedExact",
            "pricedEvents": priced
                .iter()
                .map(|(envelope, figure)| {
                    json!({"eventId": envelope.id.as_str(), "costUsdMicros": figure})
                })
                .collect::<Vec<_>>(),
            "modelId": LEAD_MODEL,
        },
    }))
    .expect("the test writes a cost event");
    test_envelope(log.session_id, &event)
}

/// The id of `envelope`'s event, its row's turn id.
pub(crate) fn turn_id(envelope: &UnsequencedEventEnvelope) -> String {
    envelope.id.as_str().to_owned()
}

/// Writes each envelope's row as the append's own write does under a daemon started at
/// `daemon_started_at`.
pub(crate) fn append(
    log: &SessionTestLog,
    daemon_started_at: &str,
    envelopes: &[UnsequencedEventEnvelope],
) {
    let daemon_started_at = instant(daemon_started_at);
    for envelope in envelopes {
        run_write_statements(
            &log.writer,
            &usage_turn_projection_statements(envelope, &daemon_started_at)
                .expect("the payload reads"),
        );
    }
}

/// Clears the session's rows and folds its log again, as the projection rebuild does.
pub(crate) fn rebuild(log: &SessionTestLog, envelopes: &[UnsequencedEventEnvelope]) {
    let projection = UsageTurnsProjection;
    let mut statements = projection.clear_statements(&log.session_id);
    let mut fold = projection.fold(&log.session_id);
    for (sequence, envelope) in envelopes.iter().enumerate() {
        let envelope = stored_envelope(envelope, sequence + 1);
        let event = SessionEvent::from_envelope(&envelope).expect("the event reads");
        fold.apply(&envelope, &event, &mut statements)
            .expect("the fold takes the event");
    }
    run_write_statements(&log.writer, &statements);
}

// Every row, ordered by its turn id, each column as stored.
fn rows(log: &SessionTestLog) -> Vec<Vec<Value>> {
    let reader = log.reader();
    let mut statement = reader
        .prepare(
            "SELECT turn_id, account_id, provider, occurred_at, session_id, run_id, model_id,
               input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
               reasoning_tokens, request_key, speed, processing_region,
               cache_write_extended_tokens, web_search_requests, thread_speed, subagent_id,
               cost_usd_micros, cost_source, observed_credential_generation
             FROM provider_account_usage_turns ORDER BY turn_id",
        )
        .expect("the read prepares");
    statement
        .query_map([], |row| {
            (0..22).map(|column| row.get::<_, Value>(column)).collect()
        })
        .expect("the rows read")
        .collect::<rusqlite::Result<_>>()
        .expect("each row reads")
}

fn text(value: &str) -> Value {
    Value::Text(value.to_owned())
}

// Fails when an event lands as anything but one row keyed by its id, holding its session, run,
// model, five counts, request facts, helper and generation, with the account's provider and no
// cost, or when a request fact's column is left unbound or bound to another's value.
#[test]
fn each_usage_event_projects_one_row_keyed_by_its_id() {
    let log = log_with_accounts();
    let envelopes = [
        recorded_with(
            &log,
            &Turn {
                account: "account-a",
                generation: 2,
                model: LEAD_MODEL,
                subagent: Some("helper"),
                counts: [10, 4, 300, 20, 7],
            },
            &json!({
                "requestKey": "msg-1",
                "speed": "fast",
                "processingRegion": "us",
                "cacheWriteExtendedTokens": 12,
                "webSearchRequests": 3,
                "threadSpeed": "flex",
            }),
        ),
        recorded(
            &log,
            &Turn {
                account: "account-a",
                generation: 2,
                model: LEAD_MODEL,
                subagent: None,
                counts: [5, 1, 0, 0, 0],
            },
        ),
    ];
    append(&log, EARLIER_START, &envelopes);

    let request_facts = [
        vec![
            text("msg-1"),
            text("fast"),
            text("us"),
            Value::Integer(12),
            Value::Integer(3),
            text("flex"),
            text("helper"),
        ],
        vec![Value::Null; 7],
    ];
    let mut expected: Vec<Vec<Value>> = envelopes
        .iter()
        .zip([[10, 4, 300, 20, 7], [5, 1, 0, 0, 0]])
        .zip(request_facts)
        .map(|((envelope, counts), request_facts)| {
            let mut row = vec![
                text(envelope.id.as_str()),
                text("account-a"),
                text(first_provider().as_str()),
                text(envelope.occurred_at.as_str()),
                text(log.session_id.text().as_str()),
                text(log.run_id.text().as_str()),
                text(LEAD_MODEL),
            ];
            row.extend(counts.map(Value::Integer));
            row.extend(request_facts);
            row.extend([Value::Null, Value::Null, Value::Integer(2)]);
            row
        })
        .collect();
    expected.sort_by(|left, right| format!("{left:?}").cmp(&format!("{right:?}")));
    assert_eq!(rows(&log), expected);
}

// Fails when the account is read from anything but each event's own payload, such as the run's
// admission: a turn that spans a switch's acknowledgment must split by account under one total.
#[test]
fn a_turn_spanning_a_switch_lands_as_one_row_per_account() {
    let log = log_with_accounts();
    append(
        &log,
        EARLIER_START,
        &[
            recorded(
                &log,
                &Turn {
                    account: "account-a",
                    generation: 1,
                    model: LEAD_MODEL,
                    subagent: None,
                    counts: [100, 10, 0, 0, 0],
                },
            ),
            recorded(
                &log,
                &Turn {
                    account: "account-b",
                    generation: 3,
                    model: LEAD_MODEL,
                    subagent: None,
                    counts: [50, 5, 0, 0, 0],
                },
            ),
        ],
    );

    let reader = log.reader();
    let by_account: Vec<(String, i64, i64, i64)> = reader
        .prepare(
            "SELECT account_id, observed_credential_generation, SUM(input_tokens),
               SUM(output_tokens)
             FROM provider_account_usage_turns WHERE run_id = ?1
             GROUP BY account_id ORDER BY account_id",
        )
        .expect("the read prepares")
        .query_map([log.run_id.text().as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .expect("the rows read")
        .collect::<rusqlite::Result<_>>()
        .expect("each row reads");
    assert_eq!(
        by_account,
        [
            ("account-a".to_owned(), 1, 100, 10),
            ("account-b".to_owned(), 3, 50, 5),
        ]
    );
    let total: (i64, i64) = reader
        .query_row(
            "SELECT SUM(input_tokens), SUM(output_tokens)
             FROM provider_account_usage_turns WHERE run_id = ?1",
            [log.run_id.text().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the total reads");
    assert_eq!(total, (150, 15));
}

// Rebuilding must preserve a turn identified after its export, including the plan that paid.
#[test]
fn a_rebuild_rewrites_event_rows_once_and_keeps_a_sessionless_row() {
    let log = log_with_accounts();
    log.writer
        .execute(
            "UPDATE provider_accounts SET observed_account_plan='original'",
            [],
        )
        .expect("the original plan is known");
    let mut sighting = UsageSighting {
        source: UsageSightingSource::Export,
        match_key: BoundedText::new("thread:10:4".to_owned()).expect("a key"),
        sighting_key: None,
    };
    let account = ProviderAccountId::new("account-a".to_owned()).expect("an account");
    run_write_statements(
        &log.writer,
        &[sightings::open_sighting_record_statement(
            &sighting,
            log.session_id,
            &account,
        )],
    );
    let envelopes = [
        recorded_with(
            &log,
            &Turn {
                account: "account-a",
                generation: 1,
                model: LEAD_MODEL,
                subagent: None,
                counts: [10, 4, 0, 0, 0],
            },
            &json!({
                "billingTurn": {"threadId": "thread"},
                "billingUsesPlan": true,
                "sighting": sighting
            }),
        ),
        recorded(
            &log,
            &Turn {
                account: "account-b",
                generation: 1,
                model: HELPER_MODEL,
                subagent: None,
                counts: [3, 2, 0, 0, 0],
            },
        ),
    ];
    append(&log, EARLIER_START, &envelopes);
    log.writer
        .execute(
            "UPDATE provider_accounts SET observed_account_plan='changed'",
            [],
        )
        .expect("the plan changed before the stream reading");
    sighting.source = UsageSightingSource::Stream;
    let turn = UsageBillingTurn {
        thread_id: BoundedText::new("thread".to_owned()).expect("a thread"),
        turn_id: BoundedText::new("turn".to_owned()),
    };
    run_write_statements(
        &log.writer,
        &sightings::mark_sighting_statements(
            &sighting,
            &account,
            Some(log.session_id),
            Some(log.run_id),
            Some(&turn),
        ),
    );
    let original_turn = || {
        log.reader()
            .query_row(
                "SELECT billing_turn_id, billing_account_plan FROM provider_account_usage_turns
                 WHERE turn_id=?1",
                [envelopes[0].id.as_str()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .expect("the export has its turn and plan")
    };
    let expected = ("turn".to_owned(), "original".to_owned());
    assert_eq!(original_turn(), expected);
    log.writer
        .execute(
            "INSERT INTO provider_account_usage_turns (turn_id, account_id, provider,
               occurred_at, model_id, input_tokens, output_tokens,
               observed_credential_generation)
             VALUES (?1, 'account-a', ?2, ?3, ?4, 8, 1, 1)",
            params![
                mint_uuid_v7().to_string(),
                first_provider().as_str(),
                AT,
                HELPER_MODEL
            ],
        )
        .expect("the observer's sessionless row is written");
    let live = rows(&log);

    rebuild(&log, &envelopes);
    rebuild(&log, &envelopes);

    assert_eq!(rows(&log), live);
    assert_eq!(original_turn(), expected);
    assert_eq!(live.len(), envelopes.len() + 1);
}

// Fails when a helper conversation's spend is left out of the rows or folded into the lead's
// model: summed by model, a turn's rows match the per-model block the provider reports for it.
#[test]
fn a_turn_with_a_helper_sums_to_the_per_model_block() {
    let log = log_with_accounts();
    let per_model_block = json!({
        LEAD_MODEL: {"inputTokens": 30, "outputTokens": 12, "cacheReadInputTokens": 500,
                     "cacheCreationInputTokens": 40},
        HELPER_MODEL: {"inputTokens": 200, "outputTokens": 25, "cacheReadInputTokens": 0,
                       "cacheCreationInputTokens": 100},
    });
    append(
        &log,
        EARLIER_START,
        &[
            recorded(
                &log,
                &Turn {
                    account: "account-a",
                    generation: 1,
                    model: LEAD_MODEL,
                    subagent: None,
                    counts: [10, 4, 500, 40, 0],
                },
            ),
            recorded(
                &log,
                &Turn {
                    account: "account-a",
                    generation: 1,
                    model: HELPER_MODEL,
                    subagent: Some("helper"),
                    counts: [200, 25, 0, 100, 0],
                },
            ),
            recorded(
                &log,
                &Turn {
                    account: "account-a",
                    generation: 1,
                    model: LEAD_MODEL,
                    subagent: None,
                    counts: [20, 8, 0, 0, 0],
                },
            ),
        ],
    );

    let reader = log.reader();
    let mut statement = reader
        .prepare(
            "SELECT model_id, SUM(input_tokens), SUM(output_tokens), SUM(cache_read_tokens),
               SUM(cache_write_tokens)
             FROM provider_account_usage_turns WHERE run_id = ?1 GROUP BY model_id",
        )
        .expect("the read prepares");
    let summed: serde_json::Map<String, Json> = statement
        .query_map([log.run_id.text().as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                json!({
                    "inputTokens": row.get::<_, i64>(1)?,
                    "outputTokens": row.get::<_, i64>(2)?,
                    "cacheReadInputTokens": row.get::<_, i64>(3)?,
                    "cacheCreationInputTokens": row.get::<_, i64>(4)?,
                }),
            ))
        })
        .expect("the rows read")
        .collect::<rusqlite::Result<_>>()
        .expect("each row reads");
    assert_eq!(Json::Object(summed), per_model_block);
}

// Each row's figure and source, ordered by its turn id.
fn figures(log: &SessionTestLog) -> Vec<(String, Option<i64>, Option<String>)> {
    log.reader()
        .prepare(
            "SELECT turn_id, cost_usd_micros, cost_source
             FROM provider_account_usage_turns ORDER BY turn_id",
        )
        .expect("the read prepares")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("the rows read")
        .collect::<rusqlite::Result<_>>()
        .expect("each row reads")
}

// Fails when a cost event's figures are not projected onto the rows it names, when a rebuild
// drops or recomputes them, or when a second cost event naming a priced row reprices it.
#[test]
fn a_cost_event_sets_each_row_figure_once_and_a_rebuild_writes_the_same() {
    let log = log_with_accounts();
    let turn = |counts| Turn {
        account: "account-a",
        generation: 1,
        model: LEAD_MODEL,
        subagent: None,
        counts,
    };
    let first = recorded(&log, &turn([10, 4, 0, 0, 0]));
    let second = recorded(&log, &turn([12, 5, 0, 0, 0]));
    let cost = priced(&log, &[(&first, 5_000), (&second, 5_001)]);
    let envelopes = [first, second, cost];
    append(&log, EARLIER_START, &envelopes);

    let mut expected: Vec<_> = envelopes[..2]
        .iter()
        .zip([5_000, 5_001])
        .map(|(envelope, figure)| {
            let source = Some("derivedExact".to_owned());
            (envelope.id.as_str().to_owned(), Some(figure), source)
        })
        .collect();
    expected.sort();
    assert_eq!(figures(&log), expected);

    rebuild(&log, &envelopes);
    assert_eq!(figures(&log), expected);

    append(&log, EARLIER_START, &[priced(&log, &[(&envelopes[0], 9)])]);
    assert_eq!(figures(&log), expected);
}
