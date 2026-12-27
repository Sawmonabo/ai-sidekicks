use std::sync::Arc;

use futures::FutureExt as _;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::run::queue::MessageText;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    CompactContextParams, RunOpeningItem,
};
use sidekicks_provider::driver::run_control::{ApplyInterventionParams, SteerPayload, SteerRank};
use sidekicks_provider::driver::test_registry::{new_message_id, new_run_id};
use sidekicks_provider::port::run_host::test_host::EngineCall;
use sidekicks_provider::run::delivery::LateAppendableRow;

use super::result;
use crate::session::scripted::held_calls::init;
use crate::session::scripted::{SCRIPTED_PROVIDER_SESSION_ID, ScriptedSession, settle};
use crate::session::transport::user_message::ClaudeWriteDelivery;

// Killed by opening no run for a turn Claude Code starts while the session's own `/compact` holds
// the turn (its answer lands under no run), by opening a second run for the command's own turn, by
// settling the command's call at the first run's end (the call then fails before its boundary),
// by that run's end freeing the turn rather than handing it back to the command where the task
// took the turn between the two turns, and by keeping a hold at the end.
#[rstest]
#[case::read_ahead_of_the_task(false)]
#[case::settled_between_the_turns(true)]
#[tokio::test(start_paused = true)]
async fn a_turn_claude_code_starts_while_its_compaction_waits_keeps_its_rows(
    #[case] is_settled_between: bool,
) {
    let session = Arc::new(ScriptedSession::new().await);
    session.live.commands.initialize(
        crate::spawn::launch::initialize_reply::read_claude_initialize_declaration(Some(
            &serde_json::value::to_raw_value(&serde_json::json!({
                 "commands": [{"name":"compact", "builtin":true}]
            }))
            .expect("Claude declares its builtin"),
        ))
        .commands,
    );
    let compacting = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .driver
                .compact_context(CompactContextParams {
                    session_id: session.session_id,
                    run_id: None,
                })
                .await
        })
    };
    settle().await;
    let frames = session.channel.user_frames();
    assert_eq!(frames.len(), 1, "one user frame is written: {frames:?}");
    assert_eq!(frames[0]["message"]["content"], "/compact");
    let command_uuid = frames[0]["uuid"]
        .as_str()
        .expect("the command carries its uuid")
        .to_owned();

    session.frame(&command_lifecycle(&command_uuid, "queued"));
    // A turn Claude Code starts by itself, as for a background task that ended, before the
    // queued command's own.
    session.frame(&init());
    session.frame(&json!({
        "type": "assistant",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "message": {
            "id": "answer-message",
            "role": "assistant",
            "content": [{"type": "text", "text": "The build finished."}],
        },
    }));
    session.frame(&result(
        &json!({"num_turns": 1, "terminal_reason": "completed"}),
    ));
    if is_settled_between {
        settle().await;
        // The run's end hands the turn back to the command still waiting for its own.
        assert!(session.start.routes.is_turn_held(session.session_id));
        assert_eq!(session.start.routes.lead_run_on(session.session_id), None);
    }
    for frame in compaction_turn(&command_uuid) {
        session.frame(&frame);
    }
    settle().await;

    let run_id = session
        .engine
        .first_daemon_turn_run()
        .expect("the turn Claude Code started opens a run");
    let started = session
        .engine
        .calls()
        .into_iter()
        .filter(|call| matches!(call, EngineCall::StartDaemonTurn(_)))
        .count();
    assert_eq!(started, 1, "the command's own turn opens no run");
    let answer_runs: Vec<_> = session
        .engine
        .deliveries()
        .into_iter()
        .filter_map(|delivery| {
            let Some(LateAppendableRow::AgentMessageSent(payload)) = delivery.row else {
                return None;
            };
            Some(payload.run_id)
        })
        .collect();
    assert_eq!(
        answer_runs,
        [run_id],
        "the answer lands under the turn's run"
    );
    assert_eq!(
        compacting
            .await
            .expect("the compaction's task ends")
            .expect("the compaction is answered"),
        CompactionAnswer::Applied {}
    );
    assert!(!session.start.routes.is_turn_held(session.session_id));
}

// Killed by a wait on a session whose turn nothing kept yet never answering (the first compaction
// after a daemon start would hand nothing), by writing the steer before the session's `/compact`
// is written (Claude Code would run it ahead of the command), by writing it without the `later`
// mark (it would join the command's own turn), and, where the command never left, by writing it
// anyway or refusing it as no live run, which marks the message not delivered rather than leaving
// it for the run's own start.
#[rstest]
#[case::command_written(true)]
#[case::command_unsent(false)]
#[tokio::test(start_paused = true)]
async fn a_steer_for_the_run_a_compaction_runs_first_for_follows_the_written_command(
    #[case] is_command_written: bool,
) {
    let session = Arc::new(ScriptedSession::new().await);
    session.live.commands.initialize(
        crate::spawn::launch::initialize_reply::read_claude_initialize_declaration(Some(
            &serde_json::value::to_raw_value(&serde_json::json!({
                 "commands": [{"name":"compact", "builtin":true}]
            }))
            .expect("Claude declares its builtin"),
        ))
        .commands,
    );
    let run_id = new_run_id();
    let message_id = new_message_id();
    let turn_changed = session.driver.when_turn_changes(session.session_id);
    let command_write = session.channel.hold_next_user_write();
    if !is_command_written {
        session
            .channel
            .fail_next_user_write(ClaudeWriteDelivery::Unsent);
    }
    let compacting = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .driver
                .compact_context(CompactContextParams {
                    session_id: session.session_id,
                    run_id: Some(run_id),
                })
                .await
        })
    };
    settle().await;
    let steering = {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            session
                .interventions
                .apply_intervention(ApplyInterventionParams::Steer {
                    target_run_id: run_id,
                    expected_run_version: SafeInt::new(0).expect("zero is a run version"),
                    client_idempotency_key: message_id,
                    payload: SteerPayload {
                        origin: sidekicks_provider::outbound_text::OutboundTextOrigin::HumanText,
                        item: RunOpeningItem::Message {
                            content: MessageText::new("Then look again".to_owned())
                                .expect("a test message fits"),
                            attachments: Vec::new(),
                            skills: Vec::new(),
                        },
                        expected_turn_id: None,
                        requires_build: false,
                        rank: SteerRank::AfterTurn,
                    },
                })
                .await
        })
    };
    settle().await;
    let has_turn_changed = turn_changed.now_or_never().is_some();
    let frames_while_the_command_writes = session.channel.user_frames().len();
    command_write.send(()).expect("the command's write waits");
    let steered = steering.await.expect("the steer's task ends");
    let frames = session.channel.user_frames();

    assert!(
        has_turn_changed,
        "the command's hold is the session's first turn change"
    );
    assert_eq!(
        frames_while_the_command_writes, 1,
        "only `/compact` is written"
    );
    assert_eq!(frames[0]["message"]["content"], "/compact");
    if is_command_written {
        steered.expect("the steer follows the command");
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[1]["uuid"], json!(message_id.to_string()));
        assert_eq!(frames[1]["priority"], json!("later"));
    } else {
        let refused = steered.expect_err("the steer waits for the run's own start");
        assert!(
            matches!(&refused, DriverError::SteerTurnEnded(ended) if ended.run_id == run_id),
            "{refused:?}"
        );
        assert_eq!(frames.len(), 1, "{frames:?}");
        let compacted = compacting.await.expect("the compaction's task ends");
        assert!(
            matches!(compacted, Ok(CompactionAnswer::Failed { .. })),
            "{compacted:?}"
        );
    }
}

// Claude Code's report that the message written under `command_uuid` moved to `state`.
fn command_lifecycle(command_uuid: &str, state: &str) -> Value {
    json!({
        "type": "command_lifecycle",
        "session_id": SCRIPTED_PROVIDER_SESSION_ID,
        "command_uuid": command_uuid,
        "state": state,
    })
}

// The frames of the turn Claude Code runs the `/compact` written under `command_uuid` in, from its
// start through its end.
fn compaction_turn(command_uuid: &str) -> Vec<Value> {
    vec![
        command_lifecycle(command_uuid, "started"),
        json!({
            "type": "system",
            "subtype": "status",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
            "status": "compacting",
        }),
        json!({
            "type": "system",
            "subtype": "status",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
            "status": null,
            "compact_result": "success",
        }),
        json!({
            "type": "system",
            "subtype": "init",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
            "model": "opus",
            "user_message_uuids": [command_uuid],
        }),
        json!({
            "type": "system",
            "subtype": "compact_boundary",
            "session_id": SCRIPTED_PROVIDER_SESSION_ID,
            "uuid": "boundary-1",
            "compact_metadata": {"trigger": "manual", "pre_tokens": 4000, "post_tokens": 900},
        }),
        result(&json!({
            "num_turns": 0,
            "result": "",
            "user_message_uuid": command_uuid,
            "user_message_uuids": [command_uuid],
            "local_command": "compact",
        })),
        command_lifecycle(command_uuid, "completed"),
    ]
}
