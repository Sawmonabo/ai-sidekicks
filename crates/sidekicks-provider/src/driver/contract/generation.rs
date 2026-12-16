//! Structured, read-only generation outside the project and its conversation.

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use tokio_util::sync::CancellationToken;

/// The exact account, model and window selected for every pass in a request.
#[derive(Clone)]
pub struct GenerationTarget {
    /// The session paying for generation.
    pub session_id: SessionId,
    /// The usage binding for this call.
    pub binding_id: RuntimeBindingId,
    /// The selected account, held across all passes.
    pub account: ProviderAccountId,
    /// The model as listed on the account.
    pub model: ProviderModel,
}

impl GenerationTarget {
    /// Providers list the supported effort levels from lowest to highest.
    pub fn lowest_effort(&self) -> Option<&ProviderToken> {
        self.model.effort_levels.as_ref()?.first()
    }
}

/// The selected window and any separate per-message ceiling.
pub struct GenerationLimits {
    /// Context tokens reported by the provider.
    pub window: SafeInt<1>,
    /// Maximum characters in one message, if the provider imposes a separate cap.
    pub message_characters: Option<usize>,
}

/// A single generation pass with no conversation to resume.
pub struct GenerationRequest {
    /// Account, model and charge.
    pub target: GenerationTarget,
    /// The task and its input.
    pub prompt: String,
    /// The JSON Schema of the answer.
    pub output_schema: Map<String, Value>,
    /// Stops the pass when the caller goes away.
    pub cancel: CancellationToken,
}

/// A model's answer or explicit refusal. Operational failures travel as driver errors.
pub enum GenerationReply {
    /// The JSON answer.
    Answer(String),
    /// The provider's own explanation.
    Refused(String),
}
