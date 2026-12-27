//! One question about an exact conversation. The caller owns the task and
//! the receiving computer supplies both the copy and its provider account.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::PeerTarget;
use crate::wire::text::FreeFormText;

/// A question for a hidden, read-only copy on the receiving computer.
#[derive(Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionPeerAskRequest {
    /// The conversation reported before the calling session chose it.
    pub target: PeerTarget,
    /// The same self-contained question accepted by the provider-facing tool.
    pub question: FreeFormText<{ usize::MAX }>,
}
