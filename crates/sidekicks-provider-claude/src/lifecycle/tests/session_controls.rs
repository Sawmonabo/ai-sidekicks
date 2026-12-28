//! The session controls that run beside a session's own turns, reached through the driver: a side
//! question, a run started through the driver interface and its close, and a fork.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::wire::BoolLiteral;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::test_token;
use sidekicks_provider::driver::session_control::{
    CloseSessionParams, RequestedEffort, SessionCloseCause,
};
use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};
use sidekicks_provider::port::run_host::test_host::EngineCall;
use sidekicks_provider::run::delivery::LateAppendableRow;
use sidekicks_provider::run::state_entry::RunStateEntry;
use sidekicks_provider::usage_delta_accountant::UsageAxisCounts;

use super::start_params;
use crate::session::scripted::channel::{ScriptedAnswer, ScriptedChannel};
use crate::session::scripted::driver::{ScriptedDriver, create_params};
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, hand_scripted_frame, settle};
use crate::session::transport::declarations::{
    ClaudeMessageRequestFacts, ClaudeMessageUsageObservation, ClaudeModelCost,
};
use crate::spawn::launch::one_turn::{
    ClaudeOneTurnOutcome, ClaudeOneTurnReply, ClaudeOneTurnSpend,
};

// The full id the build resolves the session's `opus` to.
pub(super) const FULL_MODEL_ID: &str = "claude-opus-4-7";

// A one-turn reply answering `text`.
pub(super) fn one_turn_reply(text: &str) -> ClaudeOneTurnReply {
    ClaudeOneTurnReply {
        text: text.to_owned(),
        provider_message_id: None,
        provider_block: None,
        refusal: None,
        compaction_summary: None,
    }
}

// A one-turn process that answered `reply` having spent `spend`.
pub(super) fn one_turn_outcome(
    reply: ClaudeOneTurnReply,
    spend: Option<ClaudeOneTurnSpend>,
) -> ClaudeOneTurnOutcome {
    ClaudeOneTurnOutcome {
        reply: Ok(reply),
        spend,
    }
}

// What a one-turn process spent on Opus 5.5: each message's input and output, and the input,
// output and list cost in dollars its `result` states, where it states them.
pub(super) fn opus_spend(
    messages: &[(u64, u64)],
    stated: Option<(u64, u64, f64)>,
) -> ClaudeOneTurnSpend {
    let model_id = || FreeFormText::new("claude-opus-5-5".to_owned()).expect("a model id");
    let message = |(index, &(input, output)): (usize, &(u64, u64))| ClaudeMessageUsageObservation {
        message_id: format!("m{}", index + 1),
        counts: counts(input, output),
        request: ClaudeMessageRequestFacts {
            model_id: Some(model_id()),
            ..ClaudeMessageRequestFacts::default()
        },
    };
    ClaudeOneTurnSpend {
        thread_id: "one-turn".to_owned(),
        messages: messages.iter().enumerate().map(message).collect(),
        model_costs: stated.map(|(input, output, cost_usd)| {
            vec![ClaudeModelCost {
                model_id: model_id(),
                pricing_model_id: None,
                counts: counts(input, output),
                web_search_requests: None,
                cost_usd: Some(cost_usd),
                cost_basis: Some("list".to_owned()),
            }]
        }),
    }
}

// Input and output counts.
pub(super) fn counts(input: u64, output: u64) -> UsageAxisCounts {
    UsageAxisCounts {
        input: Some(input),
        output: Some(output),
        ..UsageAxisCounts::default()
    }
}

// The run ends the driver reported for `run_id`, in order.
fn run_ends(fixture: &ScriptedDriver, run_id: RunId) -> Vec<RunStateEntry> {
    fixture
        .engine
        .moves_of_run(run_id)
        .into_iter()
        .filter(|entry| {
            matches!(
                entry,
                RunStateEntry::Completed { .. }
                    | RunStateEntry::Interrupted { .. }
                    | RunStateEntry::Stopped { .. }
                    | RunStateEntry::Failed { .. }
            )
        })
        .collect()
}

// Killed by a close that leaves the run in flight with no end, by ending it through anything but
// the run engine's close, which marks it the daemon's intended close, and by a second end of a
// run the close already ended.
#[tokio::test(start_paused = true)]
async fn a_close_ends_the_run_in_flight_through_the_engines_close() {
    let fixture = ScriptedDriver::new();
    let session_id = new_session_id();
    let run_id = new_run_id();
    let driver: Arc<dyn ProviderDriver> = fixture.driver.clone();
    let channel = Arc::new(ScriptedChannel::default());
    fixture.starts.script_session(Arc::clone(&channel));
    let create = create_params(session_id);
    let model = create.model.clone();
    driver
        .create_session(create)
        .await
        .expect("the session opens");
    fixture.next_start().await;
    let mut params = start_params(&fixture, session_id, run_id);
    params.effort = Some(RequestedEffort::Level(test_token("xhigh")));
    channel.answer(
        "get_settings",
        ScriptedAnswer::Reply(json!({"applied": {"effort": "high"}})),
    );
    driver.start_run(params).await.expect("the run starts");
    assert!(channel.control_requests().iter().any(|request| {
        request["subtype"] == "apply_flag_settings" && request["settings"]["effortLevel"] == "xhigh"
    }));
    assert_eq!(
        driver
            .observed_binding_for(&session_id, model.as_str())
            .effort,
        Some(test_token("high"))
    );

    driver
        .close_session(CloseSessionParams {
            session_id,
            cause: SessionCloseCause::Person,
        })
        .await
        .expect("the session closes");
    settle().await;

    assert_eq!(
        fixture.engine.turn_ends(),
        [EngineCall::EndTurnOnClose(run_id)]
    );
    assert_eq!(run_ends(&fixture, run_id), []);
    assert!(
        driver
            .observed_binding_for(&session_id, model.as_str())
            .effort
            .is_none()
    );
}

// Killed by a close that stops taking its process's frames once the channel closes (the wait on
// the session's task deleted from `close_channel`): the reply and the `result` queued behind a held
// delivery would be dropped and the run would end through the close, not on its `result`; by a
// closing slot that refuses every frame; and by a `result` read after the close began that is not
// marked the daemon's intended close.
#[tokio::test(start_paused = true)]
async fn the_frames_read_before_the_close_ended_the_process_end_their_run_as_intended() {
    let fixture = ScriptedDriver::new();
    let session_id = new_session_id();
    let run_id = new_run_id();
    let driver: Arc<dyn ProviderDriver> = fixture.driver.clone();
    let channel = Arc::new(ScriptedChannel::default());
    fixture.starts.script_session(Arc::clone(&channel));
    driver
        .create_session(create_params(session_id))
        .await
        .expect("the session opens");
    let start = fixture.next_start().await;
    driver
        .start_run(start_params(&fixture, session_id, run_id))
        .await
        .expect("the run starts");
    // The start's settings reading posts off the session's task first; the hold is for the first
    // frame's delivery, which that task makes.
    settle().await;
    let release_engine = fixture.engine.hold_next_delivery();
    let release_close = channel.hold_next_close();

    let close = tokio::spawn({
        let driver = Arc::clone(&driver);
        async move {
            driver
                .close_session(CloseSessionParams {
                    session_id,
                    cause: SessionCloseCause::Person,
                })
                .await
        }
    });
    settle().await;
    let parts = fixture.driver.composed_parts().expect("composed");
    let routes = &parts.run_start.routes;
    for frame in [
        json!({"type": "system", "subtype": "init", "session_id": SCRIPTED_PROVIDER_SESSION_ID}),
        json!({
            "type": "assistant",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
            "message": {
                "id": "message-1",
                "role": "assistant",
                "content": [{"type": "text", "text": "the reply"}],
            },
        }),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "the reply",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        }),
    ] {
        hand_scripted_frame(&*start.listener, routes, session_id, &frame);
    }
    settle().await;
    drop(release_close);
    settle().await;
    assert!(
        !close.is_finished(),
        "the close waits for the session's task"
    );
    drop(release_engine);
    close
        .await
        .expect("the close task ends")
        .expect("the session closes");
    settle().await;

    assert_eq!(
        run_ends(&fixture, run_id),
        [RunStateEntry::Completed {
            intended_close: Some(BoolLiteral),
            structured_output: None,
        }]
    );
    let replies = fixture
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| matches!(delivery.row, Some(LateAppendableRow::AgentMessageSent(_))))
        .count();
    assert_eq!(replies, 1);
}
