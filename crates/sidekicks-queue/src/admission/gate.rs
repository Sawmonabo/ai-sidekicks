//! A run's wait at the memory gate: its place in the gate's line, and how the wait ended.

use std::sync::Arc;

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::{ProviderDriver, SessionLaunch};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_session::run::stored_leg::read_lead_binding;
use sidekicks_workflow::engine::ports::AdmissionOutcome;
use tokio::sync::watch;

use super::QueueAdmission;
use crate::agent_switch::RunTarget;
use crate::changes::QueueKey;
use crate::error::QueueError;
use crate::memory_gate::{
    AdmissionWork, MemoryAdmission, MemoryAdmissionState, ProviderStartEstimate,
};
use crate::provider_session::errors::ProviderSessionError;

/// How a run's wait at the gate ended.
pub(super) enum Placed {
    /// The gate admitted the run.
    Admitted,
    /// The run was released while it waited, or the daemon's stop ended a wait with no limit.
    Released,
    /// The run waited past the delivery timeout.
    TimedOut,
}

/// A queued lead's admission, including the provider settings needed for the opening.
pub(super) enum LeadAdmission {
    /// The run has a place and can try to open its provider.
    Ready(Arc<dyn ProviderDriver>, ExecutionPosture),
    /// The run or the daemon stopped waiting.
    Released,
    /// The memory gate could not admit the run within the delivery timeout.
    TimedOut,
}

impl QueueAdmission {
    /// Reserve memory while a pre-queue operation needs to start a provider.
    pub(super) async fn wait_for_start(
        &self,
        session_id: SessionId,
        provider: &ProviderId,
    ) -> Result<MemoryAdmission, QueueError> {
        let place = self.deps.memory_gate.enqueue(provider_work(
            &self.deps.providers,
            provider,
            false,
            None,
        )?);
        let mut admitted = place.admitted();
        let waited = tokio::time::timeout(
            self.deps.delivery_timeout,
            admitted.wait_for(Option::is_some),
        )
        .await;
        if waited.is_err() || place.state() != MemoryAdmissionState::Admitted {
            return Err(provider_timed_out(session_id).into());
        }
        Ok(place)
    }

    /// Resolves a lead's driver and posture around its wait for memory. A refusal here
    /// reaches the same pending switch as a failure to open the process.
    pub(super) async fn admit_lead(
        &self,
        session_id: SessionId,
        run_id: RunId,
        target: &RunTarget,
        has_goal: bool,
        spend: &mut watch::Receiver<()>,
    ) -> Result<LeadAdmission, QueueError> {
        let provider = &target.lead.binding.provider_name;
        if has_goal {
            self.deps
                .providers
                .check_capability(provider, DriverCapabilityFlag::SessionGoals)?;
        }
        let driver = self.deps.providers.lookup(provider)?;
        match self
            .take_place(
                provider,
                target.account.clone(),
                Some(target),
                driver.as_ref(),
                session_id,
                run_id,
            )
            .await?
        {
            Placed::Released => return Ok(LeadAdmission::Released),
            Placed::TimedOut => return Ok(LeadAdmission::TimedOut),
            Placed::Admitted => {}
        }
        if !self.wait_for_lead(session_id, run_id, spend).await? {
            self.release(run_id);
            return Ok(LeadAdmission::Released);
        }
        self.deps
            .refused_turn_cuts
            .cut_refused_turn(session_id, None)
            .await;
        if !self.wait_for_lead(session_id, run_id, spend).await? {
            self.release(run_id);
            return Ok(LeadAdmission::Released);
        }
        let posture = self
            .deps
            .provider_sessions
            .read_execution_posture(session_id, self.work_payer(session_id).await?, Some(target))
            .await?;
        Ok(LeadAdmission::Ready(driver, posture))
    }

    // Puts `run_id` in the gate's line and waits for its turn within the delivery timeout, or with
    // no limit while a held compaction is first among its lead items. The gate weighs a process
    // start on `provider_account_id`, the account the run is admitted against.
    pub(super) async fn take_place(
        &self,
        provider: &ProviderId,
        provider_account_id: ProviderAccountId,
        target: Option<&RunTarget>,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Placed, QueueError> {
        let is_fresh = target.is_some_and(|target| target.is_fresh);
        let source = if is_fresh {
            None
        } else {
            read_lead_binding(
                &self.deps.pool,
                &*self.deps.read_damaged_from_sequence,
                session_id,
                Some(provider.clone()),
                true,
            )
            .await
            .map_err(ProviderSessionError::from)?
        };
        let pin = match target {
            Some(target) => target.lead.binding.provider_account_id.as_ref(),
            None => source
                .as_ref()
                .and_then(|source| source.lead.binding.provider_account_id.as_ref()),
        };
        let account_pin = SessionAccountPin::for_binding(pin);
        let runtime_metadata = source
            .and_then(|source| source.binding)
            .map(|leg| leg.runtime_metadata);
        let starts_process = driver
            .starts_process(SessionLaunch {
                is_fresh,
                session_id,
                provider_account_id,
                account_pin,
                runtime_metadata,
            })
            .await;
        self.wait_for_place(provider, starts_process, session_id, run_id)
            .await
    }

    /// Applies the queue's delivery timeout to a run waiting for its agent's process.
    pub(super) async fn wait_for_place(
        &self,
        provider: &ProviderId,
        starts_process: bool,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Placed, QueueError> {
        let work = provider_work(&self.deps.providers, provider, !starts_process, None)?;
        let Some(mut admitted) = self.enter_gate(run_id, work, starts_process) else {
            return Ok(Placed::Released);
        };
        // A held compaction first among the run's lead items has no time limit, so neither has the
        // run's wait while it stays first; the daemon's stop ends that wait, the run left queued.
        let mut queue_changes = self.deps.signals.change_count(&QueueKey {
            session_id,
            child_handle: None,
        });
        let mut stopping = self.stopping.subscribe();
        while self.is_held_compaction_first(run_id).await? {
            tokio::select! {
                _ = admitted.wait_for(Option::is_some) => break,
                _ = stopping.wait_for(|is_stopping| *is_stopping) => return Ok(Placed::Released),
                _ = queue_changes.changed() => {}
            }
        }
        // A wait past the timeout reads the place as still waiting below.
        drop(
            tokio::time::timeout(
                self.deps.delivery_timeout,
                admitted.wait_for(Option::is_some),
            )
            .await,
        );
        let place_state = self.lock().places.get(&run_id).map(|place| place.state());
        Ok(match place_state {
            Some(MemoryAdmissionState::Admitted) => Placed::Admitted,
            Some(MemoryAdmissionState::Waiting) => {
                self.release(run_id);
                Placed::TimedOut
            }
            Some(MemoryAdmissionState::Parked) | None => Placed::Released,
        })
    }

    /// Rejoin only if the queued run kept its place during the writer wait.
    /// A cancellation releases the entry and closes its outcome subscription.
    pub(super) fn rejoin_after_writer(
        &self,
        run_id: RunId,
    ) -> Result<Option<watch::Receiver<Option<AdmissionOutcome>>>, QueueError> {
        let state = self.lock();
        let Some(place) = state.places.get(&run_id) else {
            return Ok(None);
        };
        if place.state() == MemoryAdmissionState::Parked {
            place.resume()?;
        }
        Ok(Some(place.admitted()))
    }

    /// Enters the FIFO line before a sibling can overtake the run. A release racing the driver's
    /// start estimate withdraws it before it takes any reservation.
    pub(super) fn enter_gate(
        &self,
        run_id: RunId,
        work: AdmissionWork,
        starts_process: bool,
    ) -> Option<watch::Receiver<Option<AdmissionOutcome>>> {
        let mut state = self.lock();
        if state.released_before_enqueue.contains(&run_id) {
            return None;
        }
        let place = Arc::new(self.deps.memory_gate.enqueue(work));
        let admitted = place.admitted();
        state.places.insert(run_id, place);
        if starts_process {
            state.process_starting.insert(run_id);
        }
        Some(admitted)
    }
}

// The gate's work of one start of `provider`: a conversation joining its running process where
// `joins_running_process`, else a new process.
pub(super) fn provider_work(
    providers: &ProviderRegistry,
    provider: &ProviderId,
    joins_running_process: bool,
    workflow_node_key: Option<String>,
) -> Result<AdmissionWork, DomainError> {
    Ok(AdmissionWork::Provider {
        start: ProviderStartEstimate::new(providers.descriptor(provider)?, joins_running_process),
        workflow_node_key,
    })
}

/// Refuse an admission whose wait for a provider outlived the delivery timeout.
pub(super) fn provider_timed_out(session_id: SessionId) -> DomainError {
    DomainError::new(
        "The session's provider could not be started within the delivery timeout",
        RefusalCode::ProviderTimeout,
    )
    .with_detail(json!({ "sessionId": session_id }))
}
