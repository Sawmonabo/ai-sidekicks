//! A person moves one live agent's binding from the device making the call.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::agent::methods::{AgentConfigUpdate, AgentConfigUpdateRequest};
use sidekicks_contracts::method::Method as _;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_session::interventions::service::InterventionService;

use crate::ipc::handlers::run::calling_person;
use crate::orchestration::provider_switch::{ProviderSwitchError, ProviderSwitches};

/// Registers agent configuration updates. A duplicate method fails the daemon start.
pub(crate) fn register_agent_config_update(
    registry: &mut MethodRegistryBuilder,
    switches: Arc<ProviderSwitches>,
    interventions: Arc<InterventionService>,
    queue: Arc<QueueAdmission>,
) -> Result<(), RegistrationError> {
    registry.register::<AgentConfigUpdate, _>(
        move |request: AgentConfigUpdateRequest, context: HandlerContext| {
            let switches = Arc::clone(&switches);
            let interventions = Arc::clone(&interventions);
            let queue = Arc::clone(&queue);
            async move {
                let actor = calling_person(&context, AgentConfigUpdate::DESCRIPTOR.method)?;
                Ok(Box::pin(switches.update(request, actor, &interventions, &queue)).await?)
            }
            .boxed()
        },
    )
}

impl From<ProviderSwitchError> for HandlerError {
    fn from(error: ProviderSwitchError) -> Self {
        match error {
            ProviderSwitchError::Refused(refusal) => Self::Refused(refusal),
            ProviderSwitchError::Driver(driver) => driver.into(),
            ProviderSwitchError::Selection(error) => (*error).into(),
            fault @ (ProviderSwitchError::Read(_)
            | ProviderSwitchError::Query(_)
            | ProviderSwitchError::MissingDevice
            | ProviderSwitchError::Write(_)
            | ProviderSwitchError::UpdatedAt(_)
            | ProviderSwitchError::Leg(_)
            | ProviderSwitchError::AccountRead(_)
            | ProviderSwitchError::Close(_)
            | ProviderSwitchError::Draft(_)
            | ProviderSwitchError::Append(_)) => Self::Internal(Box::new(fault)),
        }
    }
}
