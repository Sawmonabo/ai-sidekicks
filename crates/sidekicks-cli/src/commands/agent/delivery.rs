//! Keep the reservation alive through the final page. A lost link fails the
//! command, including when the original mutation has already completed.

use std::collections::BTreeMap;

use anyhow::{Context as _, ensure};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::agent::definition::AgentDefinitionListEntry;
use sidekicks_contracts::agent::definition::pages::{
    AgentDefinitionItem, AgentDefinitionListRequest, AgentDefinitionPageRequest,
    AgentDefinitionReceipt, AgentDefinitionSubscribeRequest,
};
use sidekicks_contracts::agent::definition::requests::AgentDefinitionListResponse;
use sidekicks_contracts::agent::methods::{
    AgentDefinitionList, AgentDefinitionPage, AgentDefinitionSubscribe,
};
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::wire::attachment::parse_received;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::Record;

use super::CommandClient;

const INCOMPLETE: &str = "The saved agent result was incomplete";
const SAVED: &str = "The agent was saved. Check the list before saving again";

/// Read all rows and both independent usage readings or fail without partial output.
pub(super) async fn list(
    client: &CommandClient<'_>,
) -> anyhow::Result<AgentDefinitionListResponse> {
    call::<AgentDefinitionList>(client, |subscription_id| AgentDefinitionListRequest {
        subscription_id,
    })
    .await
}

/// Send the write once and return its one committed row or a delivery error.
pub(super) async fn save<M: Method<Result = AgentDefinitionReceipt> + 'static>(
    client: &CommandClient<'_>,
    request: impl FnOnce(SubscriptionId) -> M::Params,
) -> anyhow::Result<AgentDefinitionListEntry> {
    let mut saved = call::<M>(client, request).await?;
    ensure!(saved.definitions.len() == 1, SAVED);
    saved.definitions.pop().context(SAVED)
}

async fn call<M: Method<Result = AgentDefinitionReceipt> + 'static>(
    client: &CommandClient<'_>,
    request: impl FnOnce(SubscriptionId) -> M::Params,
) -> anyhow::Result<AgentDefinitionListResponse> {
    let (_, delivery) = tokio::select! {
        biased;
        () = client.cancel.cancelled() => return Err(ClientError::Canceled.into()),
        opened = async {
            client.client.subscribe::<AgentDefinitionSubscribe>(
                &AgentDefinitionSubscribeRequest::Delivery {},
            ).await
        } => CommandClient::received(opened)?,
    };
    let subscription_id = delivery.subscription_id();
    let receipt = client.call::<M>(&request(subscription_id)).await?;
    ensure!(
        receipt.subscription_id == subscription_id && receipt.sequence == SafeInt::ZERO,
        INCOMPLETE
    );
    let result = read_pages(client, receipt).await;
    if M::DESCRIPTOR.is_mutating {
        result.context(SAVED)
    } else {
        result
    }
}

async fn read_pages(
    client: &CommandClient<'_>,
    receipt: AgentDefinitionReceipt,
) -> anyhow::Result<AgentDefinitionListResponse> {
    let mut definitions = Vec::new();
    let mut usage = receipt.workflow_usage.then(BTreeMap::new);
    let mut last = receipt.last_used_at.then(BTreeMap::new);
    let mut offset = 0;
    let mut remaining = receipt.item_count.get();
    let mut line = Vec::new();
    while remaining != 0 {
        let page = client
            .call::<AgentDefinitionPage>(&AgentDefinitionPageRequest {
                subscription_id: receipt.subscription_id,
                sequence: receipt.sequence,
                offset: SafeInt::from_usize(offset),
            })
            .await?;
        let data = page.data.as_bytes();
        offset += data.len();
        for part in data.split_inclusive(|byte| *byte == b'\n') {
            line.extend_from_slice(part);
            if !line.ends_with(b"\n") {
                continue;
            }
            remaining = remaining.checked_sub(1).context(INCOMPLETE)?;
            // A decoder's source error may quote a private instruction.
            let Ok(item) = parse_received::<AgentDefinitionItem>(&line, Vec::new()) else {
                anyhow::bail!(INCOMPLETE);
            };
            match item {
                AgentDefinitionItem::Definition { definition } => definitions.push(*definition),
                AgentDefinitionItem::WorkflowUsage {
                    definition_id,
                    count,
                } => {
                    let counts = usage.as_mut().context(INCOMPLETE)?;
                    ensure!(counts.insert(definition_id, count).is_none(), INCOMPLETE);
                }
                AgentDefinitionItem::LastUsedAt { definition_id, at } => {
                    let times = last.as_mut().context(INCOMPLETE)?;
                    ensure!(times.insert(definition_id, at).is_none(), INCOMPLETE);
                }
                AgentDefinitionItem::Skipped { .. } => anyhow::bail!(INCOMPLETE),
            }
            line.clear();
        }
        ensure!(page.more == (remaining != 0), INCOMPLETE);
    }
    ensure!(line.is_empty(), INCOMPLETE);
    Ok(AgentDefinitionListResponse {
        definitions,
        workflow_usage: usage
            .map(|values| Record::new(values).expect("definition ids are safe keys")),
        last_used_at: last.map(|values| Record::new(values).expect("definition ids are safe keys")),
    })
}
