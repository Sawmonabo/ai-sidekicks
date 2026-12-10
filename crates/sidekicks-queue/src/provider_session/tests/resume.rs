//! A session's conversation resumed: the live runs it names to the provider, the provider's answer
//! for them handed on before the binding is recorded, a run bound on it after the resume, the idle
//! sleep's wake of a session no process holds, and a resume the provider deferred, which opens
//! nothing; a resume or restart whose provider is missing posts the session's `providerMissing`
//! notice. A held lead's continue is tested in `answer`, the helpers a relaunch re-attaches in
//! `reattach`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rstest::rstest;
use rusqlite::params;
use serde_json::Value;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::idle_sleep::{KeptSchedule, SessionSleepState};
use sidekicks_provider::driver::session_control::{
    ProviderTurnAnswer, ResumedRunAnswer, SessionToolServer,
};
use sidekicks_provider::driver::test_registry::{first_provider, new_run_id};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_session::idle_sleep::openings::SessionProcessWaker;
use sidekicks_session::run::engine::test_fixture::insert_run;
use sidekicks_session::run::stored_leg::read_session_leg;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use tokio::time::timeout;

use super::{Opening, READ_STATEMENT_CAPACITY, WAIT};
use crate::provider_session::RunsBeingOpened;
use crate::provider_session::resumed_runs::ResumedRuns;

mod answer;
mod reattach;

/// The recurring job the wake's test stores for the session.
const CRON: &str = "0 9 * * 1";

/// A start in flight opening its one run, an admission's or a daemon turn's.
struct OpeningOf(RunId);

impl RunsBeingOpened for OpeningOf {
    fn is_being_opened(&self, run_id: RunId) -> bool {
        run_id == self.0
    }
}

// The provider's answer for each run a resume named reaches the resumed runs' ingress before the
// resumed binding is recorded, whether the driver answers on the binding the queue minted or a
// process already up answers on its own; the run the admission opens the session for, its start in
// flight, is named to the provider, so a process starts for it, but its answer is not settled,
// since it ran no turn before the restart and its own start follows. Killed by the ingress called
// after the binding's record (the minted binding has its row as the ingress reads), by the
// already-up branch skipping the ingress (its runs never arrive), by the admitted run left out of
// the resume, and by its answer settled (a send after a restart ends its own run as gone).
#[rstest]
#[case::minted(false)]
#[case::already_up(true)]
#[tokio::test]
async fn a_resumes_runs_reach_the_ingress_before_its_binding_is_recorded(
    #[case] is_already_up: bool,
) {
    let named = Arc::new(Mutex::new(Vec::new()));
    let opening = Opening::new(
        Box::new({
            let named = Arc::clone(&named);
            move |params| {
                lock(&named).extend(params.live_runs.iter().map(|run| run.run_id));
            }
        }),
        Box::new(|| {}),
        |_, _| {},
    )
    .await;
    opening
        .sessions
        .register_runs_being_opened(Arc::new(OpeningOf(opening.run_id)));
    if is_already_up {
        *lock(&opening.came_up_on) = Some(opening.predecessor_id.clone());
    }

    timeout(
        WAIT,
        opening.sessions.open(opening.session_id, opening.run_id),
    )
    .await
    .expect("the open takes its own lock once")
    .expect("the conversation resumes");

    assert!(
        lock(&named).contains(&opening.run_id),
        "the admitted run is named to the provider"
    );
    assert_eq!(
        opening.resumed_runs.taken(),
        [ResumedRuns {
            session_id: opening.session_id,
            runs: vec![ResumedRunAnswer {
                run_id: opening.earlier_run_id,
                turn: ProviderTurnAnswer::Gone,
            }],
        }],
        "the ingress takes every run from before the resume, once, and not the admitted run"
    );
    assert_eq!(
        *lock(&opening.handed_rows_at_take),
        [false],
        "the binding the resume minted has no row as the ingress takes its runs"
    );
}

// A run whose binding fails after its open resumed the session's conversation fails alone: the
// resumed process stays opened, so the next message binds its run to it and resumes nothing.
// Killed by a failed binding that forgets the opening (the next open resumes a second process).
#[tokio::test]
async fn a_failed_binding_after_a_resume_leaves_one_process_for_the_next_message() {
    let resumes = Arc::new(AtomicUsize::new(0));
    let opening = Opening::new(
        Box::new({
            let resumes = Arc::clone(&resumes);
            move |_| {
                resumes.fetch_add(1, Ordering::SeqCst);
            }
        }),
        Box::new(|| {}),
        |_, _| {},
    )
    .await;
    let reader = opening.database.reader();
    reader
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_the_runs_binding BEFORE INSERT ON runtime_bindings
               WHEN NEW.run_id = '{}'
             BEGIN SELECT RAISE(ABORT, 'the test refuses the binding'); END;",
            opening.run_id.text().as_str()
        ))
        .expect("the test refuses the run's binding");

    let failed = timeout(
        WAIT,
        opening.sessions.open(opening.session_id, opening.run_id),
    )
    .await
    .expect("the open takes its own lock once");
    reader
        .execute_batch("DROP TRIGGER refuse_the_runs_binding")
        .expect("the test lets the binding through");
    let next_run_id = new_run_id();
    insert_run(
        &opening.database,
        opening.session_id,
        next_run_id,
        "running",
    );
    timeout(WAIT, opening.sessions.open(opening.session_id, next_run_id))
        .await
        .expect("the open takes its own lock once")
        .expect("the next run opens on the resumed process");
    let next_binding = timeout(
        WAIT,
        opening
            .sessions
            .open_run_binding(next_run_id, opening.session_id),
    )
    .await
    .expect("the binding takes its own lock once");

    assert!(failed.is_err(), "the run whose binding failed fails");
    assert!(next_binding.is_ok(), "{next_binding:?}");
    assert_eq!(resumes.load(Ordering::SeqCst), 1, "one process comes up");
}

// The idle sleep's wake of a session no process holds, as after a daemon restart, resumes its
// conversation once with the timed fires the idle sleep stored for it and no other session's, and
// records it as the session's opening, so the next admission binds its run to that process and
// resumes nothing. Killed by a resume composed without the stored fires, by the wake no longer
// recording the opening (the open resumes a second time), and by an opening not telling the idle
// sleep (the session is not followed awake). A run a start is opening with no binding yet, which
// the wake's resume names as it ran between that start's `starting` write and its open, is left to
// the start; killed by its answer settled (the started run ends as gone).
#[tokio::test]
async fn a_wake_resumes_a_sleeping_session_once_with_its_kept_schedules() {
    let resumes = Arc::new(Mutex::new(Vec::new()));
    let opening = Opening::new(
        Box::new({
            let resumes = Arc::clone(&resumes);
            move |params| {
                lock(&resumes).push(params.kept_schedules.clone());
            }
        }),
        Box::new(|| {}),
        |_, _| {},
    )
    .await;
    let expires_at = "2030-01-01T00:00:00.000Z";
    for (stored_session_id, cron) in [(opening.session_id, CRON), (test_session_id(), "0 0 * * *")]
    {
        opening
            .database
            .reader()
            .execute(
                "INSERT INTO session_kept_schedules (session_id, position, cron, expires_at) \
                 VALUES (?1, 0, ?2, ?3)",
                [stored_session_id.text().as_str(), cron, expires_at],
            )
            .expect("the test stores a kept schedule");
    }

    opening
        .sessions
        .register_runs_being_opened(Arc::new(OpeningOf(opening.run_id)));

    let woken = timeout(
        WAIT,
        opening.sessions.wake_process(opening.session_id, None),
    )
    .await
    .expect("the wake takes its own lock once")
    .expect("the conversation resumes");
    assert_eq!(woken, SessionSleepState::Awake);
    assert_eq!(
        opening.resumed_runs.taken(),
        [ResumedRuns {
            session_id: opening.session_id,
            runs: vec![ResumedRunAnswer {
                run_id: opening.earlier_run_id,
                turn: ProviderTurnAnswer::Gone,
            }],
        }],
        "the wake settles the run from before it, not the run being opened"
    );
    timeout(
        WAIT,
        opening.sessions.open(opening.session_id, opening.run_id),
    )
    .await
    .expect("the open takes its own lock once")
    .expect("the run binds to the woken process");

    assert_eq!(
        *lock(&resumes),
        [vec![KeptSchedule::Recurring {
            cron: CRON.to_owned(),
            next_fire_at: None,
            expires_at: Some(expires_at.parse().expect("a test instant")),
            job_id: None,
        }]],
        "one process comes up for the session, with its own kept schedules"
    );
    assert_eq!(
        opening.following.followed(),
        vec![opening.session_id],
        "the idle sleep follows the woken session awake"
    );
}

// A stored resume, as a wake after a daemon restart composes one, and a side question's source
// open no status leg, since the driver that resumes asks the session directory for its own legs and
// the copy runs under no binding of the session's; only the queue's own relaunch opens the legs of
// the binding it hands its process. A leg opened by the compose would be retired by its drop,
// taking the woken process's leg on the same binding with it. Killed by the compose opening the
// legs of the binding it composes for. The stored resume's opening takes the set its leg stored, so
// it waits on no first fill of the tool-server table; killed by a resume that composes its own.
#[tokio::test]
async fn only_a_relaunch_opens_status_legs_and_a_composed_resume_opens_none() {
    let opening = Opening::new(Box::new(|_| {}), Box::new(|| {}), |_, _| {}).await;
    let pool = DatabaseReadPool::new(opening.database.path(), READ_STATEMENT_CAPACITY);
    let mut leg = read_session_leg(&pool, opening.session_id)
        .await
        .expect("the leg reads")
        .expect("the session ran");
    // One stored server, so a resume that sends an empty set or none fails too.
    let stored_set = vec![SessionToolServer {
        binding: McpServerBindingRef::User {
            provider: first_provider(),
            server_name: McpServerName::new("tracker".to_owned()).expect("a server name"),
        },
        is_enabled: true,
    }];
    leg.spawn_config.tool_servers = Some(stored_set.clone());

    let stored = opening
        .sessions
        .compose_resume(opening.session_id, &leg, mint_runtime_binding_id())
        .await
        .expect("the stored resume composes");
    assert_eq!(
        lock(&opening.stored_sets).last(),
        Some(&Some(Some(stored_set))),
        "the stored resume's opening takes its leg's set"
    );
    let side_question = opening
        .sessions
        .side_question_source(opening.session_id)
        .await
        .expect("the side question's source composes")
        .expect("the session ran");

    assert!(stored.params.on_mcp_server_status.is_none());
    assert!(side_question.resume.on_mcp_server_status.is_none());
    assert_eq!(lock(&opening.handed_ids).len(), 0, "a compose opened legs");
    timeout(
        WAIT,
        opening.sessions.wake_process(opening.session_id, None),
    )
    .await
    .expect("the wake takes its own lock once")
    .expect("the conversation resumes");
    assert_eq!(
        lock(&opening.handed_ids).len(),
        1,
        "the relaunch opens its binding's legs"
    );
}

// Writes an event of `event_type` on `run_id` at `sequence` of the session's log, its turn number
// in its column where it has one, as the append would, and answers its id.
fn insert_run_event(
    database: &TestDatabase,
    session_id: SessionId,
    sequence: i64,
    (event_type, run_id, turn_number): (SessionEventType, RunId, Option<i64>),
    payload: &Value,
) -> String {
    let event_id = mint_uuid_v7().to_string();
    database
        .reader()
        .execute(
            "INSERT INTO session_events (id, session_id, sequence, occurred_at, monotonic_ns,
               category, type, payload, run_id, run_version, turn_number)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, 1, ?9)",
            params![
                event_id,
                session_id.text().as_str(),
                sequence,
                WireInstant::now().as_str(),
                event_type.category().as_str(),
                event_type.as_str(),
                payload.to_string(),
                run_id.text().as_str(),
                turn_number,
            ],
        )
        .expect("the test writes the run's event");
    event_id
}
