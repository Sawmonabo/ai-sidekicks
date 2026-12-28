//! One press follows its recorded conversation. A resting independent agent needs its own
//! admitted turn, with the press as its opening instead of a queued message from the person.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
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
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::account::MoveTarget;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::ports::{GoalConversation, LeadWake};
use sidekicks_provider::driver::run_control::{DaemonTurnBinding, DenialOverrideOutcome};
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, read_binding};
use sidekicks_session::queue_store::bridge;
use sidekicks_session::run::stored_leg::read_agent_leg;
use sidekicks_std::mutex_lock::lock;

use super::{
    AgentOpening, AgentStart, ChildRunProvenance, ChildRunScope, DriverError, ExecutionPosture,
    ObservedBinding, PortError, QueueAdmission, QueueError, QueueItemReader, ReadLength,
    RunAgentReader, RunId, RunStateReader, compose_agent_entry, helper_owner, live_child_runs,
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

    // Reserve memory and the effective payer before taking the queue hold. Existing
    // takes the provider and transition holds without waking the session lead.
    async fn reopen_for_helper(
        &self,
        press: ApprovalDispatch,
    ) -> Result<DenialOverrideOutcome, QueueError> {
        let admission = self.admission();
        let deps = &admission.deps;
        let session_id = press.params.session_id;
        let unavailable = || session_process_unavailable(session_id);
        let owner = press.params.independent.as_ref().ok_or_else(unavailable)?;
        let original = owner.binding_id.clone();
        let provider = deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(read_binding(reader, &original)?.map(|leg| leg.provider_name))
            })
            .await?
            .ok_or_else(unavailable)?;
        if !Arc::ptr_eq(&press.driver, &deps.providers.lookup(&provider)?) {
            return Err(unavailable().into());
        }
        let target = MoveTarget {
            session_id,
            independent_agent: Some(owner.agent_id),
        };
        let follows = press.params.account_pin.is_none();
        let current_leg = || {
            read_agent_leg(
                &deps.pool,
                &*deps.read_damaged_from_sequence,
                session_id,
                owner.agent_id,
                provider.clone(),
            )
        };
        loop {
            if follows {
                deps.provider_sessions
                    .wait_for_landing(target, &provider)
                    .await?;
            }
            let leg = current_leg()
                .await
                .map_err(ProviderSessionError::from)?
                .filter(|leg| {
                    leg.resume_handle == press.params.resume_handle
                        && leg
                            .resume_handle
                            .as_ref()
                            .is_some_and(|handle| !handle.is_empty())
                        && press
                            .params
                            .account_pin
                            .as_ref()
                            .is_none_or(|pin| *pin == leg.spawn_config.provider_account_id)
                })
                .ok_or_else(unavailable)?;
            let place = if press
                .driver
                .starts_agent_process(
                    owner.agent_id,
                    leg.spawn_config.provider_account_id.clone(),
                    None,
                    None,
                )
                .await
            {
                Some(admission.wait_for_start(session_id, &provider).await?)
            } else {
                None
            };
            let leg = Arc::new(leg);
            let press = &press;
            let admission = &admission;
            let answer = self
                .run_with_lead_free(
                    session_id,
                    LeadWake::Existing(GoalConversation::Independent(Arc::clone(&leg))),
                    |account| async move {
                        let _account = account;
                        // The switch can land completely while this press waits
                        // for memory, credentials or the queue. Check before using
                        // the stored payer for any writer or grant decisions.
                        if follows {
                            if deps
                                .provider_sessions
                                .pending_move(target, &leg.provider_name)
                                .is_some()
                            {
                                return Ok(None);
                            }
                            let current = current_leg()
                                .await
                                .map_err(ProviderSessionError::from)?
                                .ok_or_else(unavailable)?;
                            if current.id != leg.id
                                || current.spawn_config.provider_account_id
                                    != leg.spawn_config.provider_account_id
                            {
                                return Ok(None);
                            }
                        }
                        admission.resume_helper_owner(press, &leg).await
                    },
                )
                .await;
            drop(place);
            // Only the outer result proves that the callback never ran. A busy
            // answer from the driver inside the callback must reach the caller.
            match answer {
                Ok(result) => {
                    if let Some(answer) = result? {
                        return Ok(answer);
                    }
                }
                Err(QueueError::ProviderSession(ProviderSessionError::Driver(
                    DriverError::SessionTurnInFlight { .. },
                ))) => {
                    deps.provider_sessions
                        .wait_for_existing_start(session_id, provider.clone())
                        .await?;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn approval_error(error: QueueError) -> DriverError {
    match error {
        QueueError::Refused(refusal) => refusal.into(),
        QueueError::Driver(error) => error,
        other => DriverError::Internal(Box::new(other)),
    }
}

impl QueueAdmission {
    // The parent stays ended. Reattach the selected conversation and let the driver's
    // normal helper admission create the only turn. None means a preflight retry.
    async fn resume_helper_owner(
        &self,
        press: &ApprovalDispatch,
        leg: &RuntimeBinding,
    ) -> Result<Option<DenialOverrideOutcome>, QueueError> {
        let mut params = press.params.clone();
        let session = params.session_id;
        let unavailable = || session_process_unavailable(session);
        let owner = params.independent.as_mut().ok_or_else(unavailable)?;
        let id = owner.agent_id;
        let original = owner.run_id;
        let denied = params.run_id;
        let run = leg.run_id;
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session, None);
        let provider = leg.provider_name.clone();
        let (agent, task) = self
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let reader = &reader.unchecked_transaction()?;
                let agents = RunAgentReader::new(reader);
                let agent = agents.read_agent_binding(&session, &run)?;
                let task = QueueItemReader::new(reader).bridge_task(&session, &original)?;
                if agent.agent_id != id
                    || agent.pending_switch.is_some()
                    || helper_owner(reader, session, denied, &provider, bound)? != Some(id)
                    || !bridge::can_reattach(reader, session, id, task.is_some())?
                    || !live_child_runs(reader, session, id, bound, ChildRunScope::Conversation)?
                        .is_empty()
                    || !RunStateReader::new(reader)
                        .read_run_parentage(&run)?
                        .is_some_and(|parent| {
                            parent.session_id == session
                                && parent.state.is_terminal()
                                && matches!(
                                    parent.reached_by,
                                    Some(
                                        ChildRunProvenance::BridgeRun
                                            | ChildRunProvenance::WorkflowStep
                                    )
                                )
                        })
                {
                    return Err(session_process_unavailable(session).into());
                }
                Ok::<_, QueueError>((agent, task))
            })
            .await?;
        if agent.binding.provider_name != leg.provider_name
            || agent
                .binding
                .provider_account_id
                .as_ref()
                .is_some_and(|account| account != &leg.spawn_config.provider_account_id)
            || !press.driver.needs_helper_resume(id)
        {
            return Err(unavailable().into());
        }
        let sessions = &self.deps.provider_sessions;
        require_desktop_writer(
            session,
            sessions
                .prepare_leg(session, leg, WriterRead::Current)
                .await?,
        )?;
        let dispatch = self
            .prepare_dispatch(
                session,
                compose_agent_entry(agent, ObservedBinding::default()),
                Some(leg.spawn_config.provider_account_id.clone()),
                task.as_ref(),
                None,
                None,
            )
            .await?;
        let grant = task.as_ref().and_then(|task| task.grant.as_deref());
        if let Some(grant) = grant {
            grant.verify_opening(&dispatch.agent, &dispatch.prepared.create_params)?;
        }
        owner.run_id = run;
        let Some(opened) = sessions
            .open_agent(
                press.driver.as_ref(),
                run,
                &dispatch.agent,
                &dispatch.prepared,
                dispatch.working_folder,
                AgentOpening::Helper(leg),
            )
            .await
            .map_err(QueueError::AgentStart)?
        else {
            return Ok(None);
        };
        owner.binding_id = opened;
        // A lost answer to a preflight read has no approval in flight. Only
        // the native request binds the press to this serving process.
        let bound = Arc::new(AtomicBool::new(false));
        let dispatched = Arc::clone(&bound);
        let bind = params.bind_recipient;
        params.bind_recipient = Arc::new(move |process| {
            bind(process);
            dispatched.store(true, Ordering::Release);
        });
        let answer = async {
            sessions.refuse_stopping(session)?;
            if let Some(grant) = grant {
                grant.verify_live(
                    &self.deps.providers,
                    press.driver.as_ref(),
                    session,
                    &dispatch.agent,
                )?;
            }
            press
                .driver
                .override_denial(params)
                .await
                .map_err(QueueError::from)
        }
        .await;
        if answer.is_ok()
            || (matches!(answer, Err(QueueError::Driver(DriverError::Unanswered(_))))
                && bound.load(Ordering::Acquire))
        {
            // This is only a process lifetime. Never mint a caller's bridge handle.
            self.lock().bridges.entry((session, id)).or_default();
            if let Err(error) = self
                .retain_conversation(session, id, run, &press.driver)
                .await
            {
                tracing::warn!(
                    %session,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "closing a superseded agent binding failed"
                );
            }
        } else {
            press.driver.close_agent_run(run).await?;
        }
        answer.map(Some)
    }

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
            || !Arc::ptr_eq(
                &press.driver,
                &self
                    .deps
                    .providers
                    .lookup(&selected.binding.provider_name)?,
            )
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
                || !Arc::ptr_eq(
                    &press.driver,
                    &self.deps.providers.lookup(&binding.provider_name)?,
                )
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
        let result = self
            .start_dispatch(
                session_id,
                run_id,
                parent,
                None,
                Some(Arc::clone(&approval)),
            )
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
