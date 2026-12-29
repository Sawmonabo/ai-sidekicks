//! One press follows its recorded conversation. A resting independent agent needs its own
//! admitted turn, with the press as its opening instead of a queued message from the person.

use std::sync::{Arc, Mutex};

use sidekicks_approval::reviewer_denials::{
    ApprovalDispatch, DenialOverrideError, ReviewerDenials,
};
use sidekicks_contracts::approval::{
    ApprovalDenialOverrideRequest, ApprovalDenialOverrideResponse,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::ports::LeadWake;
use sidekicks_provider::driver::run_control::{DaemonTurnBinding, DenialOverrideOutcome};
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_std::mutex_lock::lock;

use super::{
    AgentStart, ChildRunScope, DriverError, ExecutionPosture, PortError, QueueAdmission,
    QueueError, ReadLength, RunAgentReader, RunId, RunStateReader, live_child_runs,
    read_run_provider, session_read_bound,
};
use crate::provider_session::errors::ProviderSessionError;
use crate::recorder::session_agent_queued;
use crate::service::RunQueue;

type ApprovalResult = Result<DenialOverrideOutcome, DriverError>;

/// The engine can fail on either side of provider acceptance. Keep the receipt apart
/// from the result of the start so a failed continuation never resends a taken approval.
pub(in crate::admission) struct ApprovalTurn {
    /// Retains the original bridge task and its delivery grant.
    pub(super) original_run: RunId,
    /// No replacement conversation may receive this approval.
    pub(super) resume_handle: String,
    press: Mutex<Option<ApprovalDispatch>>,
    receipt: Mutex<Option<ApprovalResult>>,
}

impl RunQueue {
    /// Finish an admitted press and its receipt even if the requesting screen disconnects.
    /// Only the lead's own conversation needs to wake the session's lead.
    pub async fn override_denial(
        self: &Arc<Self>,
        records: Arc<ReviewerDenials>,
        request: ApprovalDenialOverrideRequest,
    ) -> Result<ApprovalDenialOverrideResponse, DenialOverrideError> {
        let queue = Arc::clone(self);
        self.admission()
            .tasks
            .spawn(async move {
                records
                    .override_denial(&request, |press| async move {
                        if let Some(owner) = &press.params.independent
                            && press.params.helper_parent.is_some()
                            && press.driver.needs_helper_resume(owner.agent_id)
                        {
                            queue.reopen_for_helper(press).await.map_err(approval_error)
                        } else if press.params.independent.is_some() {
                            queue
                                .admission()
                                .approve_agent(press)
                                .await
                                .map_err(approval_error)
                        } else {
                            queue
                                .run_with_lead_free(
                                    press.params.session_id,
                                    LeadWake::IfNeeded,
                                    |_| async move {
                                        press.driver.override_denial(press.params).await
                                    },
                                )
                                .await
                                .map_err(approval_error)?
                        }
                    })
                    .await
            })
            .await
            .map_err(|error| DenialOverrideError::Driver(DriverError::Internal(Box::new(error))))?
    }
}

fn approval_error(error: QueueError) -> DriverError {
    if let QueueError::Refused(refusal) = error {
        refusal.into()
    } else if let QueueError::Driver(driver) = error {
        driver
    } else {
        DriverError::Internal(Box::new(error))
    }
}

impl QueueAdmission {
    // Serialize the choice with other sends, then let the recorded run keep its place
    // while it waits for budget, memory, the provider and the start gates.
    async fn approve_agent(
        self: &Arc<Self>,
        mut press: ApprovalDispatch,
    ) -> Result<DenialOverrideOutcome, QueueError> {
        let session_id = press.params.session_id;
        let unavailable = || session_process_unavailable(session_id);
        let owner = press.params.independent.as_mut().ok_or_else(unavailable)?;
        let original_run = owner.run_id;
        let agent = owner.agent_id;
        let resume_handle = press
            .params
            .resume_handle
            .clone()
            .filter(|handle| !handle.is_empty())
            .ok_or_else(unavailable)?;
        let hold = self.deps.session_lock.hold_checked(session_id).await?;
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
        let (parent, active, selected) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let reader = &reader.unchecked_transaction()?;
                let parent = RunStateReader::new(reader)
                    .read_run_parentage(&original_run)?
                    .filter(|run| run.session_id == session_id)
                    .and_then(|run| run.parent_run_id)
                    .ok_or_else(|| session_process_unavailable(session_id))?;
                let runs = live_child_runs(
                    reader,
                    session_id,
                    agent,
                    bound,
                    ChildRunScope::Conversation,
                )?;
                let active = if let Some(id) = runs.last() {
                    let provider = read_run_provider(reader, id)?
                        .filter(|provider| provider.independent_owner == Some(*id))
                        .ok_or_else(|| session_process_unavailable(session_id))?;
                    let binding = read_binding(reader, &provider.binding_id)?
                        .filter(|binding| binding.run_id == *id)
                        .ok_or_else(|| session_process_unavailable(session_id))?;
                    Some(binding)
                } else {
                    None
                };
                let selected =
                    RunAgentReader::new(reader).read_agent_binding(&session_id, &original_run)?;
                Ok::<_, QueueError>((parent, active, selected))
            })
            .await?;
        if selected.agent_id != agent
            || !self
                .deps
                .providers
                .matches_driver(&selected.binding.provider_name, press.driver.as_ref())?
            || press
                .params
                .account_pin
                .as_ref()
                .is_some_and(|pin| Some(pin) != selected.binding.provider_account_id.as_ref())
        {
            return Err(unavailable().into());
        }
        press
            .params
            .account_pin
            .clone_from(&selected.binding.provider_account_id);
        let active_run = active.is_some();
        if let Some(binding) = active {
            if binding.resume_handle.as_ref() != Some(&resume_handle)
                || press
                    .params
                    .account_pin
                    .as_ref()
                    .is_some_and(|pin| *pin != binding.spawn_config.provider_account_id)
                || !self
                    .deps
                    .providers
                    .matches_driver(&binding.provider_name, press.driver.as_ref())?
            {
                return Err(unavailable().into());
            }
            owner.run_id = binding.run_id;
            owner.binding_id = binding.id;
        }
        // A native helper may still be reachable through a held bridge. Its parent is
        // never the recipient, even when the provider can reopen the helper itself.
        if active_run || press.params.helper_parent.is_some() {
            return press
                .driver
                .override_denial(press.params)
                .await
                .map_err(Into::into);
        }
        self.check_child_start(&hold, parent, Some(agent)).await?;
        let leg = read_agent_leg(
            &self.deps.pool,
            &*self.deps.read_damaged_from_sequence,
            session_id,
            agent,
            selected.binding.provider_name,
        )
        .await
        .map_err(ProviderSessionError::from)?
        .filter(|leg| {
            leg.resume_handle.as_ref() == Some(&resume_handle)
                && press
                    .params
                    .account_pin
                    .as_ref()
                    .is_none_or(|pin| *pin == leg.spawn_config.provider_account_id)
        })
        .ok_or_else(unavailable)?;
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        let queued = session_agent_queued(
            session_id,
            run_id,
            agent,
            Some(parent),
            leg.spawn_config.provider_account_id,
            self.lead_run_config(session_id).await?,
        );
        self.deps
            .recorder
            .record_next_run(queued, &[], &WireInstant::now())
            .await?;
        let done = self.begin(run_id).ok_or_else(unavailable)?;
        drop(hold);
        let approval = Arc::new(ApprovalTurn {
            original_run,
            resume_handle,
            press: Mutex::new(Some(press)),
            receipt: Mutex::default(),
        });
        let result = Box::pin(self.start_dispatch(
            session_id,
            run_id,
            parent,
            None,
            Some(Arc::clone(&approval)),
        ))
        .await;
        let receipt = lock(&approval.receipt).take();
        // A failed engine start still owes the queue its ordinary settlement. The
        // provider's own receipt survives a later failure to commit or close the run.
        let answer = match (receipt, result) {
            (Some(Ok(DenialOverrideOutcome::Delivered)), Err(error)) => Ok(
                DenialOverrideOutcome::ContinuationFailed(approval_error(error)),
            ),
            (receipt, Err(error)) => {
                self.settle_failed_start(session_id, run_id, error).await;
                receipt.unwrap_or_else(|| Err(unavailable().into()))
            }
            (receipt, Ok(())) => receipt.unwrap_or_else(|| Err(unavailable().into())),
        };
        self.finish(run_id, &done);
        self.note_run_change(session_id);
        answer.map_err(Into::into)
    }
}

impl ApprovalTurn {
    /// Bind this admission to the one press before dispatch and retain its outcome.
    pub(super) async fn open(
        &self,
        turn: &AgentStart,
        binding_id: RuntimeBindingId,
        step_bound: Option<SafeInt<1>>,
        account: &ProviderAccountId,
    ) -> Result<ExecutionPosture, PortError> {
        let session_id = turn.session_id;
        let unavailable = || session_process_unavailable(session_id);
        let sessions = &turn.admission.deps.provider_sessions;
        sessions.refuse_stopping(session_id)?;
        let delivery = sessions
            .posture_for_delivery(session_id, turn.run_id)?
            .with_grants(turn.grants().cloned());
        let mut press = lock(&self.press).take().ok_or_else(unavailable)?;
        let agent = press.params.independent.as_mut().ok_or_else(unavailable)?;
        if !Arc::ptr_eq(&turn.driver, &press.driver)
            || agent.agent_id != turn.agent.agent_id
            || press
                .params
                .account_pin
                .as_ref()
                .is_some_and(|pin| pin != account)
        {
            return Err(unavailable().into());
        }
        agent.run_id = turn.run_id;
        agent.binding_id = binding_id.clone();
        agent.opening = Some(DaemonTurnBinding {
            binding_id,
            delivery: delivery.clone(),
            agent_id: agent.agent_id,
            step_bound,
        });
        let result = press.driver.override_denial(press.params).await;
        // A write cut after the turn took its posture may still start the turn. Keep
        // the run alive, but let the approval service hold the unanswered press.
        let started = matches!(
            result,
            Ok(DenialOverrideOutcome::Delivered) | Err(DriverError::Unanswered(_))
        );
        *lock(&self.receipt) = Some(result);
        if !started {
            return Err("the agent's approval turn did not start".into());
        }
        delivery
            .sent()
            .ok_or_else(|| "the agent's approval turn reported no posture".into())
    }
}
