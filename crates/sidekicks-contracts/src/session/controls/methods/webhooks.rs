//! A person's explicit grants for incoming events. Only creation reveals a credential.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::session::id::SessionId;
use crate::session::messaging::SessionWebhookId;
use crate::typescript::ts_constants;
use crate::wire::list::UniqueList;
use crate::wire::text::FreeFormText;
use crate::workflow::definition::builder::WorkflowWebhookToken;

ts_constants! {
    /// Maximum number of event names one session webhook accepts.
    pub const SESSION_WEBHOOK_EVENT_LIMIT: usize = 16;
}

/// The exact event names selected for one webhook grant.
pub type SessionWebhookEvents = UniqueList<FreeFormText<64>, 1, SESSION_WEBHOOK_EVENT_LIMIT>;

/// The source label and event names the person chooses for one session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWebhookCreateRequest {
    /// The receiving session.
    pub session_id: SessionId,
    /// The verified source label kept with every event.
    pub source: FreeFormText<64>,
    /// Exact, case-sensitive event names.
    #[garde(dive)]
    pub events: SessionWebhookEvents,
}

/// One active subscription, without the token or its digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWebhook {
    /// The non-secret route component.
    pub subscription_id: SessionWebhookId,
    /// The source the person authorized.
    pub source: FreeFormText<64>,
    /// The events allowed through this route.
    #[garde(dive)]
    pub events: SessionWebhookEvents,
    /// False after a change of conversation or payer. A new opt-in is required.
    pub available: bool,
}

/// The subscriptions in this session, in creation order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWebhookListResponse {
    /// The receiving session.
    pub session_id: SessionId,
    /// Each independently revocable grant.
    #[garde(dive)]
    pub subscriptions: Vec<SessionWebhook>,
}

/// The only reply that includes the original bearer token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWebhookCreateResponse {
    /// The receiving session.
    pub session_id: SessionId,
    /// The new grant.
    #[garde(dive)]
    pub subscription: SessionWebhook,
    /// The listener's redacted credential type, shown once.
    pub token: WorkflowWebhookToken,
}

/// Stop one grant without changing any other source or session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, garde::Validate)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[garde(allow_unvalidated)]
pub struct SessionWebhookRevokeRequest {
    /// The session the person is viewing.
    pub session_id: SessionId,
    /// The exact grant to remove.
    pub subscription_id: SessionWebhookId,
}
