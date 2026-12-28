//! The continuation a joined service started for a lead held on the person before the daemon came
//! back: its end, listed at the rejoin or live after it, is written as the daemon's and leaves the
//! run waiting for the person's answer, until a steer of the person's words reaches it. A helper
//! held on the person whose newest turn is listed over has that end written the same way; one
//! whose turn still runs ends as its own.

use std::path::Path;

use serde_json::value::to_raw_value;
use serde_json::{Value, json};
use sidekicks_contracts::run::events::TurnEndCause;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::ProviderTurnAnswer;
use sidekicks_provider::driver::test_registry::{new_message_id, new_run_id};
use sidekicks_provider::port::run_host::test_host::EngineCall;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::run::turn_end::TurnOutcome;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;
use sidekicks_std::mutex_lock::lock;

use super::adoption::{
    ADOPTED_THREAD, AdoptionScript, CONTINUATION_TURN, ROOT_TURN, RouteScript, adopt, cut_turn_end,
    cut_turn_listed, lead_run, page_turn, turn_ends,
};
use crate::run::steer::register_codex_steer;
use crate::service::supervisor::test_service::start_scripted_joined_service;
use crate::session::establishment::answer_steer::HeldAnswer;
use crate::session::inbound::{CodexNotification, CodexSessionInbound};
use crate::session::state::CodexSteerContent;
use crate::session::test_fixture::TestCodexSession;
use crate::session::test_fixture::messages::turn_completed;

// A held lead's continuation that still ran at the adoption and then ends live is written as the
// daemon's, not as the run's end: no move of the run, the run's deliveries' binding gone, the turn
// retired and its mark let go. Killed by the mark never set at the adoption, and by the mark never
// read at the turn's end (either way the frame completes the run).
#[tokio::test(start_paused = true)]
async fn a_held_leads_running_continuation_ends_without_ending_the_run() {
    let service = start_scripted_joined_service(Some(test_provider_account_id()));
    let mut session = TestCodexSession::start_on(service).await;
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let run_id = Box::pin(open_held_running_continuation(
        &mut session,
        folder.path(),
        RouteScript::Unregistered,
    ))
    .await;

    let ended = turn_completed(ADOPTED_THREAD, CONTINUATION_TURN, "completed");
    session.task.handle(queued(&ended)).await;

    assert_eq!(session.engine.moves_of_run(run_id), Vec::new());
    assert_eq!(
        turn_ends(&session.engine.calls()),
        (
            vec![cut_turn_end(run_id), continuation_end(run_id)],
            Vec::new()
        )
    );
    assert!(session.task.run_routes.binding_for(run_id).is_none());
    let record = &session.task.record;
    assert_eq!(record.active_turn_run(CONTINUATION_TURN), None);
    assert!(record.held_continuation_turn_ids.is_empty());
}

// The steer of the person's answers that Codex was handed but never echoed by its held
// continuation's end did not carry them: the end is the run's own, so the run completes as the turn
// ended, only the cut turn's end is the daemon's, and the queue is told to give the continue back.
// Killed by the held end kept for an unechoed answer steer (the run never moves, left running with
// no turn), and by the give-back dropped (the answers stay claimed by a lead that never read them).
#[tokio::test(start_paused = true)]
async fn an_unechoed_answer_steer_ends_the_lead_and_gives_its_answers_back() {
    let service = start_scripted_joined_service(Some(test_provider_account_id()));
    let mut session = TestCodexSession::start_on(service).await;
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let run_id = Box::pin(open_held_running_continuation(
        &mut session,
        folder.path(),
        RouteScript::Verified,
    ))
    .await;
    let message_id = new_message_id();
    session.task.record.answer_steer_by_turn_id.insert(
        CONTINUATION_TURN.to_owned(),
        HeldAnswer::new(
            sidekicks_provider::runtime_binding::store::mint_runtime_binding_id(),
            message_id,
            None,
        ),
    );
    let _registered = register_codex_steer(
        &mut session.task.record,
        run_id,
        None,
        message_id,
        CodexSteerContent::HeldAnswer,
    )
    .expect("the continuation takes a steer");

    let ended = turn_completed(ADOPTED_THREAD, CONTINUATION_TURN, "completed");
    session.task.handle(queued(&ended)).await;

    assert_eq!(
        session.engine.moves_of_run(run_id),
        vec![RunStateEntry::Completed {
            intended_close: None,
            structured_output: None,
        }]
    );
    assert_eq!(
        turn_ends(&session.engine.calls()),
        (vec![cut_turn_end(run_id)], Vec::new())
    );
    assert_eq!(*lock(&session.queue.continues_given_back), [run_id]);
    let record = &session.task.record;
    assert!(record.held_continuation_turn_ids.is_empty());
    assert!(record.answer_turn_owed_run_ids.is_empty());
}

// The held turn's end the daemon writes for `run_id`: the first turn the test's engine opened on
// the run, interrupted by the restart.
fn continuation_end(run_id: RunId) -> EngineCall {
    EngineCall::RecordDaemonTurnEnd(
        run_id,
        SafeInt::<1>::new(1).expect("one is a turn number"),
        TurnOutcome::Interrupted(Some(TurnEndCause::DaemonRestart)),
    )
}

// `frame` as the session's queue hands it to the session's task.
fn queued(frame: &Value) -> CodexSessionInbound {
    CodexSessionInbound::Frame(CodexNotification::without_limit(
        frame["method"]
            .as_str()
            .expect("a frame names its method")
            .to_owned(),
        to_raw_value(&frame["params"]).expect("the params are JSON"),
    ))
}

// Adopts the joined conversation for a lead waiting on its approval whose continuation still runs,
// which answers still running with the continuation marked held, then opens it, its record and
// routing becoming the test task's, so a frame handed to the task reaches the adopted conversation.
// Answers the lead's run.
async fn open_held_running_continuation(
    session: &mut TestCodexSession,
    folder: &Path,
    route: RouteScript,
) -> RunId {
    let run_id = new_run_id();
    let adoption = adopt(
        session,
        vec![lead_run(run_id, RunState::WaitingForApproval)],
        AdoptionScript {
            route,
            ..AdoptionScript::loaded_active(
                json!([cut_turn_listed()]),
                page_turn(CONTINUATION_TURN, "inProgress", ROOT_TURN),
            )
        },
    )
    .await;
    assert_eq!(adoption.answer_of(run_id), ProviderTurnAnswer::StillRunning);
    let established = adoption.established.expect("the session is established");
    assert!(
        established
            .record
            .held_continuation_turn_ids
            .contains(CONTINUATION_TURN)
    );
    let opened = session
        .establishment(folder)
        .open(established, UsageAxisCounts::default(), false)
        .await;
    session.task.record = opened.record;
    session.task.routing = opened.routing;
    run_id
}
