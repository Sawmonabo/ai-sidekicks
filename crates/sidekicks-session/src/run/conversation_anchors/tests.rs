use serde_json::json;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_provider::driver::record_reading::{ConversationAnchor, RecordAnchor};
use sidekicks_store::events::session::read::SessionEventReads;
use sidekicks_store::events::test_log::SessionTestLog;

use super::{ConversationRuns, read_conversation_anchors};
use crate::run::engine::tests::minted_item;
use crate::run::schema::schema_parts;

// Run A takes turn 1 (`call-1`, then `msg-1` in two pieces) and turn 2 (`call-2`); an accepted
// rollback to position 1 supersedes turn 2, A advances to a new turn (`msg-3`), and a fourth
// message is canceled before delivery. The anchors are turn 1's and the new turn's, in log order,
// with the run and sequence of each. Killed by the superseded filter deleted (turn 2 and `call-2`
// come back), a reordered read, and a step's id dropped.
#[test]
fn two_turns_read_oldest_first_and_a_superseded_turn_is_left_out() {
    let log = SessionTestLog::new(schema_parts());
    let session_id = log.session_id;
    let run_id = log.run_id;
    let queue_item_event = |event_type: &str, item: QueueItemId, state: &str| {
        let mut payload = json!({
            "sessionId": session_id,
            "queueItemId": item,
            "state": state,
        });
        if state == "admitted" {
            payload["runId"] = json!(run_id);
        }
        log.write(json!({ "type": event_type, "payload": payload }), None);
    };
    let send = |item: QueueItemId| {
        let sequence = log
            .write(
                json!({
                    "type": "user.message.sent",
                    "payload": {
                        "sessionId": session_id,
                        "queueItemId": item,
                        "runId": run_id,
                        "actor": "device-1",
                        "deviceId": "device-1",
                        "message": "Go on",
                        "firstWords": "Go on",
                    },
                }),
                None,
            )
            .0;
        queue_item_event("agent.queueItem.admitted", item, "admitted");
        sequence
    };
    let turn_started = |turn_number: u64| {
        log.write(
            json!({
                "type": "agent.turn.started",
                "payload": {
                    "sessionId": session_id,
                    "runId": run_id,
                    "runVersion": 1,
                    "turnNumber": turn_number,
                },
            }),
            None,
        );
    };
    let tool_call =
        |tool_call_id: &str| log.tool_row("agent.toolCall.invoked", tool_call_id, &json!({}), None);
    let first_item = minted_item();
    let second_item = minted_item();
    let third_item = minted_item();
    let canceled_item = minted_item();

    let first_sent = send(first_item);
    turn_started(1);
    let first_call = tool_call("call-1");
    let first_message = log.reply("msg-1", None, "Done").0;
    log.reply("msg-1", None, "Done");
    send(second_item);
    turn_started(2);
    tool_call("call-2");
    log.write(
        json!({
            "type": "agent.run.rolledBack",
            "payload": {
                "sessionId": session_id,
                "runId": run_id,
                "runVersion": 2,
                "targetPosition": 1,
            },
        }),
        None,
    );
    let third_sent = send(third_item);
    turn_started(3);
    let third_message = log.reply("msg-3", None, "Done").0;
    send(canceled_item);
    queue_item_event("agent.queueItem.canceled", canceled_item, "canceled");

    let reader = log.reader();
    let snapshot = reader.unchecked_transaction().expect("a snapshot");
    let head = SessionEventReads::new(&snapshot, |_| None)
        .read_head(&session_id)
        .expect("the log reads")
        .expect("a head");
    let (anchors, _) = read_conversation_anchors(
        &snapshot,
        &session_id,
        head,
        &ConversationRuns::only(run_id),
        None,
    )
    .expect("the anchors read");

    let anchor = |anchor: RecordAnchor, sequence: i64| ConversationAnchor {
        anchor,
        run_id,
        sequence,
    };
    assert_eq!(
        anchors,
        vec![
            anchor(RecordAnchor::TurnOpening(first_item), first_sent),
            anchor(
                RecordAnchor::Tool {
                    id: "call-1".to_owned(),
                    server: None,
                    ending: None,
                },
                first_call
            ),
            anchor(
                RecordAnchor::Step {
                    kind: SessionEventType::AgentMessageSent,
                    block: None,
                    id: "msg-1".to_owned()
                },
                first_message
            ),
            anchor(RecordAnchor::TurnOpening(third_item), third_sent),
            anchor(
                RecordAnchor::Step {
                    kind: SessionEventType::AgentMessageSent,
                    block: None,
                    id: "msg-3".to_owned()
                },
                third_message
            ),
        ]
    );
}
