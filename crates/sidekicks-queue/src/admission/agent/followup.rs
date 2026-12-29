//! One device follow-up to a finished native helper. The driver chooses
//! whether its owner can relay the message before any opening is attempted.

use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::AgentSubscribeEntry;
use sidekicks_contracts::agent::tree::ChildHandle;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::children::AgentChildRunControlRefusedReason;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemDeliveryFailureCause};
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_session::agent_tree::lookup::helper_owner;
use sidekicks_session::agent_tree::store::{AgentTreeNode, read_node};
use sidekicks_session::agent_tree::{HelperConversation, latest_child_run};
use sidekicks_session::queue_store::{HelperFollowup, QueueItemRecord};
use sidekicks_session::run::agent::{RunAgentReader, read_session_lead};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use crate::admission::QueueAdmission;
use crate::error::QueueError;
use crate::refusals::conversation_unavailable;

/// The provider conversation that created the selected native helper.
pub(crate) enum HelperParent {
    /// Account selection waits until the driver chooses a relay.
    Lead,
    /// A standalone agent uses its own queue and provider.
    Agent {
        /// The original owner.
        agent_id: AgentId,
        /// Its latest local turn.
        run_id: RunId,
        /// The state deciding how to deliver to that turn.
        state: RunState,
        /// Whether this queue may continue that turn after interruption.
        can_continue: bool,
    },
}

/// Only drivers with a relay supply an instruction. The transcript keeps
/// the person's own words and the original child address.
pub(crate) fn helper_followup(
    driver: &dyn ProviderDriver,
    node: &AgentTreeNode,
    content: &MessageContent,
    parent: &HelperParent,
) -> Option<HelperFollowup> {
    let instruction = driver.helper_followup(&node.subagent_id, content)?;
    Some(HelperFollowup {
        provider: node.provider_name.clone(),
        child_handle: node.child_handle.clone(),
        child_run_id: node.own_run_id,
        through_lead: matches!(parent, HelperParent::Lead),
        instruction: instruction.into(),
    })
}

impl QueueAdmission {
    /// Resolve the current carrier before selecting a payer. Fails if reading
    /// the original conversation or looking up its provider fails.
    pub(crate) async fn helper_parent(
        &self,
        node: &AgentTreeNode,
    ) -> Result<Option<(HelperParent, Arc<dyn ProviderDriver>)>, QueueError> {
        let owner = self
            .current_helper(
                node.session_id,
                &node.child_handle,
                node.own_run_id,
                &node.provider_name,
            )
            .await?;
        let Some((_, parent)) = owner else {
            return Ok(None);
        };
        let parent = match parent {
            HelperConversation::Agent { agent_id, run } => HelperParent::Agent {
                agent_id,
                run_id: run.run_id,
                state: run.state,
                can_continue: run.provenance == ChildRunProvenance::BridgeRun,
            },
            HelperConversation::Lead => HelperParent::Lead,
        };
        Ok(Some((
            parent,
            self.deps.providers.lookup(&node.provider_name)?,
        )))
    }

    /// Use the lead's admitted payer. Fails if account admission fails or a
    /// different provider has taken over.
    pub(crate) async fn helper_lead_account(
        &self,
        session: SessionId,
        provider: &ProviderId,
    ) -> Result<ProviderAccountId, QueueError> {
        let (current, account, _) = self.admit_session_account(session).await?;
        if current != *provider {
            return Err(unavailable());
        }
        Ok(account)
    }

    /// Preparation runs outside the queue lock. Refuse if the original owner,
    /// provider or turn has changed since the lock was released.
    pub(crate) async fn check_helper_dispatch(
        &self,
        session: SessionId,
        followup: &HelperFollowup,
        previous: RunId,
        prepared: &AgentSubscribeEntry,
    ) -> Result<(), QueueError> {
        if followup.through_lead
            || prepared.binding.provider_name != followup.provider
            || self
                .deps
                .providers
                .lookup(&followup.provider)?
                .has_held_helper(followup.child_run_id)
        {
            return Err(unavailable());
        }
        let owner = self
            .current_helper(
                session,
                &followup.child_handle,
                followup.child_run_id,
                &followup.provider,
            )
            .await?;
        if !matches!(owner, Some((_, HelperConversation::Agent { agent_id, run }))
            if agent_id == prepared.agent_id && run.run_id == previous && run.state.is_terminal())
        {
            return Err(unavailable());
        }
        Ok(())
    }

    /// Recheck the receiver after a pending switch and retire displaced openings.
    /// Fails if the queue cannot record the failed delivery.
    pub(in crate::admission) async fn accepts_opening(
        &self,
        run_id: RunId,
        item: &QueueItemRecord,
        driver: &dyn ProviderDriver,
        cause: QueueItemDeliveryFailureCause,
    ) -> Result<bool, QueueError> {
        if let Err(error) = self
            .deps
            .delivery
            .check_followup(item, run_id, driver)
            .await
        {
            self.deps.openings.remove(run_id);
            self.record_failed_opening(item, &error, cause).await?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn current_helper(
        &self,
        session: SessionId,
        handle: &ChildHandle,
        run: RunId,
        provider: &ProviderId,
    ) -> Result<Option<(AgentId, HelperConversation)>, QueueError> {
        let handle = handle.clone();
        let provider = provider.clone();
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session, None);
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                helper_conversation(&snapshot, session, &handle, run, &provider, bound)
            })
            .await
    }
}

/// Verify the original child and the kind of owner before any physical write.
/// Returns none for a displaced helper and fails on a conversation read error.
pub(crate) fn followup_owner(
    reader: &Connection,
    session: SessionId,
    helper: &HelperFollowup,
    bound: i64,
) -> Result<Option<AgentId>, QueueError> {
    let owner = helper_conversation(
        reader,
        session,
        &helper.child_handle,
        helper.child_run_id,
        &helper.provider,
        bound,
    )?;
    Ok(owner.and_then(|(id, parent)| {
        (matches!(parent, HelperConversation::Lead) == helper.through_lead).then_some(id)
    }))
}

fn helper_conversation(
    reader: &Connection,
    session: SessionId,
    handle: &ChildHandle,
    run_id: RunId,
    provider: &ProviderId,
    bound: i64,
) -> Result<Option<(AgentId, HelperConversation)>, QueueError> {
    if !read_node(reader, handle)?.is_some_and(|node| {
        node.session_id == session && node.own_run_id == run_id && node.provider_name == *provider
    }) || !RunStateReader::new(reader)
        .read_run(&run_id)?
        .is_some_and(|run| run.session_id == session && run.state.is_terminal())
    {
        return Ok(None);
    }
    // The current provider and any pending switch must both preserve this
    // conversation. A change of payer alone does not displace the helper.
    let Some(owner) = helper_owner(reader, session, run_id, provider, bound)? else {
        return Ok(None);
    };
    let (agent, address) =
        RunAgentReader::new(reader).read_conversation_binding(&session, &run_id)?;
    if agent.agent_id != owner || address.as_ref() != Some(handle) {
        return Ok(None);
    }
    let lead = read_session_lead(reader, &session, bound)?.map(|lead| lead.agent_id);
    let parent = HelperConversation::resolve(owner, lead, |id| {
        latest_child_run(reader, session, id, bound)
    })?;
    Ok(parent.map(|parent| (owner, parent)))
}

fn unavailable() -> QueueError {
    conversation_unavailable(AgentChildRunControlRefusedReason::ProviderRefused).into()
}
