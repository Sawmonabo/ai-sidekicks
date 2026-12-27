//! Session event subscription. Only an explicit resume asks for the catch-up boundary.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::SessionStreamChange;
use crate::jsonrpc::streaming::STREAM_FRAME_MAX_CHANGES;
use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::wire::True;
use crate::wire::list::BoundedVec;

/// The `session.event.subscribe` input: the session to follow and an `afterCursor` to catch up
/// from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionEventSubscribeRequest {
    /// The session.
    pub session_id: SessionId,
    /// Catch up from after this position.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "EventCursor")]
    pub after_cursor: Option<EventCursor>,
    /// Mark the page that reaches the opening head, even if it has no visible changes.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::wire::present"
    )]
    #[schemars(with = "True")]
    pub report_catch_up: Option<True>,
}

/// Changes in log order or the head a stream was moved to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SessionStreamFrame {
    /// One batch of changes since the previous frame.
    Changes {
        /// Every change has its own cursor.
        #[garde(dive)]
        changes: BoundedVec<SessionStreamChange, 1, STREAM_FRAME_MAX_CHANGES>,
    },
    /// The last batch through the head observed when this subscription opened.
    CaughtUp {
        /// Empty when no event is owed or every remaining event was omitted.
        #[garde(dive)]
        changes: BoundedVec<SessionStreamChange, 0, STREAM_FRAME_MAX_CHANGES>,
    },
    /// The reader needs a snapshot before following from here.
    Behind {
        /// The head the stream carries on from.
        #[garde(skip)]
        head_cursor: EventCursor,
    },
}
