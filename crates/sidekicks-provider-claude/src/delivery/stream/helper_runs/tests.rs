use serde_json::{Value, json};
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::port::run_host::test_host::RecordedDelivery;
use sidekicks_provider::run::delivery::LateAppendableRow;

use crate::session::scripted::held_calls::{helper_started, init};
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle};

/// One child run delivery as a test reads it.
#[derive(Debug, PartialEq)]
pub(in super::super) struct ChildRunRead {
    /// The helper's agent id.
    pub(in super::super) helper: String,
    /// The run it starts beneath.
    pub(in super::super) parent_run_id: Option<RunId>,
    /// The helper that launched it.
    pub(in super::super) launcher: Option<String>,
    /// What it was started as.
    pub(in super::super) role: Option<String>,
    /// The call that started it.
    pub(in super::super) start_call: Option<String>,
}

/// A helper's `task_started`, launched by the helper `parent` where one is named, started as
/// `role` where one is named.
pub(in super::super) fn nested_start(
    task_id: &str,
    call_id: &str,
    parent: Option<&str>,
    role: Option<&str>,
) -> Value {
    let mut frame = helper_started(task_id, "local_agent", call_id);
    if let Some(parent) = parent {
        frame["parent_task_id"] = json!(parent);
    }
    if let Some(role) = role {
        frame["subagent_type"] = json!(role);
    }
    frame
}

/// Each child run delivery, in order.
pub(in super::super) fn child_runs(deliveries: &[RecordedDelivery]) -> Vec<ChildRunRead> {
    deliveries
        .iter()
        .filter(|delivery| delivery.kind == "childRun")
        .map(|delivery| {
            let subagent = delivery
                .subagent
                .clone()
                .expect("a child run delivery names its helper");
            ChildRunRead {
                helper: subagent.subagent_id.as_str().to_owned(),
                parent_run_id: delivery.parent_run_id,
                launcher: subagent
                    .parent_subagent_id
                    .map(|parent| parent.as_str().to_owned()),
                role: subagent.role.map(|role| role.as_str().to_owned()),
                start_call: subagent.start_call_id.map(|call| call.as_str().to_owned()),
            }
        })
        .collect()
}

/// Each lifecycle row of the helper `agent_id` as (is a start, the run it sits on, its child
/// run).
pub(in super::super) fn lifecycle_rows(
    deliveries: &[RecordedDelivery],
    agent_id: &str,
) -> Vec<(bool, RunId, Option<RunId>)> {
    deliveries
        .iter()
        .filter_map(|delivery| {
            if let Some(LateAppendableRow::AgentSubagentStarted(payload)) = &delivery.row {
                Some((true, payload))
            } else if let Some(LateAppendableRow::AgentSubagentCompleted(payload)) = &delivery.row {
                Some((false, payload))
            } else {
                None
            }
        })
        .filter(|(_, payload)| payload.subagent_id.as_str() == agent_id)
        .map(|(is_start, payload)| (is_start, payload.run_id, payload.child_run_id))
        .collect()
}

/// The `task_notification` that ends the helper `task_id` with `status`.
pub(in super::super) fn helper_ended(
    task_id: &str,
    call: &str,
    status: &str,
    summary: &str,
) -> Value {
    json!({
        "type": "system",
        "subtype": "task_notification",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "task_id": task_id,
        "tool_use_id": call,
        "status": status,
        "summary": summary,
    })
}

// A foreground helper whose launcher has not started yet waits on its call under the lead; the
// launcher's answer to that call, held until the launcher starts, writes the helper's end row,
// naming its child run, once the start releases it. Killed by reading a released frame for its
// metering alone (no end row).
#[tokio::test(start_paused = true)]
async fn a_held_frame_that_ends_a_helper_writes_its_end_once_released() {
    let session = ScriptedSession::new().await;
    let lead_run = session.hold_lead_turn("lead");
    session.frame(&init());
    let mut nested = nested_start("c", "call-c", Some("p"), None);
    nested["is_backgrounded"] = json!(false);
    session.frame(&nested);
    session.frame(&json!({
        "type": "user",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "agent_id": "p",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "call-c", "content": "Planned"}],
        },
    }));
    settle().await;
    let waiting_run = session.start.routes.child_run_for(session.session_id, "c");
    assert!(
        waiting_run.is_some(),
        "the waiting helper has its child run"
    );
    assert_eq!(
        lifecycle_rows(&session.engine.deliveries(), "c"),
        [(true, lead_run, waiting_run)]
    );

    session.frame(&nested_start("p", "call-p", None, None));
    settle().await;

    assert_eq!(
        lifecycle_rows(&session.engine.deliveries(), "c"),
        [
            (true, lead_run, waiting_run),
            (false, lead_run, waiting_run)
        ]
    );
}
