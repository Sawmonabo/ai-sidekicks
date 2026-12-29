//! Check scoped peer input and native follow-ups against their recipient at handoff.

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

/// A deferred resume with no driver cannot verify addressed input.
pub(super) fn requires_recipient(item: &QueueItemRecord) -> bool {
    item.body
        .as_message()
        .is_some_and(|message| message.followup.is_some() || message.bridge_grant().is_some())
}

/// Each message has its own grant. A batch shares the recipient read and
/// a failed read affects only messages that need it.
pub(crate) struct BoundRecipient<'a> {
    session: SessionId,
    run: RunId,
    delivery: &'a QueueDelivery,
    owner: Result<AgentSubscribeEntry, Arc<DriverError>>,
}

impl QueueDelivery {
    /// A queued follow-up can outlive its recipient's selected conversation.
    pub(crate) async fn check_followup(
        &self,
        item: &QueueItemRecord,
        run: RunId,
        driver: &dyn ProviderDriver,
    ) -> Result<(), DriverError> {
        let Some(message) = item.body.as_message() else {
            return Ok(());
        };
        let Some(helper) = &message.followup else {
            return Ok(());
        };
        let unavailable =
            || conversation_unavailable(AgentChildRunControlRefusedReason::ProviderRefused);
        if item.person_message().is_none()
            || message.agent_message.is_some()
            || item.child_handle.as_ref() != Some(&helper.child_handle)
        {
            return Err(unavailable().into());
        }
        let sessions = self
            .shared
            .deps
            .provider_sessions
            .upgrade()
            .ok_or_else(unavailable)?;
        sessions
            .followup_recipient(item.session_id, run, helper, driver)
            .await?;
        Ok(())
    }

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
            run,
            delivery: self,
            owner,
        }
    }
}

impl BoundRecipient<'_> {
    /// Check each item independently so a refused helper never blocks another message.
    pub(super) async fn check_item(
        &self,
        item: &QueueItemRecord,
        driver: &dyn ProviderDriver,
    ) -> Result<(), DriverError> {
        self.delivery.check_followup(item, self.run, driver).await?;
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
        grant.verify_live(
            &self.delivery.shared.deps.providers,
            driver,
            self.session,
            owner,
        )?;
        Ok(owner.agent_id)
    }
}
