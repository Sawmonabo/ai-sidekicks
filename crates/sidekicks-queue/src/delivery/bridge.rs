//! Check scoped peer input and native follow-ups against the receiving driver at handoff.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::run::children::AgentChildRunControlRefusedReason;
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
use crate::refusals::conversation_unavailable;

/// Ordinary input and unrestricted peer calls have no delegation to verify.
pub(super) fn bridge_grant(item: &QueueItemRecord) -> Option<&BridgeGrant> {
    item.body.as_message()?.bridge_grant()
}

/// A deferred resume with no driver cannot verify either kind of addressed input.
pub(super) fn requires_recipient(item: &QueueItemRecord) -> bool {
    item.body
        .as_message()
        .is_some_and(|message| message.followup.is_some() || message.bridge_grant().is_some())
}

/// A switch may settle after enqueue. Only the original driver understands the native handle.
pub(crate) fn check_followup(
    providers: &ProviderRegistry,
    item: &QueueItemRecord,
    driver: &dyn ProviderDriver,
) -> Result<(), DriverError> {
    if let Some(helper) = item
        .body
        .as_message()
        .and_then(|message| message.followup.as_ref())
        && !providers.matches_driver(&helper.provider, driver)?
    {
        return Err(
            conversation_unavailable(AgentChildRunControlRefusedReason::ProviderRefused).into(),
        );
    }
    Ok(())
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
    /// Check each item independently so a refused helper never blocks another message.
    pub(super) fn check_item(
        &self,
        item: &QueueItemRecord,
        driver: &dyn ProviderDriver,
    ) -> Result<(), DriverError> {
        check_followup(self.providers, item, driver)?;
        if let Some(grant) = bridge_grant(item) {
            self.check(grant, driver)?;
        }
        Ok(())
    }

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
