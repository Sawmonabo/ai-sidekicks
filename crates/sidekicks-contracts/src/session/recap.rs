//! Automatic catch-up for the conversation left open while the window is unfocused.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::session::event_cursor::EventCursor;
use crate::session::id::SessionId;
use crate::typescript::{Definition, TypeScriptModule};
use crate::wire::instant::WireInstant;
use crate::wire::integer::SafeInt;
use crate::wire::text::FreeFormText;

/// Longest summary in code points. A provider may use a smaller limit.
pub const SUMMARY_MAX_CHARS: usize = 700;
/// Longest optional next step in code points.
pub const NEXT_ACTION_MAX_CHARS: usize = 200;

/// The selected conversation and the start of this uninterrupted absence.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRecapRequest {
    /// The session that remains selected.
    pub session_id: SessionId,
    /// The latest event seen by the session subscription.
    pub cursor: EventCursor,
    /// When the window lost focus.
    #[garde(dive)]
    pub away_since: WireInstant,
}

/// A short account of the session's recent visible exchanges.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionRecapText {
    /// Last completed lead turn, stable across unrelated usage updates and revisits.
    pub turn_cursor: EventCursor,
    /// What the conversation was about and where it stopped.
    pub summary: FreeFormText<SUMMARY_MAX_CHARS>,
    /// An agreed next action or open question, if any.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<FreeFormText<NEXT_ACTION_MAX_CHARS>>")]
    pub next_action: Option<FreeFormText<NEXT_ACTION_MAX_CHARS>>,
}

/// A recap, a later eligibility check, or neither when the session is ineligible.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionRecapResponse {
    /// Text valid only while the same conversation remains current.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SessionRecapText>")]
    pub recap: Option<SessionRecapText>,
    /// Milliseconds until another check if still away. Null ends scheduling.
    #[serde(deserialize_with = "crate::wire::nullable")]
    #[schemars(with = "crate::wire::NullableSchema<SafeInt<1>>")]
    pub check_after_ms: Option<SafeInt<1>>,
}

/// The module's TypeScript face.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "session/recap",
    doc: "Automatic recaps of an unfocused session.",
    definitions: &[
        Definition::read::<SessionRecapRequest>(),
        Definition::read::<SessionRecapText>(),
        Definition::read::<SessionRecapResponse>(),
    ],
    constants: &[],
    method_tables: &[],
};
