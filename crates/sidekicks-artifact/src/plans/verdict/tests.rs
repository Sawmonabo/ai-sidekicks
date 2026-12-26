//! A plan's verdict over the artifact test store: the guarded settle and its read-back, the seed
//! copy held to one per fresh session, the fresh session's list after the plan row is gone, and a
//! hand-off's end.

use std::sync::Arc;

use serde_json::{Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::artifacts::operations::ArtifactListEntry;
use sidekicks_contracts::plan::{PlanId, PlanState};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionLead;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_session::create::hand_off::{
    HandOffLead, SessionHandOff, read_hand_off_by_session, record_hand_off_statement,
};
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::statement::WriteStatement;

use super::{HandOffEnd, PlanSettleOutcome, PlanSettleVerdict, PlanVerdicts, StoredPlan};
use crate::list::list_artifacts;
use crate::plans::service::test_fixture::Fixture;
use crate::plans::store::read_held_plans;

const TITLE: &str = "Ship the importer";

// A verdict settles a waiting plan, its event carrying the device; a second verdict on the settled
// plan writes nothing, the caller's hand-off row with it, and answers the row as it stands; a
// waiting plan hands off with its row and event; an unknown plan is gone. Killed by the settle's
// guard removed (the second settle lands), by the caller's statements written outside the settle's
// write (a hand-off row after a refusal), by the wrong event or none, and by `Unchanged` and
// `Gone` confused.
#[tokio::test]
async fn a_verdict_settles_a_waiting_plan_once_with_the_callers_statements() {
    let fixture = Fixture::new().await;
    let verdicts = verdicts(&fixture);
    let kept = fixture.take(false).await;
    let fresh = fresh_session(&fixture);

    assert_eq!(
        settle(
            &fixture,
            &verdicts,
            kept,
            PlanSettleVerdict::Keep,
            Vec::new()
        )
        .await,
        PlanSettleOutcome::Settled
    );
    assert_eq!(plan_row(&fixture, kept), ["open -"]);
    let kept_events = payloads(&fixture, "plan.kept");
    assert_eq!(kept_events.len(), 1);
    assert_eq!(kept_events[0]["planId"], json!(kept));
    assert_eq!(kept_events[0]["deviceId"], "device-1");

    let refused = settle(
        &fixture,
        &verdicts,
        kept,
        PlanSettleVerdict::HandOff {
            fresh_session_id: fresh,
        },
        vec![hand_off_row(&fixture, kept, fresh)],
    )
    .await;
    assert_eq!(
        refused,
        PlanSettleOutcome::Unchanged(StoredPlan {
            session_id: fixture.store.session_id,
            run_id: fixture.store.run_id,
            state: PlanState::Open,
            holds_request: false,
            fresh_session_id: None,
            title: TITLE.to_owned(),
        })
    );
    assert_eq!(fixture.store.count_rows("session_hand_offs"), 0);
    assert_eq!(fixture.store.count_events("plan.handedOff"), 0);

    let handed_off = fixture.take(false).await;
    assert_eq!(
        settle(
            &fixture,
            &verdicts,
            handed_off,
            PlanSettleVerdict::HandOff {
                fresh_session_id: fresh,
            },
            vec![hand_off_row(&fixture, handed_off, fresh)],
        )
        .await,
        PlanSettleOutcome::Settled
    );
    assert_eq!(
        plan_row(&fixture, handed_off),
        [format!("handedOff {fresh}")]
    );
    assert_eq!(
        fixture.store.read_rows(
            "SELECT session_id FROM session_hand_offs WHERE plan_id = ?1",
            handed_off.text().as_str(),
        ),
        [fresh.to_string()]
    );
    let handed_off_events = payloads(&fixture, "plan.handedOff");
    assert_eq!(handed_off_events.len(), 1);
    assert_eq!(handed_off_events[0]["planId"], json!(handed_off));
    assert_eq!(handed_off_events[0]["freshSessionId"], json!(fresh));
    assert_eq!(handed_off_events[0]["deviceId"], "device-1");

    let unknown = PlanId::try_from(mint_uuid_v7()).expect("a minted UUID is a plan id");
    assert_eq!(
        settle(
            &fixture,
            &verdicts,
            unknown,
            PlanSettleVerdict::Build,
            Vec::new()
        )
        .await,
        PlanSettleOutcome::Gone
    );
    assert_eq!(fixture.store.count_events("plan.accepted"), 0);
}

// The copy is unique to its fresh session and keeps listing after the planning row is removed.
#[tokio::test]
async fn a_seed_plan_survives_removal_of_its_planning_row() {
    let fixture = Fixture::new().await;
    let verdicts = verdicts(&fixture);
    let plan_id = fixture.take(false).await;
    let fresh = fresh_session(&fixture);
    let second = fresh_session(&fixture);
    let text = payloads(&fixture, "plan.proposed")[0]["text"]
        .as_str()
        .expect("the plan's text")
        .to_owned();
    // Only one destination owns the hand-off at a time. Leave the last one in place.
    for (session_id, attempts) in [(second, 1), (fresh, 2)] {
        let reader = fixture.store.database.reader();
        reader
            .execute(
                "UPDATE sessions SET state = 'provisioning' WHERE id = ?1",
                [session_id.text().as_str()],
            )
            .expect("the fresh session is provisioning");
        assert_eq!(
            settle(
                &fixture,
                &verdicts,
                plan_id,
                PlanSettleVerdict::HandOff {
                    fresh_session_id: session_id,
                },
                vec![hand_off_row(&fixture, plan_id, session_id)],
            )
            .await,
            PlanSettleOutcome::Settled
        );
        let record = read_hand_off_by_session(&reader, session_id)
            .expect("the hand-off reads")
            .expect("the destination owns the hand-off");
        for _ in 0..attempts {
            verdicts
                .write_seed_manifest(&record, text.clone())
                .await
                .expect("the seed copy is written or already there");
        }
        if session_id == second {
            assert_eq!(
                end_hand_off(&verdicts, plan_id, second).await,
                HandOffEnd::Ended
            );
        }
    }
    let hashes_in = |session_id: SessionId| {
        fixture.store.read_rows(
            &format!(
                "SELECT content_hash FROM artifact_manifests
                  WHERE session_id = ?1 AND plan_id = '{}'",
                plan_id.text().as_str()
            ),
            session_id.text().as_str(),
        )
    };
    let planning = hashes_in(fixture.store.session_id);
    assert_eq!(planning.len(), 1);
    assert_eq!(hashes_in(fresh), planning);
    assert_eq!(hashes_in(second), planning);
    assert_eq!(
        fixture.store.read_rows(
            "SELECT CAST(count(*) AS TEXT) FROM session_events
              WHERE type = 'artifact.published' AND session_id = ?1",
            fresh.text().as_str(),
        ),
        ["1"]
    );

    let listed = async || -> Vec<(PlanId, String, PlanState)> {
        list_artifacts(&fixture.store.reads, fresh)
            .await
            .expect("the list reads")
            .artifacts
            .into_iter()
            .map(|entry| match entry {
                ArtifactListEntry::Plan {
                    plan_id,
                    title,
                    state,
                    ..
                } => (plan_id, title, state),
                ArtifactListEntry::File { path, .. } => panic!("no file is written: {path:?}"),
            })
            .collect()
    };
    let seed = vec![(plan_id, TITLE.to_owned(), PlanState::Accepted)];
    assert_eq!(listed().await, seed);

    let reader = fixture.store.database.reader();
    reader
        .execute("DELETE FROM plans WHERE id = ?1", [plan_id.text().as_str()])
        .expect("the test deletes the plan row");
    assert_eq!(listed().await, seed);

    reader
        .execute(
            "DELETE FROM session_hand_offs WHERE session_id = ?1",
            [fresh.text().as_str()],
        )
        .expect("the test deletes the hand-off row");
    assert_eq!(listed().await, Vec::new());
}

// A hand-off whose seed no run took (no seed item, or one queued, not delivered or canceled) ends
// in one write: its row goes and the plan waits again holding no request, off the held plans a
// sweep reads, with `plan.hold.ended {freshSessionGone}`; a seed a run admitted and a plan not
// handed off write nothing. Killed by the guard reading "no queue item" (a queued seed refusing
// the end), by an admitted seed's hand-off reopened, by the plan left holding its request, and by
// the row left in place.
#[tokio::test]
async fn a_hand_off_whose_seed_no_run_took_ends_and_its_plan_waits_again() {
    let fixture = Fixture::new().await;
    let verdicts = verdicts(&fixture);
    let mut ended = Vec::new();
    for seed_state in [None, Some("queued"), Some("notDelivered"), Some("canceled")] {
        let (plan_id, fresh) = hand_off(&fixture, &verdicts).await;
        ended.push(json!(plan_id));
        if let Some(state) = seed_state {
            queue_seed(&fixture, plan_id, fresh, state);
        }
        assert_eq!(
            end_hand_off(&verdicts, plan_id, fresh).await,
            HandOffEnd::Ended,
            "a seed {seed_state:?} ends the hand-off"
        );
        assert_eq!(plan_row(&fixture, plan_id), ["waiting -"]);
        assert_eq!(holds_request(&fixture, plan_id), ["0"]);
        assert_eq!(hand_off_rows(&fixture, fresh), Vec::<String>::new());
        let held = read_held_plans(&fixture.store.database.reader(), None).expect("held plans");
        assert!(
            held.iter().all(|held| held.plan_id != plan_id),
            "no sweep reopens it"
        );
    }
    assert_eq!(fresh_session_gone(&fixture), ended);

    let (admitted, fresh) = hand_off(&fixture, &verdicts).await;
    queue_seed(&fixture, admitted, fresh, "admitted");
    assert_eq!(
        end_hand_off(&verdicts, admitted, fresh).await,
        HandOffEnd::SeedAdmitted
    );
    assert_eq!(plan_row(&fixture, admitted), [format!("handedOff {fresh}")]);
    assert_eq!(hand_off_rows(&fixture, fresh), [fresh.to_string()]);

    let waiting = fixture.take(false).await;
    assert_eq!(
        end_hand_off(&verdicts, waiting, fresh).await,
        HandOffEnd::NotHandedOff
    );
    assert_eq!(fresh_session_gone(&fixture), ended);
}

/// Ends `plan_id`'s hand-off to `fresh` under the plan's lock.
async fn end_hand_off(verdicts: &PlanVerdicts, plan_id: PlanId, fresh: SessionId) -> HandOffEnd {
    let hold = verdicts.plan_lock().acquire(plan_id).await;
    verdicts
        .end_hand_off(&hold, fresh)
        .await
        .expect("the end runs")
}

/// The plan ids of the log's `plan.hold.ended {freshSessionGone}` events, oldest first.
fn fresh_session_gone(fixture: &Fixture) -> Vec<Value> {
    payloads(fixture, "plan.hold.ended")
        .into_iter()
        .filter(|payload| payload["reason"] == "freshSessionGone")
        .map(|payload| payload["planId"].clone())
        .collect()
}

/// A plan taken and handed off to a fresh session, with its hand-off row.
async fn hand_off(fixture: &Fixture, verdicts: &PlanVerdicts) -> (PlanId, SessionId) {
    let plan_id = fixture.take(false).await;
    let fresh = fresh_session(fixture);
    assert_eq!(
        settle(
            fixture,
            verdicts,
            plan_id,
            PlanSettleVerdict::HandOff {
                fresh_session_id: fresh,
            },
            vec![hand_off_row(fixture, plan_id, fresh)],
        )
        .await,
        PlanSettleOutcome::Settled
    );
    (plan_id, fresh)
}

/// Queues `plan_id`'s seed in `fresh` in `state`, as the queue records the seed's message.
fn queue_seed(fixture: &Fixture, plan_id: PlanId, fresh: SessionId, state: &str) {
    let payload =
        json!({ "kind": "planMessage", "planMessage": { "planId": plan_id, "kind": "seed" } });
    fixture
        .store
        .database
        .reader()
        .execute(
            "INSERT INTO queue_items (id, session_id, state, payload, position, created_at, \
             updated_at) VALUES (?1, ?2, ?3, ?4, 0, '2026-12-10T09:00:00.000Z', \
             '2026-12-10T09:00:00.000Z')",
            [
                mint_uuid_v7().to_string(),
                fresh.to_string(),
                state.to_owned(),
                payload.to_string(),
            ],
        )
        .expect("the test queues the seed");
}

/// The fresh session ids of `fresh`'s hand-off rows.
fn hand_off_rows(fixture: &Fixture, fresh: SessionId) -> Vec<String> {
    fixture.store.read_rows(
        "SELECT session_id FROM session_hand_offs WHERE session_id = ?1",
        fresh.text().as_str(),
    )
}

/// Whether `plan_id`'s row holds a request, as `0` or `1`.
fn holds_request(fixture: &Fixture, plan_id: PlanId) -> Vec<String> {
    fixture.store.read_rows(
        "SELECT CAST(holds_request AS TEXT) FROM plans WHERE id = ?1",
        plan_id.text().as_str(),
    )
}

/// The verdicts over `fixture`'s store.
fn verdicts(fixture: &Fixture) -> PlanVerdicts {
    PlanVerdicts::new(
        Arc::new(fixture.store.publisher()),
        Arc::clone(&fixture.store.appender),
        Arc::clone(&fixture.store.reads),
    )
}

/// A fresh session's row, under a minted id.
fn fresh_session(fixture: &Fixture) -> SessionId {
    let session_id = SessionId::try_from(mint_uuid_v7()).expect("a minted UUID is a session id");
    insert_session_row(
        &fixture.store.database.reader(),
        session_id.text().as_str(),
        None,
        None,
    );
    session_id
}

/// The device every verdict comes from.
fn device() -> DeviceId {
    DeviceId::new("device-1".to_owned()).expect("a test device id")
}

/// The hand-off record of `plan_id` to `fresh`, as the pivot writes it after the settle.
fn hand_off_row(fixture: &Fixture, plan_id: PlanId, fresh: SessionId) -> WriteStatement {
    record_hand_off_statement(&SessionHandOff {
        session_id: fresh,
        client_idempotency_key: ClientUuid::new(fresh.to_string())
            .expect("a session id is a client UUID"),
        plan_id,
        planning_session_id: fixture.store.session_id,
        lead: HandOffLead::Inherited(SessionLead {
            provider_name: ProviderId::new("provider-a".to_owned()).expect("a provider id"),
            model_id: ProviderToken::new("model-a".to_owned()).expect("the model fits"),
            effort: None,
            output_speed: None,
            options: None,
            larger_window: None,
        }),
        permission_level: PermissionLevel::Ask,
        title: TITLE.to_owned(),
        device_id: device(),
    })
}

/// Settles `plan_id` with `verdict` under its lock, the caller's `statements` in the write.
async fn settle(
    fixture: &Fixture,
    verdicts: &PlanVerdicts,
    plan_id: PlanId,
    verdict: PlanSettleVerdict,
    statements: Vec<WriteStatement>,
) -> PlanSettleOutcome {
    let hold = verdicts.plan_lock().acquire(plan_id).await;
    verdicts
        .settle(
            &hold,
            fixture.store.session_id,
            verdict,
            device(),
            statements,
        )
        .await
        .expect("the settle runs")
}

/// The payloads of the log's events of `event_type`, oldest first.
fn payloads(fixture: &Fixture, event_type: &str) -> Vec<Value> {
    fixture
        .store
        .read_rows(
            "SELECT payload FROM session_events WHERE type = ?1 ORDER BY sequence",
            event_type,
        )
        .iter()
        .map(|payload| serde_json::from_str(payload).expect("each payload is JSON"))
        .collect()
}

/// The `state fresh_session_id` of `plan_id`'s row.
fn plan_row(fixture: &Fixture, plan_id: PlanId) -> Vec<String> {
    fixture.store.read_rows(
        "SELECT state || ' ' || coalesce(fresh_session_id, '-') FROM plans WHERE id = ?1",
        plan_id.text().as_str(),
    )
}
