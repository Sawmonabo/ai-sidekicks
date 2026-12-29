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
                    MeteredUsageOwner::Helper(subagent_id)
                    | MeteredUsageOwner::HelperRun { subagent_id, .. } => {
                        Some(subagent_id.as_str().to_owned())
                    }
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

// A typed skill has no tool launch. The helper's notification can precede every
// forwarded message. The first two blocks share one request, whose final usage
// can arrive before stdout or after the second request has already opened.
#[rstest::rstest]
#[case::mirror_first(true)]
#[case::stdout_first(false)]
#[tokio::test(start_paused = true)]
async fn a_typed_fork_keeps_its_replayed_rows_and_final_usage_on_the_helper(
    #[case] mirror_first: bool,
) {
    use sidekicks_contracts::run::queue::MessageText;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_provider::driver::run_control::{ResumeRunParams, WaitingMessage};
    use sidekicks_provider::driver::test_registry::new_message_id;
    use sidekicks_provider::outbound_text::OutboundTextOrigin;
    use sidekicks_provider::run::delivery::LateAppendableRow;

    let session = ScriptedSession::new().await;
    let lead = session.hold_lead_turn("lead");
    session
        .parts
        .run_controls
        .resume_run(ResumeRunParams {
            independent_owner: None,
            session_id: session.session_id,
            run_id: lead,
            messages: vec![WaitingMessage {
                origin: OutboundTextOrigin::HumanText,
                id: new_message_id(),
                content: MessageText::new("/forkagent blue".to_owned()).expect("a typed skill"),
                attachments: Vec::new(),
                skills: Vec::new(),
            }],
            is_continuation_owed: false,
        })
        .await
        .expect("the slash command is sent");
    let input = session.channel.user_frames()[0]["uuid"].clone();
    let id = &session.live.provider_session_id;
    session.frame(&json!({
        "type":"command_lifecycle", "session_id":id, "command_uuid":input, "state":"started"
    }));
    session.frame(&json!({
        "type":"system", "subtype":"task_started", "session_id":id, "task_id":"fork",
        "task_type":"local_agent", "run_id":"1", "description":"/renamed",
        "is_backgrounded":false, "skip_transcript":true, "ambient":true, "spawn_depth":1
    }));
    settle().await;
    let child = session
        .start
        .routes
        .child_run_for(session.session_id, "fork")
        .expect("a typed fork is visible before its transcript arrives");
    let mut forwarded = Vec::new();
    let mut entries = Vec::new();
    for (message, input_tokens, output_tokens, content) in [
        ("first", 37, 12, json!({"type":"text","text":"checking"})),
        (
            "first",
            37,
            12,
            json!({"type":"tool_use","id":"read","name":"Read","input":{}}),
        ),
        ("second", 43, 19, json!({"type":"text","text":"done"})),
    ] {
        let mut row = usage_message(message, Some("fork"), input_tokens, 1);
        row["session_id"] = json!(id);
        row["uuid"] = json!(mint_uuid_v7().to_string());
        row["parent_tool_use_id"] = json!("forked-command-forkagent");
        row["message"]["content"] = json!([content]);
        forwarded.push(row.clone());
        row["message"]["usage"]["output_tokens"] = json!(output_tokens);
        entries.push(json!({
            "type":"assistant", "uuid":row["uuid"], "message":row["message"],
            "agentId":"fork", "isSidechain":true, "sessionId":id
        }));
    }
    let mirror = |entries: &[Value]| {
        session.frame(&json!({
            "type":"transcript_mirror",
            "filePath":format!("{id}/subagents/agent-fork.jsonl"),
            "entries":entries,
        }));
    };
    let split = if mirror_first { 2 } else { 0 };
    if mirror_first {
        mirror(&entries[..split]);
        settle().await;
        assert!(session.engine.deliveries().iter().any(|delivery| {
            matches!(&delivery.row, Some(LateAppendableRow::AgentToolCallInvoked(tool)) if tool.run_id == child)
        }));
    }
    session.frame(&json!({
        "type":"system", "subtype":"task_notification", "session_id":id, "task_id":"fork",
        "run_id":"1", "status":"completed", "summary":"finished"
    }));
    let mut initialized = init();
    initialized["session_id"] = json!(id);
    session.frame(&initialized);
    for row in &forwarded {
        session.frame(row);
    }
    mirror(&entries[split..]);
    session.frame(&result(
        &json!({"user_message_uuid":input, "local_command":"custom", "session_id":id}),
    ));
    settle().await;

    let rows: Vec<_> = session
        .engine
        .deliveries()
        .into_iter()
        .filter_map(|delivery| {
            let row = delivery.row?;
            if let LateAppendableRow::AgentMessageSent(text) = row {
                Some((text.run_id, "text"))
            } else if let LateAppendableRow::AgentToolCallInvoked(tool) = row {
                Some((tool.run_id, "tool"))
            } else if let LateAppendableRow::AgentSubagentCompleted(end) = row {
                Some((end.child_run_id?, "end"))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        rows,
        [
            (child, "text"),
            (child, "tool"),
            (child, "text"),
            (child, "end")
        ]
    );
    let mut total = (0, 0);
    for row in session.usage.metered() {
        assert!(matches!(row.owner, MeteredUsageOwner::Helper(agent) if agent.as_str() == "fork"));
        total.0 += row.delta.axis_deltas.input.unwrap_or(0);
        total.1 += row.delta.axis_deltas.output.unwrap_or(0);
    }
    assert_eq!(total, (80, 31));
}
