use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::transcript::turn_attribution::RUN_START_POSITION;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::registry::test_provider;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::bind_run_to_first_provider;
use sidekicks_provider::run::delivery::{
    DeliveryBinding, InboundDelivery, InboundOutcome, LateAppendableRow,
};
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_store::events::session::read::session_read_bound;

use super::Harness;
use crate::agents::projection::test_fixture::{binding, write_log_row};
use crate::run::agent::read_session_lead;
use crate::run::engine::test_fixture::TEST_MACHINE_DEVICE;
use crate::run::epochs::EpochBinding;

// A session-long reroute of no agent on the lead's run lands one in-place `changed` of the lead to
// the reroute's model just before it, by the machine's device, and the lead then reads on that
// model; a turn's reroute lands nothing more. Killed by the model moved on a turn's reroute, by
// the `changed` landing after the reroute, and by a reroute of no agent skipped.
#[rstest]
#[case::session_long("session", Some("model-b"))]
#[case::one_turn("turn", None)]
#[tokio::test]
async fn a_session_long_reroute_moves_the_leads_model_in_its_own_write(
    #[case] scope: &str,
    #[case] moved_to: Option<&str>,
) {
    let harness = Harness::new(RunState::Running).await;
    let session_id = harness.session_id();
    let lead = mint_uuid_v7().to_string();
    let born_on = binding(STAND_IN_PROVIDERS[0].id, "model-a");
    write_log_row(
        &harness.database.reader(),
        session_id,
        1,
        (
            SessionEventType::SessionCreated,
            &json!({ "mainAgent": { "agentId": lead, "binding": born_on } }),
        ),
        None,
        "2026-10-28T09:00:00.000Z",
    );
    // The run the reroute names is the lead's.
    write_log_row(
        &harness.database.reader(),
        session_id,
        2,
        (
            SessionEventType::AgentRunQueued,
            &json!({ "agentId": lead }),
        ),
        Some(harness.run_id),
        "2026-10-28T09:00:00.000Z",
    );
    // The lead's leg, whose process reports the reroute.
    let leg_id = bind_run_to_first_provider(&harness.database, harness.run_id);
    harness
        .epochs
        .lock()
        .expect("no test thread panics holding the cursors")
        .open_binding(
            EpochBinding {
                id: leg_id.clone(),
                run_id: harness.run_id,
                provider_name: test_provider(),
                provider_account_id: test_provider_account_id(),
            },
            RUN_START_POSITION,
        )
        .expect("the leg has no cursor yet");
    let reroute = serde_json::from_value(json!({
        "sessionId": session_id,
        "runId": harness.run_id,
        "fromModel": "model-a",
        "toModel": "model-b",
        "scope": scope,
        "cause": "modelUnavailable",
    }))
    .expect("the test writes a reroute");

    let outcome = harness
        .dispatched(InboundDelivery::SessionRow {
            binding: DeliveryBinding {
                binding_id: leg_id,
                operation: None,
            },
            row: LateAppendableRow::AgentTurnRerouted(reroute),
            content: None,
        })
        .await;

    assert!(
        matches!(
            outcome,
            InboundOutcome::Appended { .. } | InboundOutcome::AppendedStamped { .. }
        ),
        "{outcome:?}"
    );
    let reader = harness.database.reader();
    let logged: Vec<(String, Option<String>, Option<String>)> = reader
        .prepare(
            "SELECT type, json_extract(payload, '$.to.modelId'), json_extract(payload, '$.actor')
               FROM session_events
              WHERE session_id = ?1 AND type NOT IN ('session.created', 'agent.run.queued')
              ORDER BY sequence",
        )
        .and_then(|mut statement| {
            statement
                .query_map([session_id.text().as_str()], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect()
        })
        .expect("the test reads the session's log");
    let rerouted = ("agent.turn.rerouted".to_owned(), None, None);
    let expected = match moved_to {
        Some(model) => vec![
            (
                "agent.providerBinding.changed".to_owned(),
                Some(model.to_owned()),
                Some(TEST_MACHINE_DEVICE.to_owned()),
            ),
            rerouted,
        ],
        None => vec![rerouted],
    };
    assert_eq!(logged, expected);
    let lead_model = read_session_lead(
        &reader,
        &session_id,
        session_read_bound(|_| None, &session_id, None),
    )
    .expect("the lead reads")
    .expect("the session has a lead")
    .binding
    .model_id;
    assert_eq!(lead_model.as_str(), moved_to.unwrap_or("model-a"));
}
