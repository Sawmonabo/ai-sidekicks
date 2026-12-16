//! A run's wait at the memory gate: its place in the gate's line, and how the wait ended.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::ProviderRegistry;

use sidekicks_workflow::engine::ports::AdmissionOutcome;
use tokio::sync::watch;

use super::QueueAdmission;
use crate::changes::QueueKey;
use crate::error::QueueError;
use crate::memory_gate::{AdmissionWork, MemoryAdmissionState, ProviderStartEstimate};

/// How a run's wait at the gate ended.
pub(super) enum Placed {
    /// The gate admitted the run.
    Admitted,
    /// The run was released while it waited, or the daemon's stop ended a wait with no limit.
    Released,
    /// The run waited past the delivery timeout.
    TimedOut,
}

impl QueueAdmission {
    // Puts `run_id` in the gate's line and waits for its turn within the delivery timeout, or with
    // no limit while a held compaction is first among its lead items. The gate weighs a process
    // start on `provider_account_id`, the account the run is admitted against.
    pub(super) async fn take_place(
        &self,
        provider: &ProviderId,
        provider_account_id: ProviderAccountId,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Placed, QueueError> {
        let starts_process = driver.starts_process(session_id, provider_account_id).await;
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
