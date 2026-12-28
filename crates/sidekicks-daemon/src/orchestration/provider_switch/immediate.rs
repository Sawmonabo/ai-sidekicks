//! An immediate switch stops only the named agent's run. A dispatch without a confirmed stop
//! leaves the binding intact, so a brief is never cut from a conversation still in progress.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::methods::{AgentConfigUpdateRequest, AgentConfigUpdateResponse};
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingSwitchDisposition, AgentBindingSwitchFailureReason, SwitchId,
};
use sidekicks_contracts::run::events::{InterventionActor, InterventionDeviceActor};
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, AgentRunInterveneResponse, InterventionInterruptRequest,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::binding_switch::target_binding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_queue::admission::QueueAdmission;
use sidekicks_session::agents::projection::{InterruptDispatch, write_pending_switch};
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::run::read::read_interrupt_target;
use sidekicks_session::run::start_request::DaemonStopRefusal;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::apply::SwitchSettlement;
use super::{ProviderSwitchError, ProviderSwitches, pending_answer};

impl ProviderSwitches {
    /// Stores a deferred choice or holds an immediate request through its interrupt and delivery.
    /// A replacement during dispatch wins the compare-and-set and is returned to the caller.
    pub(crate) async fn update(
        &self,
        request: AgentConfigUpdateRequest,
        actor: InterventionDeviceActor,
        interventions: &InterventionService,
        queue: &Arc<QueueAdmission>,
    ) -> Result<AgentConfigUpdateResponse, ProviderSwitchError> {
        let agent_id = request.agent_id;
        let _hold = if request.interrupt_and_switch == Some(true) {
            Some(self.interrupts.acquire(agent_id).await)
        } else {
            None
        };
        let accepted = self.accept(request, actor.device_id().clone()).await?;
        let AgentBindingSwitchDisposition::Pending {
            switch_id,
            interrupt_requested: true,
            ..
        } = &accepted.switch
        else {
            return Ok(accepted);
        };
        let result = self.switch_now(agent_id, switch_id, interventions).await?;
        let result = self.deliver_now(result, queue).await?;
        let row = self.read_row(agent_id).await?;
        let switch = match result {
            SwitchSettlement::Settled { disposition, .. } => *disposition,
            SwitchSettlement::Abandoned => row.pending_switch.map_or(
                AgentBindingSwitchDisposition::Unchanged {
                    replaced_switch_id: None,
                },
                |record| pending_answer(record.switch),
            ),
            SwitchSettlement::Brief(_) => unreachable!("a delivery settles its move"),
        };
        Ok(AgentConfigUpdateResponse {
            agent_id,
            updated_at: WireInstant::try_from(row.updated_at)?,
            switch,
        })
    }

    /// Hands a move its brief without waiting for the turn's answer.
    pub(super) async fn deliver_now(
        &self,
        result: SwitchSettlement,
        queue: &Arc<QueueAdmission>,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        if let SwitchSettlement::Brief(hand_over) = result {
            let agent_id = hand_over.row.agent_id;
            let _hold = self.locks.acquire(agent_id).await;
            if self.read_row(agent_id).await?.pending_switch.as_ref() != Some(&hand_over.pending) {
                return Ok(SwitchSettlement::Abandoned);
            }
            self.switch_landing(&hand_over.row, &hand_over.target.lead.binding)
                .await?;
            let _follow = if hand_over.row.ancestry.is_empty() {
                self.sessions
                    .watch_hand_over(hand_over.row.session_id, &hand_over.target.lead)
            } else {
                None
            };
            let sent = queue
                .send_hand_over(
                    hand_over.row.session_id,
                    hand_over.target.clone(),
                    Arc::clone(&hand_over.brief),
                    None,
                )
                .await;
            let delivered = match sent {
                Ok(delivered) => delivered,
                Err(error) => {
                    if DaemonStopRefusal::is_among_causes(&*error) {
                        // The pending switch will be rearmed when the daemon starts.
                        return Ok(SwitchSettlement::Abandoned);
                    }
                    tracing::warn!(
                        error = &RedactedError::new(error.as_ref()) as &(dyn Error + 'static),
                        "the target could not take the hand-over brief"
                    );
                    return self.finish_hand_over(&hand_over, false).await;
                }
            };
            delivered.settled(self.finish_hand_over(&hand_over, true).await, |error| {
                ProviderSwitchError::Driver(DriverError::Internal(error))
            })
        } else {
            Ok(result)
        }
    }

    /// The stored device and dispatch status decide the interrupt even after a restart.
    pub(super) async fn switch_now(
        &self,
        agent_id: AgentId,
        switch_id: &SwitchId,
        interventions: &InterventionService,
    ) -> Result<SwitchSettlement, ProviderSwitchError> {
        let mut row = self.read_row(agent_id).await?;
        let Some(mut pending) = row
            .pending_switch
            .take()
            .filter(|pending| &pending.switch.switch_id == switch_id)
        else {
            return Ok(SwitchSettlement::Abandoned);
        };
        let session_id = row.session_id;
        let read_bound = session_read_bound(&*self.read_damaged_from_sequence, &session_id, None);
        let live = self
            .pool
            .read(ReadLength::Short, move |connection| {
                read_interrupt_target(connection, &session_id, agent_id, read_bound)
                    .map_err(ProviderSwitchError::from)
            })
            .await?;
        if let Some((target_run_id, expected_run_version)) = live {
            if pending.interrupt_dispatch == Some(InterruptDispatch::Dispatched) {
                return self
                    .settle_failed(
                        &row,
                        &pending,
                        AgentBindingSwitchFailureReason::InterruptRefused,
                        None,
                    )
                    .await;
            }
            let destination = target_binding(&row.binding, &pending.switch.pending_axes, None);
            self.switch_landing(&row, &destination).await?;
            let actor = InterventionDeviceActor::new(pending.actor.clone())
                .ok_or(ProviderSwitchError::MissingDevice)?;
            let request =
                AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::ReturnToDraft {
                    exchange_event_id: None,
                    target_run_id,
                    expected_run_version,
                    client_idempotency_key: mint_client_key(),
                    reason: None,
                    deliver_first: None,
                });
            let (dispatched, stopped) = match interventions
                .apply_intervention(request, InterventionActor::Device(actor), None)
                .await
                .map(|receipt| receipt.answer)
            {
                Ok(
                    AgentRunInterveneResponse::Applied { .. }
                    | AgentRunInterveneResponse::Degraded { .. },
                ) => (true, true),
                Ok(
                    AgentRunInterveneResponse::Accepted { .. }
                    | AgentRunInterveneResponse::Requested { .. },
                ) => (true, false),
                Ok(
                    AgentRunInterveneResponse::Rejected { .. }
                    | AgentRunInterveneResponse::Expired { .. }
                    | AgentRunInterveneResponse::Failed { .. },
                ) => (false, false),
                Err(error) => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "the agent's interrupt failed"
                    );
                    (false, false)
                }
            };
            if dispatched {
                let _hold = self.locks.acquire(agent_id).await;
                let current = self.read_row(agent_id).await?;
                if current
                    .pending_switch
                    .as_ref()
                    .map(|stored| &stored.switch.switch_id)
                    != Some(switch_id)
                {
                    return Ok(SwitchSettlement::Abandoned);
                }
                pending.interrupt_dispatch = Some(InterruptDispatch::Dispatched);
                self.writer
                    .write(vec![write_pending_switch(&agent_id, &pending)])
                    .await?;
                self.agent_changes.raise(session_id);
            }
            if !stopped {
                return self
                    .settle_failed(
                        &row,
                        &pending,
                        AgentBindingSwitchFailureReason::InterruptRefused,
                        None,
                    )
                    .await;
            }
        }
        Box::pin(self.settle(agent_id, pending.switch.switch_id, None)).await
    }
}
