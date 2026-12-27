//! Check scoped peer input against its receiving conversation at handoff.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ObservedBinding;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::agents::entry::compose_agent_entry;
use sidekicks_session::queue_store::QueueItemRecord;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::QueueDelivery;
use crate::error::QueueError;

/// Ordinary input and unrestricted peer calls have no delegation to verify.
pub(super) fn bridge_grant(item: &QueueItemRecord) -> Option<&BridgeGrant> {
    item.body.as_message()?.bridge_grant()
}

/// Each message has its own grant. A batch shares the recipient read and
/// a failed read affects only messages that need it.
pub(crate) struct BoundRecipient<'a> {
    session: SessionId,
    providers: &'a ProviderRegistry,
    owner: Result<AgentSubscribeEntry, Arc<DriverError>>,
}

impl QueueDelivery {
    /// Use the actual run owner, including the parent of a native helper.
    pub(crate) async fn bridge_recipient(
        &self,
        session: SessionId,
        run: RunId,
    ) -> BoundRecipient<'_> {
        let deps = &self.shared.deps;
        let owner = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let row = RunAgentReader::new(reader).read_agent_binding(&session, &run)?;
                Ok::<_, QueueError>(compose_agent_entry(row, ObservedBinding::default()))
            })
            .await
            .map_err(|error| Arc::new(DriverError::Internal(Box::new(error))));
        BoundRecipient {
            session,
            providers: &deps.providers,
            owner,
        }
    }
}

impl BoundRecipient<'_> {
    /// Resolve the live registration immediately before handing off the words.
    pub(crate) fn check(
        &self,
        grant: &BridgeGrant,
        driver: &dyn ProviderDriver,
    ) -> Result<AgentId, DriverError> {
        let owner = self.owner.as_ref().map_err(DriverError::shared)?;
        grant.verify_live(self.providers, driver, self.session, owner)?;
        Ok(owner.agent_id)
    }
}
