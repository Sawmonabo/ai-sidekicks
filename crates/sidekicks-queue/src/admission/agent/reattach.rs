//! Reattach a stored independent conversation without giving its parent a turn.
//! A direct opening and an approved tool call share the same writer, grant,
//! memory, payer and conversation checks.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sidekicks_approval::reviewer_denials::ApprovalDispatch;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::contract::account::MoveTarget;
use sidekicks_provider::driver::error_causes::session_process_unavailable;
use sidekicks_provider::driver::native_helpers::IdleHelperTarget;
use sidekicks_provider::driver::ports::{GoalConversation, LeadWake};
use sidekicks_provider::driver::run_control::{DenialOverrideOutcome, OverrideDenialParams};
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_session::agent_tree::lookup::helper_owner;
use sidekicks_session::queue_store::bridge;
use sidekicks_session::run::read::RunProvider;
use sidekicks_session::run::stored_leg::read_agent_leg;

use super::{
    AgentId, AgentOpening, ChildRunProvenance, ChildRunScope, DriverError, ObservedBinding,
    ProviderAccountId, ProviderDriver, QueueAdmission, QueueError, QueueItemReader, ReadLength,
    RunAgentReader, RunId, RunStateReader, RuntimeBinding, SessionId, compose_agent_entry,
    live_child_runs, session_read_bound,
};
use crate::provider_session::errors::ProviderSessionError;
use crate::service::RunQueue;

struct HelperOwner<'a> {
    session: SessionId,
    agent: AgentId,
    provider: ProviderId,
    driver: &'a Arc<dyn ProviderDriver>,
    original: RunId,
    helper: RunId,
    pin: Option<ProviderAccountId>,
    handle: Option<String>,
    approval: Option<&'a OverrideDenialParams>,
}

enum Attached {
    Retry,
    Ready,
    Approved(DenialOverrideOutcome),
}

impl RunQueue {
    /// Resume only the process required by this helper's recorded approval.
    pub(super) async fn reopen_for_helper(
        &self,
        press: ApprovalDispatch,
    ) -> Result<DenialOverrideOutcome, QueueError> {
        let session = press.params.session_id;
        let unavailable = || session_process_unavailable(session);
        let owner = press.params.independent.as_ref().ok_or_else(unavailable)?;
        let original = owner.binding_id.clone();
        let provider = self
            .admission()
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(read_binding(reader, &original)?.map(|leg| leg.provider_name))
            })
            .await?
            .ok_or_else(unavailable)?;
        self.attach_owner(HelperOwner {
            session,
            agent: owner.agent_id,
            provider,
            driver: &press.driver,
            original: owner.run_id,
            helper: press.params.run_id,
            pin: press.params.account_pin.clone(),
            handle: press.params.resume_handle.clone(),
            approval: Some(&press.params),
        })
        .await?
        .ok_or_else(|| unavailable().into())
    }

    /// Reattach the exact stored independent process. The caller opens the helper
    /// only after releasing the queue hold and obtaining a fresh provider selection.
    pub(crate) async fn reattach_independent(
        &self,
        helper: &IdleHelperTarget,
        driver: &Arc<dyn ProviderDriver>,
        carrier: RunProvider,
    ) -> Result<(), QueueError> {
        let session = helper.session_id;
        let unavailable = || session_process_unavailable(session);
        let agent = helper.direct_owner.ok_or_else(unavailable)?;
        let previous = helper.previous;
        let original = carrier.independent_owner.ok_or_else(unavailable)?;
        let provider = carrier.provider;
        let binding = carrier.binding_id;
        let handle = self
            .admission()
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    read_binding(reader, &binding)?.and_then(|leg| leg.resume_handle),
                )
            })
            .await?;
        self.attach_owner(HelperOwner {
            session,
            agent,
            provider,
            driver,
            original,
            helper: previous,
            pin: helper.account_pin.clone(),
            handle,
            approval: None,
        })
        .await?;
        Ok(())
    }

    // Reserve memory and the effective payer before the queue hold. Existing
    // takes the provider and transition holds without waking the session lead.
    async fn attach_owner(
        &self,
        target: HelperOwner<'_>,
    ) -> Result<Option<DenialOverrideOutcome>, QueueError> {
        let admission = self.admission();
        let deps = &admission.deps;
        let session_id = target.session;
        let unavailable = || session_process_unavailable(session_id);
        let provider = target.provider.clone();
        if !deps
            .providers
            .matches_driver(&provider, target.driver.as_ref())?
        {
            return Err(unavailable().into());
        }
        let movement = MoveTarget {
            session_id,
            independent_agent: Some(target.agent),
        };
        let follows = target.pin.is_none();
        let current_leg = || {
            read_agent_leg(
                &deps.pool,
                &*deps.read_damaged_from_sequence,
                session_id,
                target.agent,
                provider.clone(),
            )
        };
        loop {
            if follows {
                deps.provider_sessions
                    .wait_for_landing(movement, &provider)
                    .await?;
            }
            let leg = current_leg()
                .await
                .map_err(ProviderSessionError::from)?
                .filter(|leg| {
                    leg.resume_handle == target.handle
                        && leg
                            .resume_handle
                            .as_ref()
                            .is_some_and(|handle| !handle.is_empty())
                        && target
                            .pin
                            .as_ref()
                            .is_none_or(|pin| *pin == leg.spawn_config.provider_account_id)
                })
                .ok_or_else(unavailable)?;
            let place = if target
                .driver
                .starts_agent_process(
                    target.agent,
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
            let target = &target;
            let admission = &admission;
            let answer = self
                .run_with_lead_free(
                    session_id,
                    LeadWake::Existing(GoalConversation::Independent(Arc::clone(&leg))),
                    |account| async move {
                        let _account = account;
                        // The switch can land completely while the request waits
                        // for memory, credentials or the queue. Check before using
                        // the stored payer for any writer or grant decisions.
                        if follows {
                            if deps
                                .provider_sessions
                                .pending_move(movement, &leg.provider_name)
                                .is_some()
                            {
                                return Ok(Attached::Retry);
                            }
                            let current = current_leg()
                                .await
                                .map_err(ProviderSessionError::from)?
                                .ok_or_else(unavailable)?;
                            if current.id != leg.id
                                || current.spawn_config.provider_account_id
                                    != leg.spawn_config.provider_account_id
                            {
                                return Ok(Attached::Retry);
                            }
                        }
                        admission.resume_helper_owner(target, &leg).await
                    },
                )
                .await;
            drop(place);
            // Only the outer result proves that the callback never ran. A busy
            // answer from the driver inside the callback must reach the caller.
            match answer {
                Ok(result) => match result? {
                    Attached::Retry => {}
                    Attached::Ready => return Ok(None),
                    Attached::Approved(answer) => return Ok(Some(answer)),
                },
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

impl QueueAdmission {
    async fn resume_helper_owner(
        &self,
        target: &HelperOwner<'_>,
        leg: &RuntimeBinding,
    ) -> Result<Attached, QueueError> {
        let session = target.session;
        let unavailable = || session_process_unavailable(session);
        let id = target.agent;
        let original = target.original;
        let helper_run = target.helper;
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
                    || helper_owner(reader, session, helper_run, &provider, bound)? != Some(id)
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
            || !target.driver.needs_helper_resume(id)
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
        let Some(opened) = sessions
            .open_agent(
                target.driver.as_ref(),
                run,
                &dispatch.agent,
                &dispatch.prepared,
                dispatch.working_folder,
                AgentOpening::Helper(leg),
            )
            .await
            .map_err(QueueError::AgentStart)?
        else {
            return Ok(Attached::Retry);
        };
        let bound = Arc::new(AtomicBool::new(false));
        let answer = async {
            sessions.refuse_stopping(session)?;
            if let Some(grant) = grant {
                grant.verify_live(
                    &self.deps.providers,
                    target.driver.as_ref(),
                    session,
                    &dispatch.agent,
                )?;
            }
            let Some(mut params) = target.approval.cloned() else {
                return Ok(Attached::Ready);
            };
            let owner = params.independent.as_mut().ok_or_else(unavailable)?;
            owner.run_id = run;
            owner.binding_id = opened;
            // An uncertain answer retains the process only after a native write.
            let dispatched = Arc::clone(&bound);
            let bind = params.bind_recipient;
            params.bind_recipient = Arc::new(move |process| {
                bind(process);
                dispatched.store(true, Ordering::Release);
            });
            target
                .driver
                .override_denial(params)
                .await
                .map(Attached::Approved)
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
                .retain_conversation(session, id, run, target.driver)
                .await
            {
                tracing::warn!(
                    %session,
                    error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "closing a superseded agent binding failed"
                );
            }
        } else {
            target.driver.close_agent_run(run).await?;
        }
        answer
    }
}
