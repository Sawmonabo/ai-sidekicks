//! Record an account move against the addressed agent, reconcile lead access and
//! watch for a hand-back on the first request.

use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentBindingSwitchAccountState,
    AgentBindingSwitchFailureReason, AgentBindingSwitchTarget,
    AgentProviderBindingChangeFailedPayload, AgentProviderBindingChangedPayload,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::contract::account::{
    FirstRequestAfterMove, MoveTarget, SessionAccountMoveOutcome, SessionMoveResult,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_session::run::agent::followers::{move_binding_guard, read_move_binding};
use sidekicks_session::run::stored_leg::runtime_payer_guard;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_store::events::session::read::session_read_bound;

use super::{AccountSwitch, Landing, NamedLandings, PendingLanding};
use crate::orchestration::binding_switch::account_state_of;

impl NamedLandings {
    // A provider keeps this session at the handoff until the guarded append completes.
    // Neither the provider lock (possibly still held for acceptance) nor another driver
    // call may stand between it and this acknowledgement.
    pub(super) async fn settle(self: Arc<Self>, moved: SessionMoveResult) {
        let (target, landing) = match moved {
            Ok(moved) => (moved.target, Ok(moved.outcome)),
            Err((target, error)) => (target, Err(error)),
        };
        let session_id = target.session_id;
        let Some(PendingLanding {
            landing: mut lead,
            ownership,
        }) = lock(&self.followers).remove(&target)
        else {
            return;
        };
        let switch = Arc::clone(&self.switch);
        match landing {
            Ok(SessionAccountMoveOutcome::Landed {
                provider_account_id,
                previous_provider_account_id,
                first_request,
            }) => {
                // A newer plan can own the pending target already. Only the driver can
                // say whether it replaced this move or followed an effective landing.
                self.claim_move(target, true);
                switch
                    .land(
                        &mut lead,
                        previous_provider_account_id,
                        &provider_account_id,
                        &self.actor,
                    )
                    .await;
                let watch = switch.watch_first_request(
                    lead,
                    provider_account_id,
                    self.actor.clone(),
                    first_request,
                );
                lock(&self.watches).push(watch);
                if target.independent_agent.is_none() {
                    lock(&self.settlements).push(tokio::spawn(async move {
                        switch.reconcile_reviewed(session_id).await;
                    }));
                }
            }
            Ok(SessionAccountMoveOutcome::Replaced { landed_on }) => {
                self.claim_move(target, false);
                tracing::debug!(
                    %session_id,
                    landed_on = landed_on.as_str(),
                    "a newer switch replaced a session's move and records its landing"
                );
            }
            Err(error) => {
                // Never wait for the provider read lock on the acceptance path.
                let landing = Arc::clone(&self);
                lock(&self.settlements).push(tokio::spawn(async move {
                    let _ownership = ownership;
                    landing.fail(lead, error).await;
                }));
            }
        }
    }

    // Retire only this plan's target and retry state, under the same lock as hold_moves.
    fn claim_move(&self, target: MoveTarget, succeeded: bool) -> bool {
        let mut held = lock(&self.switch.held_moves);
        let Entry::Occupied(entry) = held.targets.entry(target) else {
            return false;
        };
        if entry.get().number != self.switch_number {
            return false;
        }
        entry.remove();
        if succeeded {
            self.switch.update_failures(&self.provider, |told| {
                told.remove(&target);
            });
        }
        true
    }

    async fn fail(&self, lead: Landing, error: DriverError) {
        let session_id = lead.target.session_id;
        let _hold = self.switch.locks.read(self.provider.clone()).await;
        if !self.claim_move(lead.target, false) {
            return;
        }
        // A retry of an owed follow tells each session of its failure once.
        let is_told = self.is_following
            && !lock(&self.switch.follows_owed)
                .entry(self.provider.clone())
                .or_default()
                .insert(lead.target);
        if is_told {
            tracing::warn!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "a session following the current account failed to move onto it again"
            );
        } else {
            self.switch
                .record_failed(&lead, &self.to, &self.actor, &error)
                .await;
        }
    }
}

impl AccountSwitch {
    // The driver keeps this landing ordered with later moves of the same conversation.
    pub(super) async fn land(
        &self,
        lead: &mut Landing,
        previous: Option<ProviderAccountId>,
        to: &ProviderAccountId,
        actor: &DeviceId,
    ) {
        if let Err(error) = self.record_landing(lead, previous, to, actor).await {
            tracing::warn!(
                session_id = %lead.target.session_id,
                error = &*error as &(dyn Error + 'static),
                "an account move's settlement was not appended"
            );
        }
    }

    // A model edit can land while the provider waits for a turn or another session. Preserve
    // that edit in both binding fields. A pin, provider change or later payer supersedes us.
    async fn record_landing(
        &self,
        landing: &mut Landing,
        previous: Option<ProviderAccountId>,
        to: &ProviderAccountId,
        actor: &DeviceId,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let session_id = landing.target.session_id;
        let damaged = &*self.deps.read_damaged_from_sequence;
        let mut retries = 2;
        loop {
            let bound = session_read_bound(damaged, &session_id, None);
            let target = landing.target;
            let Some(current) = self
                .deps
                .reads
                .read(ReadLength::Short, move |reader| {
                    let snapshot = reader.unchecked_transaction()?;
                    Ok::<_, super::ConversationReadError>(read_move_binding(
                        &snapshot, target, bound,
                    )?)
                })
                .await?
            else {
                return Ok(());
            };
            let Some(binding) = current.binding else {
                return Ok(());
            };
            if current.lead.agent_id != landing.lead.agent_id
                || current.lead.binding.provider_name != landing.lead.binding.provider_name
                || current.lead.binding.provider_account_id.is_some()
                || binding.spawn_config.is_account_pinned
                || binding.spawn_config.provider_account_id != *to
            {
                return Ok(());
            }
            landing.lead = current.lead;
            let event = binding_changed(landing, previous.clone(), to, actor);
            // Earlier appends may be queued but not yet committed. Check both facts on the
            // writer before the event can update the agent projection or the readable log.
            let linkage = SessionEventLinkage {
                transactional_prelude: vec![
                    move_binding_guard(target, current.sequence, bound),
                    runtime_payer_guard(
                        &session_id,
                        &landing.lead,
                        bound,
                        false,
                        Some((&binding.id, to)),
                    ),
                ],
                ..SessionEventLinkage::default()
            };
            match self.append_settlement(session_id, &event, linkage).await {
                Err(error)
                    if retries > 0 && matches!(error.refused_statement_index(), Some(0 | 1)) =>
                {
                    retries -= 1;
                }
                result => return result.map_err(Into::into),
            }
        }
    }

    // A prior move may have settled late. The level control reads the actual binding and the
    // person's current choice together rather than applying the landing's old snapshot.
    pub(super) async fn reconcile_reviewed(&self, session_id: SessionId) {
        if let Err(error) = self.deps.level_moves.reconcile_reviewed(session_id).await {
            tracing::warn!(
                %session_id,
                error = &*error as &(dyn Error + 'static),
                "could not apply the session's permission level after an account move"
            );
        }
    }

    // Waits for a conversation's first request on `to`: one the provider refused for the new
    // account's login was handed the previous account back, which one `changeFailed` records. A
    // hand-back that could not be made leaves the session on `to`, whose login is gone, so it is
    // the same failure to the person, and its cause is logged.
    pub(super) fn watch_first_request(
        self: &Arc<Self>,
        lead: Landing,
        to: ProviderAccountId,
        actor: DeviceId,
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    ) -> tokio::task::JoinHandle<()> {
        let switch = Arc::clone(self);
        tokio::spawn(async move {
            match first_request.await {
                Ok(FirstRequestAfterMove::Ran | FirstRequestAfterMove::Unobserved) => return,
                Ok(FirstRequestAfterMove::HandedBack) => {
                    if lead.target.independent_agent.is_none() {
                        switch.reconcile_reviewed(lead.target.session_id).await;
                    }
                }
                Err(error) => tracing::warn!(
                    session_id = %lead.target.session_id,
                    error = &error as &(dyn Error + 'static),
                    "a refused login after an account switch could not be handed back"
                ),
            }
            switch
                .record_failed_with(
                    &lead,
                    &to,
                    &actor,
                    AgentBindingSwitchAccountState::ReauthRequired,
                )
                .await;
        })
    }

    async fn record_failed(
        &self,
        lead: &Landing,
        to: &ProviderAccountId,
        actor: &DeviceId,
        error: &DriverError,
    ) {
        tracing::warn!(
            session_id = %lead.target.session_id,
            error = error as &(dyn Error + 'static),
            "a session was not moved onto the account made current"
        );
        self.record_failed_with(lead, to, actor, account_state_of(error))
            .await;
    }

    async fn record_failed_with(
        &self,
        lead: &Landing,
        to: &ProviderAccountId,
        actor: &DeviceId,
        account_state: AgentBindingSwitchAccountState,
    ) {
        let session_id = lead.target.session_id;
        if let Err(error) = self
            .append_settlement(
                session_id,
                &SessionEvent::AgentProviderBindingChangeFailed(
                    AgentProviderBindingChangeFailedPayload {
                        switch_id: lead.switch_id.clone(),
                        reason: AgentBindingSwitchFailureReason::AccountUnavailable,
                        account_state: Some(account_state),
                        session_id,
                        agent_id: lead.lead.agent_id,
                        actor: actor.clone(),
                        from: lead.lead.binding.clone(),
                        // An account move sets only the account.
                        attempted: AgentBindingSwitchTarget {
                            provider_name: None,
                            model_id: None,
                            provider_account_id: Some(to.clone()),
                            effort: None,
                            output_speed: None,
                            options: None,
                            larger_window: None,
                        },
                    },
                ),
                SessionEventLinkage::default(),
            )
            .await
        {
            tracing::warn!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "an account move's failure was not appended"
            );
        }
    }

    async fn append_settlement(
        &self,
        session_id: SessionId,
        event: &SessionEvent,
        linkage: SessionEventLinkage,
    ) -> Result<(), SessionEventEmitError> {
        let draft = SessionEventDraft::of_session(session_id, event)?;
        self.deps.appender.append(draft, linkage).await?;
        Ok(())
    }
}

// A move reported by the driver may give only the landing account.
fn binding_changed(
    landing: &Landing,
    previous_landed_provider_account_id: Option<ProviderAccountId>,
    to: &ProviderAccountId,
    actor: &DeviceId,
) -> SessionEvent {
    let from = landing.lead.binding.clone();
    SessionEvent::AgentProviderBindingChanged(AgentProviderBindingChangedPayload {
        scratch_lead: None,
        inherited_from_parent: None,
        switch_id: landing.switch_id.clone(),
        source: AgentBindingChangeSource::CurrentAccount,
        declared_losses: Vec::new(),
        continuity: AgentBindingContinuity::InPlace,
        session_id: landing.target.session_id,
        agent_id: landing.lead.agent_id,
        actor: actor.clone(),
        // The agent still follows the current account: only where it landed moved.
        to: from.clone(),
        from,
        landed_provider_account_id: to.clone(),
        previous_landed_provider_account_id,
        hand_over_brief_bytes: None,
    })
}
