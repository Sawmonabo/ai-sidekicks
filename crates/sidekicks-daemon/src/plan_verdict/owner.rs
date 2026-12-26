//! A held request belongs to the proposing run. An unheld plan starts a new lead turn.

use std::sync::Arc;

use sidekicks_artifact::plans::verdict::StoredPlan;
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_session::driver_resolution::{LiveRunDriverError, read_session_driver};
use sidekicks_session::run::agent::{RunAgentReader, read_session_lead};
use sidekicks_session::run::read::read_run_provider;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};

use super::resolve::PlanResolveError;

/// The process a verdict addresses and the payer whose vocabulary the plan uses.
pub(super) struct PlanningDriver {
    /// The provider that receives the verdict.
    pub(super) provider: ProviderId,
    /// The run's admitted account for a held request, otherwise the lead's pin.
    pub(super) bound_account: Option<ProviderAccountId>,
    /// The registered driver for this provider.
    pub(super) driver: Arc<dyn ProviderDriver>,
    /// Present only when an independent agent owns the request.
    pub(super) independent: Option<AgentId>,
}

impl PlanningDriver {
    /// An unheld build or keep goes to the current lead, a held verdict to its proposer.
    pub(super) async fn read(
        plan: &StoredPlan,
        reads: &DatabaseReadPool,
        providers: &ProviderRegistry,
        damaged: &DamagedFromSequenceReader,
    ) -> Result<Self, PlanResolveError> {
        let session_id = plan.session_id;
        if !plan.holds_request {
            let (provider, bound_account, driver) =
                read_session_driver::<PlanResolveError>(reads, providers, damaged, session_id)
                    .await?;
            return Ok(Self {
                provider,
                bound_account,
                driver,
                independent: None,
            });
        }
        Self::proposer(plan, reads, providers, damaged)
            .await
            .map(|(owner, _)| owner)
    }

    /// The writer's vocabulary follows its run and admitted payer even after the lead changes.
    /// Missing bindings fail the read. Native helpers run on their parent process.
    pub(super) async fn proposer(
        plan: &StoredPlan,
        reads: &DatabaseReadPool,
        providers: &ProviderRegistry,
        damaged: &DamagedFromSequenceReader,
    ) -> Result<(Self, RuntimeBindingId), PlanResolveError> {
        let session_id = plan.session_id;
        let run_id = plan.run_id;
        let bound = session_read_bound(damaged, &session_id, None);
        let (binding, account, independent) = reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let binding = read_run_provider(&snapshot, &run_id)?
                    .ok_or(LiveRunDriverError::Unbound { run_id })?;
                let agents = RunAgentReader::new(&snapshot);
                let agent = agents.read_agent(&session_id, &run_id)?;
                let account = agents.read_admitted_account(&session_id, &run_id)?;
                let lead = read_session_lead(&snapshot, &session_id, bound)?
                    .ok_or_else(|| session_not_found(&session_id))?;
                snapshot.commit()?;
                Ok::<_, PlanResolveError>((
                    binding,
                    account,
                    (agent != lead.agent_id).then_some(agent),
                ))
            })
            .await?;
        Ok((
            Self {
                driver: providers.lookup(&binding.provider)?,
                provider: binding.provider,
                bound_account: Some(account),
                independent,
            },
            binding.binding_id,
        ))
    }
}
