//! Send's take of the staged set: the write that queues a message also unstages the files it
//! carries, so no device sees a sent file still staged, while a file staged after the press stays.

use std::borrow::Cow;

use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{NewQueueItem, QueueItemBody};

const TAKE_SENT_ATTACHMENTS_SQL: &str = "DELETE FROM session_staged_attachments
  WHERE session_id = @sessionId
    AND artifact_id IN (SELECT value FROM json_each(@artifactIds))";

/// The statement that unstages the files `item` carries from its session's staged set, written in
/// the item's own write; `None` for an item that carries no files. It never refuses: a file no
/// longer staged is simply not there to take.
pub fn take_sent_attachments_statement(item: &NewQueueItem) -> Option<WriteStatement> {
    let QueueItemBody::Message(message) = &item.body else {
        return None;
    };
    unstage_statement(item.session_id, &message.attachments.as_ref()?.0)
}

/// Remove only the files accepted in this send, in the same transaction as the message.
pub fn unstage_statement(
    session_id: SessionId,
    artifact_ids: &[ArtifactId],
) -> Option<WriteStatement> {
    if artifact_ids.is_empty() {
        return None;
    }
    let artifact_ids =
        serde_json::to_string(artifact_ids).expect("artifact ids serialize to a JSON array");
    Some(WriteStatement {
        sql: Cow::Borrowed(TAKE_SENT_ATTACHMENTS_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session_id.text().as_str()),
            text_binding("@artifactIds", &artifact_ids),
        ]),
        expected_row_count: None,
    })
}
