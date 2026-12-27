//! The effort a session's provider is asked to run at, read from the stored token where it enters
//! the driver contract: code matches on the type, and only `from_token` reads the word.

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::{AUTO_EFFORT, ProviderToken};
use sidekicks_contracts::agent::provider_binding::EffortToggleSelection;
use sidekicks_contracts::provider::driver::capabilities::{ProviderModel, find_provider_model_row};

use crate::driver::capabilities::model_for_binding;
use crate::driver::error_causes::ProviderAxisInvalid;

/// The effort a provider is asked to run a session at: the model's own default level, which the
/// effort control calls `auto`, or one level in the provider's own word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestedEffort {
    /// The model's own default level.
    ModelDefault,
    /// One level, in the provider's word.
    Level(ProviderToken),
}

impl RequestedEffort {
    /// A settled binding with no effort clears an old choice. Retries carrying
    /// neither model nor effort keep the request already on the conversation.
    pub fn changes_for_turn(
        requested: Option<&Self>,
        running: Option<&Self>,
        has_settled_model: bool,
    ) -> bool {
        (has_settled_model || requested.is_some()) && requested != running
    }

    /// Reads a stored effort token: `auto` is the model's default, any other word a level.
    pub fn from_token(token: ProviderToken) -> Self {
        if token.as_str() == AUTO_EFFORT {
            Self::ModelDefault
        } else {
            Self::Level(token)
        }
    }
}

/// A conversation survives a new run and connection. Never expose its resume handle to a picker.
pub fn conversation_key(handle: &str) -> ProviderToken {
    ProviderToken::new(blake3::hash(handle.as_bytes()).to_hex().to_string())
        .expect("a hex digest fits the provider token")
}

/// Confirm a command against this payer's fresh catalog. A manually typed effort remains open.
pub fn check_effort_toggle(
    agent: AgentId,
    selection: &EffortToggleSelection,
    models: &[ProviderModel],
    model: &ProviderToken,
    larger: bool,
    effort: Option<&ProviderToken>,
) -> Result<(), ProviderAxisInvalid> {
    let source = selection.source_model_id.as_str();
    // The command names its source by ID only. Its destination names an exact window.
    let authorized = model_for_binding(models, source, false)
        .and_then(|row| row.effort_toggle.as_ref())
        .is_some_and(|toggle| !toggle.requires_ordinary_usage && toggle.level == selection.level);
    let offered = find_provider_model_row(models, model.as_str(), larger).is_some_and(|row| {
        let Some(toggle) = &row.effort_toggle else {
            return false;
        };
        let Some(chosen) = effort else { return false };
        if &toggle.model != model
            || toggle.model != selection.model
            || toggle.level != selection.level
        {
            return false;
        }
        if chosen == &toggle.level {
            toggle.can_enable
        } else {
            toggle.fallback.as_ref() == Some(chosen)
                || row
                    .effort_levels
                    .as_ref()
                    .is_some_and(|levels| levels.contains(chosen))
        }
    });
    ProviderAxisInvalid::check_model_listed(agent, model.as_str(), authorized && offered)
}
