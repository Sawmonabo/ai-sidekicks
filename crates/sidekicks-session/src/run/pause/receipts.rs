//! Match a pending write with the conversation that could have received it.

use std::error::Error;

use rusqlite::Connection;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::queued::ChildRunProvenance;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{
    FindTakenMessagesParams, ReceiptTarget, TakenMessages,
};
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use crate::agent_tree::store::read_node;
use crate::queue_store::QueueItemReader;
use crate::run::agent::RunAgentReader;
use crate::run::read::{RunStateReader, read_run_provider};
use crate::run::refusals::RunRefusal;

/// Look up inputs kept by a pause or left in flight at restart. A helper's
/// conversation must still match the run and every addressed queue item.
pub async fn find_run_receipts(
    pool: &DatabaseReadPool,
    driver: &dyn ProviderDriver,
    session_id: SessionId,
    run_id: RunId,
    message_ids: Vec<QueueItemId>,
) -> Result<TakenMessages, DriverError> {
    let params = pool
        .read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let target = receipt_target(&snapshot, session_id, run_id, &message_ids)?;
            Ok::<_, Box<dyn Error + Send + Sync>>(FindTakenMessagesParams {
                session_id,
                run_id: Some(run_id),
                target,
                message_ids,
            })
        })
        .await
        .map_err(DriverError::Internal)?;
    driver.find_taken_messages(params).await
}

// Read the helper's exact carrier, including a workflow or bridge agent.
// A missing or superseded target must never fall back to the session lead.
fn receipt_target(
    reader: &Connection,
    session: SessionId,
    run_id: RunId,
    ids: &[QueueItemId],
) -> Result<Option<ReceiptTarget>, Box<dyn Error + Send + Sync>> {
    let missing = || RunRefusal::NotFound { run_id };
    let run = RunStateReader::new(reader)
        .read_run_parentage(&run_id)?
        .filter(|run| run.session_id == session)
        .ok_or_else(missing)?;
    if run.reached_by != Some(ChildRunProvenance::ProviderSubagent) {
        return relay_target(reader, session, run_id, run.parent_run_id.is_none(), ids);
    }
    let agents = RunAgentReader::new(reader);
    let (owner, handle) = agents.read_conversation(&session, &run_id)?;
    let handle = handle.ok_or_else(missing)?;
    let carrier = read_run_provider(reader, &run_id)?.ok_or_else(missing)?;
    let binding = read_binding(reader, &carrier.binding_id)?.ok_or_else(missing)?;
    if agents.read_agent(&session, &binding.run_id)? != owner {
        return Err(missing().into());
    }
    let node = read_node(reader, &handle)?
        .filter(|node| {
            node.session_id == session
                && node.own_run_id == run_id
                && node.provider_name == binding.provider_name
        })
        .ok_or_else(missing)?;
    let queue = QueueItemReader::new(reader);
    for id in ids {
        let item = queue.get(id)?.ok_or_else(missing)?;
        if item.session_id != session
            || item.target_run_id != Some(run_id)
            || item.child_handle.as_ref() != Some(&handle)
            || item.relay().is_some()
        {
            return Err(missing().into());
        }
    }
    Ok(Some(ReceiptTarget::Helper {
        subagent_id: node.subagent_id,
        binding: Box::new(binding),
    }))
}

// A later turn can have moved the helper or its owner. Match the original queued
// events and the receiving run's own binding, never a current session selection.
fn relay_target(
    reader: &Connection,
    session: SessionId,
    run_id: RunId,
    through_lead: bool,
    ids: &[QueueItemId],
) -> Result<Option<ReceiptTarget>, Box<dyn Error + Send + Sync>> {
    let missing = || RunRefusal::NotFound { run_id };
    let queue = QueueItemReader::new(reader);
    let agents = RunAgentReader::new(reader);
    let mut recipient = None;
    for id in ids {
        let Some(item) = queue.get(id)? else { continue };
        let Some(relay) = item.relay() else { continue };
        let (owner, handle) = agents.read_conversation(&session, &relay.child_run_id)?;
        if item.session_id != session
            || item.target_run_id != Some(run_id)
            || item.child_handle.as_ref() != Some(&relay.child_handle)
            || handle != item.child_handle
            || through_lead != relay.through_lead
        {
            return Err(missing().into());
        }
        let expected = (owner, relay.provider.clone());
        if recipient
            .as_ref()
            .is_some_and(|previous| previous != &expected)
        {
            return Err(missing().into());
        }
        recipient = Some(expected);
    }
    let Some((owner, provider)) = recipient else {
        return Ok(None);
    };
    let carrier = read_run_provider(reader, &run_id)?.ok_or_else(missing)?;
    let binding = read_binding(reader, &carrier.binding_id)?.ok_or_else(missing)?;
    if binding.run_id != run_id
        || binding.provider_name != provider
        || agents.read_agent(&session, &run_id)? != owner
    {
        return Err(missing().into());
    }
    Ok(Some(ReceiptTarget::Relay {
        binding: Box::new(binding),
        through_lead,
    }))
}
