use serde_json::{Value, json};
use sidekicks_contracts::event::usage::UsageCostSource;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_provider::runtime_binding::test_store::test_provider_account_id;
use tokio_util::sync::CancellationToken;

use super::result;
use crate::session::scripted::held_calls::{helper_started, init};
use crate::session::scripted::{
    SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, binding_id, register_claude_price_list, settle,
};

// Fails when a helper's spend is recorded as the lead's, when a message read twice counts twice,
// when the lead's `result` does not raise its turn to the turn's own `usage`, or when the
// process-wide `modelUsage` is metered. Mutations: `record_metered` dropping the helper's id;
// `observe_message` adding each reading of one message; `confirm_turn` skipped; a row read from
// `modelUsage`.
#[tokio::test(start_paused = true)]
async fn a_helpers_usage_records_on_the_helper_and_the_lead_result_confirms_the_lead() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");

    session.frame(&init());
    session.frame(&helper_started("helper", "local_agent", "call-1"));
    session.frame(&usage_message("helper-message", Some("helper"), 100, 20));
    session.frame(&usage_message("lead-message", None, 10, 5));
    session.frame(&usage_message("lead-message", None, 10, 5));
    session.frame(&result(&json!({
        "usage": {"input_tokens": 10, "output_tokens": 8},
        "modelUsage": {"opus": {"inputTokens": 9_999, "outputTokens": 9_999}},
    })));
    settle().await;

    let metered: Vec<_> = session
        .usage
        .metered()
        .into_iter()
        .map(|metered| {
            (
                match metered.owner {
                    MeteredUsageOwner::Helper(subagent_id) => Some(subagent_id.as_str().to_owned()),
                    MeteredUsageOwner::Run | MeteredUsageOwner::Session => None,
                },
                metered.binding_id.expect("the request's run has a binding"),
                metered.delta.axis_deltas.input.unwrap_or(0),
                metered.delta.axis_deltas.output.unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        metered,
        [
            (Some("helper".to_owned()), binding_id("lead"), 100, 20),
            (None, binding_id("lead"), 10, 5),
            (None, binding_id("lead"), 0, 3),
        ]
    );
}

// Killed by dropping the balance, which records a 400-input row at the second result, by carrying
// the figure no row took to the model's next rows (two requests, 10,000 and 16,000), and by
// dropping it (no request at the second result).
#[tokio::test]
async fn rows_past_their_result_carry_a_balance_and_a_figure_with_no_row_is_recorded_at_once() {
    let scratch = tempfile::tempdir().expect("a scratch folder is made");
    let stop = CancellationToken::new();
    let session = ScriptedSession::new().await;
    register_claude_price_list(&session.price_list, &scratch, &stop).await;
    let opus = "claude-opus-5-5";

    session.hold_lead_turn("lead");
    session.frame(&init());
    session.frame(&priced_message("message-1", opus, 1_000, 500));
    session.frame(&opus_result(600, 500, 0.01, &[]));
    poll_until(|| session.usage.priced(), |priced| priced.len() == 1).await;
    session.hold_lead_turn("lead");
    session.frame(&opus_result(400, 0, 0.002, &[]));
    session.hold_lead_turn("lead");
    session.frame(&priced_message("message-2", opus, 1_000, 500));
    session.frame(&opus_result(1_000, 500, 0.014, &[]));
    // Each row is a request of its own, so the last result is priced once every row is.
    poll_until(
        || (session.usage.metered(), session.usage.priced()),
        |(metered, priced)| {
            let messages =
                (metered.iter()).filter(|row| row.delta.axis_deltas.input == Some(1_000));
            messages.count() == 2 && priced.len() == metered.len()
        },
    )
    .await;
    stop.cancel();

    let lead = binding_id("lead");
    assert_eq!(
        metered_rows(&session),
        [
            (true, lead.clone(), opus.to_owned(), 1_000, 500),
            (true, lead.clone(), opus.to_owned(), 0, 0),
            (true, lead, opus.to_owned(), 1_000, 500),
        ]
    );
    let account = test_provider_account_id().as_str().to_owned();
    let reported = |share: u64| {
        (
            UsageCostSource::ProviderReported,
            vec![(account.clone(), share)],
        )
    };
    assert_eq!(
        session.usage.priced_shares(),
        [reported(10_000), reported(2_000), reported(14_000)]
    );
}

// An assistant message on `model` of `input` and `output` tokens.
fn priced_message(message_id: &str, model: &str, input: u64, output: u64) -> Value {
    json!({
        "type": "assistant",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "message": {
            "id": message_id,
            "model": model,
            "role": "assistant",
            "content": [{"type": "text", "text": "working"}],
            "usage": {"input_tokens": input, "output_tokens": output},
        },
    })
}

// A lead `result` stating `input` and `output` tokens on Opus 5.5 at `cost_usd`, naming the steers
// `steers` settles.
fn opus_result(input: u64, output: u64, cost_usd: f64, steers: &[&str]) -> Value {
    result(&json!({
        "user_message_uuids": steers,
        "model_usage_since_last_result": {"claude-opus-5-5": {"inputTokens": input,
            "outputTokens": output, "costUSD": cost_usd, "costBasis": "list"}},
    }))
}

// Each metered row's owner, binding, model and input and output.
fn metered_rows(session: &ScriptedSession) -> Vec<(bool, RuntimeBindingId, String, u64, u64)> {
    session
        .usage
        .metered()
        .into_iter()
        .map(|metered| {
            let model = metered
                .delta
                .request
                .model_id
                .map(|model| model.as_str().to_owned());
            (
                matches!(metered.owner, MeteredUsageOwner::Run),
                metered.binding_id.expect("the request's run has a binding"),
                model.unwrap_or_default(),
                metered.delta.axis_deltas.input.unwrap_or(0),
                metered.delta.axis_deltas.output.unwrap_or(0),
            )
        })
        .collect()
}

fn usage_message(message_id: &str, agent_id: Option<&str>, input: u64, output: u64) -> Value {
    let mut frame = json!({
        "type": "assistant",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "message": {
            "id": message_id,
            "role": "assistant",
            "content": [{"type": "text", "text": "working"}],
            "usage": {"input_tokens": input, "output_tokens": output},
        },
    });
    if let (Some(frame), Some(agent_id)) = (frame.as_object_mut(), agent_id) {
        frame.insert("agent_id".to_owned(), Value::from(agent_id));
    }
    frame
}
