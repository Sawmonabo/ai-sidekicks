//! One of the person's waiting messages moved to another run than the one it was sent toward, and
//! the `user.message.moved` event that records it, so its row goes with the run that holds it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::QueueItemId;
use crate::run::id::RunId;
use crate::session::id::SessionId;

/// The `user.message.moved` payload: a message the person sent waits now for `run_id`, not the run
/// its `user.message.sent` names, so its row takes that run and that run's standing at the move.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserMessageMovedPayload {
    /// The session.
    pub session_id: SessionId,
    /// The message's queue item, which its `user.message.sent` names.
    pub queue_item_id: QueueItemId,
    /// The run that holds it now.
    pub run_id: RunId,
}
