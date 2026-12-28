//! The one builder and writer of the queue items tests queue, in this crate's and other crates'
//! tests.

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_store::database::writer::DatabaseWriter;

use crate::queue_store::{
    NewQueueItem, QueueItemBody, QueueMessageBody, insert_queue_item_statement,
};

/// A message carrying only `text`.
pub fn words(text: &str) -> QueueMessageBody {
    QueueMessageBody {
        followup: None,
        bridge_task: None,
        agent_message: None,
        content: MessageText::new(text.to_owned()).expect("a test message"),
        attachments: None,
        skills: None,
        skill_picks: None,
        mentions: Vec::new(),
        file_mentions: Vec::new(),
        agent_picks: Vec::new(),
        answers_question_id: None,
        picked_labels: None,
        output_speed_for_turn: None,
        workspace_id: None,
    }
}

/// An item carrying `body` for `run_id` of `session_id`, under a fresh id and a fresh send key,
/// replacing none. A message comes from a device, as the person's drafts do.
pub fn test_queue_item(session_id: SessionId, run_id: RunId, body: QueueItemBody) -> NewQueueItem {
    NewQueueItem {
        id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id"),
        session_id,
        device_id: body
            .as_message()
            .map(|_| DeviceId::new("device-1".to_owned()).expect("a test device id")),
        body,
        child_handle: None,
        target_run_id: run_id,
        client_idempotency_key: Some(
            ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client key"),
        ),
        request_digest: None,
        replaces_queue_item_id: None,
        now: WireInstant::now(),
    }
}

/// Queues `item` through `writer`, after every one before it, and answers its id.
pub async fn write_item(writer: &DatabaseWriter, item: &NewQueueItem) -> QueueItemId {
    writer
        .write(vec![insert_queue_item_statement(item)])
        .await
        .expect("the test queues its item");
    item.id
}

/// Queues an item carrying `body` for `run_id` of `session_id` through `writer`, as
/// [`test_queue_item`] builds it, and answers its id.
pub async fn insert_item(
    writer: &DatabaseWriter,
    session_id: SessionId,
    run_id: RunId,
    body: QueueItemBody,
) -> QueueItemId {
    write_item(writer, &test_queue_item(session_id, run_id, body)).await
}
