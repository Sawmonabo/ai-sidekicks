//! Parse each top-level member separately so a value nested too deeply for the JSON reader
//! leaves every other member available to the stream.

use std::collections::BTreeMap;

use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::delivery::messages::ClaudeMessageFrame;
use crate::event_normalizer::ClaudeWireFrameKind;

/// A parsed message has its own fields. Other frames expose only the members
/// that the stream still needs to read.
#[derive(Default)]
pub(super) struct ClaudeFrameBody {
    /// Top-level fields of a frame with no dedicated reader.
    pub(super) members: Map<String, Value>,
    /// The assistant or user message.
    pub(super) message: Option<ClaudeMessageFrame>,
}

impl ClaudeFrameBody {
    /// Streamed pieces have a dedicated reader. Commands were read on arrival.
    pub(super) fn read(kind: &ClaudeWireFrameKind, text: &str) -> Option<Self> {
        let mut body = Self::default();
        if matches!(
            kind,
            ClaudeWireFrameKind::Assistant | ClaudeWireFrameKind::User
        ) {
            body.message = Some(serde_json::from_str(text).ok()?);
        } else if !matches!(
            kind,
            ClaudeWireFrameKind::StreamEvent | ClaudeWireFrameKind::CommandLifecycle
        ) {
            body.members = read_frame_members(text)?;
        }
        Some(body)
    }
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
