//! A run's wait at the memory gate: its place in the gate's line, and how the wait ended.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::ProviderRegistry;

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
    // no limit while a held compaction is first among its lead items. The gate weighs a process start on `provider_account_id`, the account the run is admitted
    // against.
    pub(super) async fn take_place(
        &self,
        provider: &ProviderId,
        provider_account_id: ProviderAccountId,
        driver: &dyn ProviderDriver,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<Placed, QueueError> {
        let starts_process = driver.starts_process(session_id, provider_account_id).await;
        let work = provider_work(&self.deps.providers, provider, !starts_process)?;
        let mut admitted = {
            let mut state = self.lock();
            if state.released_before_enqueue.contains(&run_id) {
                return Ok(Placed::Released);
            }
            let place = Arc::new(self.deps.memory_gate.enqueue(work));
            let admitted = place.admitted();
            state.places.insert(run_id, place);
            admitted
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
            Some(MemoryAdmissionState::Admitted) => {
                if starts_process {
                    self.lock().process_starting.insert(run_id);
                }
                Placed::Admitted
            }
            Some(MemoryAdmissionState::Waiting) => {
                self.release(run_id);
                Placed::TimedOut
            }
            Some(MemoryAdmissionState::Parked) | None => Placed::Released,
        })
    }
}

// The gate's work of one start of `provider`: a conversation joining its running process where
// `joins_running_process`, else a new process.
pub(super) fn provider_work(
    providers: &ProviderRegistry,
    provider: &ProviderId,
    joins_running_process: bool,
) -> Result<AdmissionWork, DomainError> {
    Ok(AdmissionWork::Provider {
        start: ProviderStartEstimate::new(providers.descriptor(provider)?, joins_running_process),
        workflow_node_key: None,
    })
}
