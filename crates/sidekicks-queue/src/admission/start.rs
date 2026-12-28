//! The account and launch checks for new work. Replays and the later opening of
//! a committed item never retry a provider here.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::driver::binding_switch::target_binding;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::contract::{ProviderDriver, SessionLaunch};
use sidekicks_provider::driver::session_control::{SessionAccountPin, conversation_key};
use sidekicks_provider::driver::session_messages::{WriterRead, require_desktop_writer};
use sidekicks_provider::runtime_binding::store::{RuntimeBinding, read_binding};
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::driver_resolution::{resolve_admitted_account, resolve_session_driver};
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::read::{read_run_provider, read_session_live_runs};
use sidekicks_session::run::stored_leg::{
    read_lead_binding, read_lead_binding_on, returning_payer,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::SessionAppendRefusal;
use sidekicks_store::events::session::ownership::writable;
use sidekicks_store::events::session::read::session_read_bound;
use tokio_util::sync::CancellationToken;

use super::QueueAdmission;
use crate::error::QueueError;
use crate::provider_session::ProviderSessions;
use crate::provider_session::errors::ProviderSessionError;
use crate::send::{lead_runs, run_changed};

/// The next run's destination, or the active run's original provider when steering.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WorkTarget {
    /// The driver whose launch was checked.
    pub(crate) provider: ProviderId,
    /// The process and account selection checked for this send.
    pub(crate) launch: SessionLaunch,
    agent: AgentId,
    pin: Option<ProviderAccountId>,
    conversation: Option<ProviderToken>,
    committed: bool,
}

impl WorkTarget {
    /// Only an unopened committed conversation can wait for its payer here.
    /// A steer or hand-over may itself be needed for the driver to move.
    pub(crate) fn awaiting_payer(&self, sessions: &ProviderSessions) -> bool {
        self.committed
            && self.pin.is_none()
            && self.conversation.is_some()
            && sessions.cold_lead_moving(self.launch.session_id, &self.provider)
    }

    /// The first conversation can open while admission waits. An existing conversation
    /// cannot be replaced, and only following work can cross a payer change.
    pub(crate) fn require_destination(&self, current: &Self) -> Result<(), QueueError> {
        if self.agent != current.agent
            || self.provider != current.provider
            || self.pin != current.pin
            || (self.pin.is_some()
                && self.launch.provider_account_id != current.launch.provider_account_id)
            || (self.conversation.is_some() && self.conversation != current.conversation)
        {
            return Err(run_changed(self.launch.session_id).into());
        }
        Ok(())
    }
}

// Only admission reports a missing driver. Later checks read the same
// destination and payer without posting a notice.
struct WorkRoute {
    agent: AgentId,
    provider: ProviderId,
    committed: bool,
    pending_provider: bool,
    pin: Option<ProviderAccountId>,
    leg: Option<RuntimeBinding>,
}

impl QueueAdmission {
    /// Read the same run route as the send. Only an unstarted lead takes a
    /// pending move. Once the run has opened, its actual conversation wins
    /// even while its hand-over is waiting to commit.
    async fn work_route(&self, session_id: SessionId) -> Result<WorkRoute, QueueError> {
        let bound = session_read_bound(&*self.deps.read_damaged_from_sequence, &session_id, None);
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if !writable(&snapshot, session_id)? {
                    return Err(QueueError::Refused(SessionAppendRefusal::ReadOnly.into()));
                }
                let lead = read_session_lead(&snapshot, &session_id, bound)?
                    .ok_or_else(|| session_not_found(&session_id))?;
                let (live, interrupted) = lead_runs(&snapshot, session_id)?;
                let active = live.or(interrupted);
                let actual = active
                    .as_ref()
                    .map(|run| read_run_provider(&snapshot, run))
                    .transpose()?
                    .flatten();
                let visible = match live {
                    Some(run) => read_session_live_runs(&snapshot, &session_id, bound)?
                        .into_iter()
                        .find(|row| row.run_id == run && row.agent_id == Some(lead.agent_id)),
                    None => None,
                };
                let mut binding = lead.binding.clone();
                let mut leg = None;
                let mut pending_provider = false;
                if let Some(actual) = actual {
                    // An opened destination cannot inherit the outgoing provider's pin.
                    if actual.provider != binding.provider_name {
                        binding.provider_account_id = None;
                    }
                    binding.provider_name = actual.provider;
                    // A live lead already names its newest binding. Only a
                    // readable, resumable one replaces the history lookup.
                    if let Some(run) = visible {
                        leg = read_binding(&snapshot, &actual.binding_id)?
                            .filter(|leg| leg.run_id == run.run_id && leg.resume_handle.is_some());
                    }
                } else if (active.is_none()
                    || visible.is_some_and(|run| run.state == RunState::Queued))
                    && let Some(pending) = read_agent_row(&snapshot, &lead.agent_id)?
                        .and_then(|row| row.pending_switch)
                {
                    binding = target_binding(&binding, &pending.switch.pending_axes, None);
                    pending_provider = binding.provider_name != lead.binding.provider_name;
                }
                let committed = lead.binding.provider_name == binding.provider_name;
                let provider = binding.provider_name;
                if leg.is_none() {
                    leg =
                        read_lead_binding_on(&snapshot, &session_id, bound, Some(&provider), true)?
                            .and_then(|source| source.binding);
                }
                if !committed
                    && let Some(destination) = leg
                        .as_ref()
                        .filter(|leg| leg.spawn_config.is_account_pinned)
                {
                    binding.provider_account_id =
                        Some(destination.spawn_config.provider_account_id.clone());
                }
                Ok::<_, QueueError>(WorkRoute {
                    agent: lead.agent_id,
                    provider,
                    pin: binding.provider_account_id,
                    committed,
                    pending_provider,
                    leg,
                })
            })
            .await
    }

    /// A queued turn can switch providers before its first dispatch. Both its
    /// current conversation and the one it would resume must be available.
    pub(super) async fn work_writer(
        &self,
        session_id: SessionId,
        read: WriterRead,
    ) -> Result<ConversationWriter, QueueError> {
        let current = self
            .deps
            .provider_sessions
            .prepare_writer(session_id, read)
            .await?;
        if current != ConversationWriter::Available {
            return Ok(current);
        }
        let route = self.work_route(session_id).await?;
        if !route.committed
            && let Some(destination) = route.leg
        {
            return Ok(self
                .deps
                .provider_sessions
                .prepare_leg(session_id, &destination, read)
                .await?);
        }
        Ok(current)
    }

    /// The account for a queued lead's next start. A gate or restart may separate
    /// this read from the opening, which resolves the actual payer under the provider hold.
    pub(super) async fn work_payer(
        &self,
        session_id: SessionId,
    ) -> Result<ProviderAccountId, QueueError> {
        let route = self.work_route(session_id).await?;
        self.route_payer(session_id, &route).await
    }

    async fn route_payer(
        &self,
        session_id: SessionId,
        route: &WorkRoute,
    ) -> Result<ProviderAccountId, QueueError> {
        if route.pending_provider
            && route.pin.is_none()
            && let Some(leg) = &route.leg
        {
            return Ok(returning_payer(
                &self.deps.pool,
                &*self.deps.read_damaged_from_sequence,
                session_id,
                route.agent,
                leg,
            )
            .await?);
        }
        let bound = route
            .leg
            .as_ref()
            .map(|leg| &leg.spawn_config.provider_account_id)
            .or(route.pin.as_ref());
        Ok(resolve_admitted_account(
            &self.deps.provider_accounts,
            &route.provider,
            bound.cloned(),
        )
        .await?)
    }

    /// Re-read a destination after a wait without starting a provider or posting a notice.
    pub(crate) async fn work_target(
        &self,
        session_id: SessionId,
    ) -> Result<WorkTarget, QueueError> {
        let route = self.work_route(session_id).await?;
        self.resolve_work_target(session_id, route).await
    }

    async fn resolve_work_target(
        &self,
        session_id: SessionId,
        route: WorkRoute,
    ) -> Result<WorkTarget, QueueError> {
        if let Some(target) = &route.leg {
            self.deps
                .providers
                .lookup(&target.provider_name)?
                .require_leg_writer(session_id, target, WriterRead::Current)
                .await?;
        }
        let provider_account_id = self.route_payer(session_id, &route).await?;
        let account_pin = SessionAccountPin::for_binding(route.pin.as_ref());
        let conversation = route
            .leg
            .as_ref()
            .and_then(|leg| leg.resume_handle.as_deref())
            .map(conversation_key);
        let runtime_metadata = route.leg.map(|leg| leg.runtime_metadata);
        Ok(WorkTarget {
            agent: route.agent,
            pin: route.pin,
            provider: route.provider,
            committed: route.committed,
            conversation,
            launch: SessionLaunch {
                is_fresh: false,
                session_id,
                provider_account_id,
                account_pin,
                runtime_metadata,
            },
        })
    }

    /// Check the committed session under the queue hold as well as the route
    /// selected earlier. Never launch the driver here.
    pub(crate) async fn require_writer(&self, session_id: SessionId) -> Result<(), QueueError> {
        let writer = self
            .deps
            .provider_sessions
            .prepare_writer(session_id, WriterRead::Current)
            .await?;
        Ok(require_desktop_writer(session_id, writer)?)
    }

    /// No queue hold crosses a launch check or wait. A dispatched recovery
    /// owns its guards until completion even if the original send is canceled.
    pub(crate) async fn admit_new_work(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<(WorkTarget, Arc<dyn ProviderDriver>), QueueError> {
        let route = self.work_route(session_id).await?;
        let provider = &route.provider;
        let sessions = &self.deps.provider_sessions;
        let driver = match self.deps.providers.lookup(provider) {
            Ok(driver) => driver,
            Err(error) => {
                return Err(sessions
                    .answer_failed_start(session_id, provider, error.into())
                    .await
                    .into());
            }
        };
        let mut target = self.resolve_work_target(session_id, route).await?;
        loop {
            let provider = &target.provider;
            if target.awaiting_payer(sessions) {
                sessions
                    .wait_for_landing(session_id.into(), provider)
                    .await?;
                let current = self.work_target(session_id).await?;
                target.require_destination(&current)?;
                target = current;
                continue;
            }
            let state = sessions
                .session_process_state(session_id, driver.as_ref())
                .await;
            let checked = driver.check_session_start(target.launch.clone()).await;
            let current = self.work_target(session_id).await?;
            target.require_destination(&current)?;
            if current.launch.provider_account_id != target.launch.provider_account_id
                || current.awaiting_payer(sessions)
            {
                target = current;
                continue;
            }
            let wake = match checked {
                Ok(wake) => wake,
                Err(error) => {
                    return Err(sessions
                        .answer_failed_start(session_id, provider, error.into())
                        .await
                        .into());
                }
            };
            let restart = state == SessionProcessState::StoppedAfterCrashLoop
                && target.committed
                && (target.launch.runtime_metadata.is_some() || wake.is_none());
            if !restart && wake.is_none() {
                break;
            }
            let wake = if restart { None } else { wake };
            let place = self.wait_for_start(session_id, provider).await?;
            let admission = Arc::clone(self);
            let expected = target.clone();
            let driver = Arc::clone(&driver);
            let canceled = CancellationToken::new();
            let _cancel = canceled.clone().drop_guard();
            let changed = self
                .tasks
                .spawn(async move {
                    let _place = place;
                    let sessions = &admission.deps.provider_sessions;
                    sessions
                        .wake_service(&admission, &expected, canceled, driver.as_ref(), wake)
                        .await
                })
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))??;
            let Some(current) = changed else { break };
            target = current;
        }
        Ok((target, driver))
    }

    /// Resolve the committed lead's driver and actual conversation payer. Before the first
    /// conversation, use the explicit pin or current account. A missing driver posts the
    /// session's notice before refusing the start.
    pub(crate) async fn admit_session_account(
        &self,
        session_id: SessionId,
    ) -> Result<(ProviderId, ProviderAccountId, Arc<dyn ProviderDriver>), QueueError> {
        let source = read_lead_binding(
            &self.deps.pool,
            self.deps.read_damaged_from_sequence.as_ref(),
            session_id,
            None,
            true,
        )
        .await
        .map_err(ProviderSessionError::from)?;
        let provider = source
            .as_ref()
            .map(|source| source.lead.binding.provider_name.clone());
        let (provider, driver) =
            match resolve_session_driver(&self.deps.providers, &session_id, provider.clone()) {
                Ok(resolved) => resolved,
                Err(refusal) => {
                    let Some(provider) = provider else {
                        return Err(refusal.into());
                    };
                    return Err(self
                        .deps
                        .provider_sessions
                        .answer_failed_start(session_id, &provider, refusal.into())
                        .await
                        .into());
                }
            };
        let bound = source.as_ref().and_then(|source| source.payer().cloned());
        let provider_account_id =
            resolve_admitted_account(&self.deps.provider_accounts, &provider, bound).await?;
        Ok((provider, provider_account_id, driver))
    }
}
