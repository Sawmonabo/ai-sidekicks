//! A routed frame as the stream reads it, parsed once: a message into the members its rows read, a
//! streamed piece or command left to its own reader, and any other frame into its top-level
//! members. Those are walked once without building their values, then each becomes a value; one
//! nested deeper than a value can be built is left out, so no frame the reader passed is refused
//! and no reader takes its raw text for a value.

use std::collections::BTreeMap;

use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::delivery::messages::ClaudeMessageFrame;

/// One frame's body, as its kind is read.
pub(super) enum ClaudeFrameBody {
    /// An `assistant` or `user` frame.
    Message(ClaudeMessageFrame),
    /// A streamed piece has its own reader. The frame observation already holds commands.
    NoMembers,
    /// Any other frame's top-level members.
    Members(Map<String, Value>),
}

/// The members of the frame `text`; `None` when it is no JSON object.
pub(crate) fn read_frame_members(text: &str) -> Option<Map<String, Value>> {
    let members: BTreeMap<String, Box<RawValue>> = serde_json::from_str(text).ok()?;
    Some(
        members
            .into_iter()
            .filter_map(|(name, member)| Some((name, serde_json::from_str(member.get()).ok()?)))
            .collect(),
    )
}
