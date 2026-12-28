//! Read the models actually drawing from a provider, including native helper overrides.

use rusqlite::Connection;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_session::agent_tree::store::read_node;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_session::run::agent::RunAgentReader;
use sidekicks_session::run::read::{RunStateReader, read_run_provider};

use sidekicks_store::events::session::ownership::writable;

use super::{Failure, Refusal};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Model {
    pub(super) session_id: SessionId,
    pub(super) id: ProviderToken,
    pub(super) larger: bool,
}

impl Model {
    pub(super) fn new(session_id: SessionId, binding: &AgentProviderBinding) -> Self {
        Self {
            session_id,
            id: binding.model_id.clone(),
            larger: binding.larger_window.is_some(),
        }
    }
}

// The run may have moved, been retried or been cut since the failure committed.
pub(super) fn refused_model(
    reader: &Connection,
    account: &RegisteredAccount,
    refusal: &Refusal,
) -> Result<Option<Model>, Failure> {
    let retry = refusal.retry;
    let Some(run) = RunStateReader::new(reader).read_run(&retry.run_id)? else {
        return Ok(None);
    };
    if run.version != i64::from(retry.expected_run_version)
        || !matches!(run.state, RunState::Failed | RunState::Interrupted)
        || refusal.limit.provider_account_id != account.account_id
        || refusal.limit.credential_generation != account.credential_generation
        || !writable(reader, run.session_id)?
        || QueueItemReader::new(reader).has_newer_current_lead_run(&retry.run_id)?
    {
        return Ok(None);
    }
    run_model(
        reader,
        &account.provider,
        run.session_id,
        retry.run_id,
        Some(account),
    )
}

pub(super) fn live_models(
    reader: &Connection,
    provider: &ProviderId,
) -> Result<Vec<Model>, Failure> {
    let mut models = Vec::new();
    for run in RunStateReader::new(reader).list_live_runs(None)? {
        if let Some(model) = run_model(reader, provider, run.run.session_id, run.run_id, None)? {
            models.push(model);
        }
    }
    Ok(models)
}

fn run_model(
    reader: &Connection,
    provider: &ProviderId,
    session_id: SessionId,
    run_id: RunId,
    payer: Option<&RegisteredAccount>,
) -> Result<Option<Model>, Failure> {
    let Some(bound) = read_run_provider(reader, &run_id)? else {
        return Ok(None);
    };
    if bound.provider != *provider
        || payer.is_some_and(|payer| payer.account_id != bound.account)
        || read_binding(reader, &bound.binding_id)?
            .is_none_or(|binding| binding.spawn_config.is_account_pinned)
    {
        return Ok(None);
    }
    let (agent, helper) =
        RunAgentReader::new(reader).read_conversation_binding(&session_id, &run_id)?;
    if agent.binding.provider_name != *provider || agent.binding.provider_account_id.is_some() {
        return Ok(None);
    }
    let mut model = Model::new(session_id, &agent.binding);
    if let Some(handle) = helper
        && let Some(node) = read_node(reader, &handle)?
        && let Some(id) = node.model_id
    {
        model.id = id;
        model.larger = false;
    }
    Ok(Some(model))
}
