use serde_json::{Value, json};
use sidekicks_contracts::run::id::RunId;

use super::super::helper_runs::tests::{child_runs, helper_ended, lifecycle_rows};
use super::super::tests::tool_call;
use crate::session::scripted::held_calls::{helper_started, init};
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle};

// A resume read before the `SendMessage` call it names waits: the call, landing first, hangs it
// under the calling helper's run with no correction; the helper's own frame, landing first, hangs
// it under the lead, and the call then moves its child run under the caller's run exactly once,
// so its end row goes there. Killed by never parking (the early resume starts under the lead
// before its call), by parking forever (either resume never starts), by sending no correction, by
// a correction per frame or call read (more than one), and by a correction that leaves the route
// beneath the lead (the late helper's end row sits on the lead's run).
#[tokio::test(start_paused = true)]
async fn a_resume_before_its_call_waits_for_the_call_or_the_helpers_next_frame() {
    let session = ScriptedSession::new().await;
    let lead_run = session.hold_lead_turn("lead");
    session.frame(&init());
    session.frame(&helper_started("caller", "local_agent", "call-caller"));
    session.frame(&helper_started("early", "local_agent", "call-early"));
    session.frame(&helper_started("late", "local_agent", "call-late"));
    session.frame(&helper_ended(
        "early",
        "call-early",
        "completed",
        "Reported",
    ));
    session.frame(&helper_ended("late", "call-late", "completed", "Reported"));
    settle().await;
    let caller_run = session
        .start
        .routes
        .child_run_for(session.session_id, "caller")
        .expect("the calling helper has its child run");

    session.frame(&helper_started("early", "local_agent", "send-early"));
    settle().await;
    assert_eq!(starts_of(&session, "early").len(), 1, "the resume waits");
    session.frame(&tool_call(
        "message-1",
        "send-early",
        "SendMessage",
        Some("caller"),
    ));
    session.frame(&helper_started("late", "local_agent", "send-late"));
    session.frame(&helper_text("message-2", "late"));
    session.frame(&helper_text("message-3", "late"));
    session.frame(&tool_call(
        "message-4",
        "send-late",
        "SendMessage",
        Some("caller"),
    ));
    session.frame(&helper_text("message-5", "late"));
    session.frame(&helper_ended(
        "late",
        "send-late",
        "completed",
        "Reported again",
    ));
    settle().await;

    let (lead, caller) = (Some(lead_run), Some(caller_run));
    assert_eq!(
        starts_of(&session, "early"),
        [
            (lead, Some("call-early".to_owned())),
            (caller, Some("send-early".to_owned())),
        ]
    );
    assert_eq!(
        starts_of(&session, "late"),
        [
            (lead, Some("call-late".to_owned())),
            (lead, Some("send-late".to_owned())),
        ]
    );
    let rows = lifecycle_rows(&session.engine.deliveries(), "late");
    let resumed_run = rows
        .get(2)
        .and_then(|&(_, _, child_run_id)| child_run_id)
        .expect("the late resume's start row names its child run");
    assert_eq!(corrections(&session), [(Some(resumed_run), caller)]);
    assert_eq!(
        rows.get(2..),
        Some(
            &[
                (true, lead_run, Some(resumed_run)),
                (false, caller_run, Some(resumed_run)),
            ][..]
        )
    );
}

// An assistant frame of the helper `agent_id`'s own, holding only text.
fn helper_text(message_id: &str, agent_id: &str) -> Value {
    json!({
        "type": "assistant",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "agent_id": agent_id,
        "message": {
            "id": message_id,
            "role": "assistant",
            "content": [{"type": "text", "text": "Working"}],
        },
    })
}

// Each parent correction as (the child run it moves, the run it moves it beneath), in order.
fn corrections(session: &ScriptedSession) -> Vec<(Option<RunId>, Option<RunId>)> {
    session
        .engine
        .deliveries()
        .iter()
        .filter(|delivery| delivery.kind == "childRunParentCorrected")
        .map(|delivery| (delivery.run_id, delivery.parent_run_id))
        .collect()
}

// Each start of the helper `agent_id` as (the run it went beneath, the call it named), in order.
fn starts_of(session: &ScriptedSession, agent_id: &str) -> Vec<(Option<RunId>, Option<String>)> {
    child_runs(&session.engine.deliveries())
        .into_iter()
        .filter(|read| read.helper == agent_id)
        .map(|read| (read.parent_run_id, read.start_call))
        .collect()
}
