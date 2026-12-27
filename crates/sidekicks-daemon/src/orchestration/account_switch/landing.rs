//! Record an account move against the current lead, reconcile its access and watch for a
//! hand-back on the first request.

use std::collections::hash_map::Entry;
use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::provider_binding::{
    AgentBindingChangeSource, AgentBindingContinuity, AgentBindingSwitchAccountState,
    AgentBindingSwitchFailureReason, AgentBindingSwitchTarget,
    AgentProviderBindingChangeFailedPayload, AgentProviderBindingChangedPayload,
};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_provider::driver::contract::account::FirstRequestAfterMove;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_session::run::agent::lead_binding_guard;
use sidekicks_session::run::stored_leg::{read_lead_binding, runtime_payer_guard};
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};
use sidekicks_store::events::session::read::session_read_bound;

use super::{AccountSwitch, LandingLead};
use crate::orchestration::binding_switch::account_state_of;

impl AccountSwitch {
    // A cold lead may have moved several times while a busy peer waited. A matching payer
    // alone cannot distinguish two moves to the same account. Claim only our own move and
    // keep newer plans out through the guarded append, including its retries.
    pub(super) async fn claim_move(
        &self,
        provider: &ProviderId,
        session_id: SessionId,
        switch_number: u64,
    ) -> Option<KeyReadHold<'_, ProviderId>> {
        let hold = self.locks.read(provider.clone()).await;
        let mut held = lock(&self.held_moves);
        let Entry::Occupied(entry) = held.targets.entry(session_id) else {
            return None;
        };
        if entry.get().0 != switch_number {
            return None;
        }
        entry.remove();
        Some(hold)
    }

    // The driver has moved the conversation. A named switch still holds its provider for
    // reading, while an independent report relies on the binding and payer guards alone.
    pub(super) async fn land(
        &self,
        lead: &mut LandingLead,
        previous: Option<ProviderAccountId>,
        to: &ProviderAccountId,
        actor: &DeviceId,
    ) {
        if let Err(error) = self.record_landing(lead, previous, to, actor).await {
            tracing::warn!(
                session_id = %lead.session_id,
                error = &*error as &(dyn Error + 'static),
                "an account move's settlement was not appended"
            );
        }
    }

    // Keep the first request's result even if a newer move superseded the landing. The
    // level control and hand-back can call the driver again, so neither holds the provider.
    pub(super) async fn after_landing(
        self: &Arc<Self>,
        lead: LandingLead,
        to: ProviderAccountId,
        actor: DeviceId,
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    ) -> BoxFuture<'static, ()> {
        self.reconcile_reviewed(lead.session_id).await;
        Arc::clone(self).watch_first_request(lead, to, actor, first_request)
    }

    // A model edit can land while the provider waits for a turn or another session. Preserve
    // that edit in both binding fields. A pin, provider change or later payer supersedes us.
    async fn record_landing(
        &self,
        landing: &mut LandingLead,
        previous: Option<ProviderAccountId>,
        to: &ProviderAccountId,
        actor: &DeviceId,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let session_id = landing.session_id;
        let damaged = &*self.deps.read_damaged_from_sequence;
        let mut retries = 2;
        loop {
            let Some(current) =
                read_lead_binding(&self.deps.reads, damaged, session_id, None, false).await?
            else {
                return Ok(());
            };
            let Some(binding) = current.binding else {
                return Ok(());
            };
            if current.lead.agent_id != landing.lead.agent_id
                || current.lead.binding.provider_name != landing.lead.binding.provider_name
                || current.lead.binding.provider_account_id.is_some()
                || binding.spawn_config.provider_account_id != *to
            {
                return Ok(());
            }
            landing.lead = current.lead;
            let event = binding_changed(landing, previous.clone(), to, actor);
            // Earlier appends may be queued but not yet committed. Check both facts on the
            // writer before the event can update the agent projection or the readable log.
            let bound = session_read_bound(damaged, &session_id, None);
            let linkage = SessionEventLinkage {
                transactional_prelude: vec![
                    lead_binding_guard(&session_id, current.sequence, bound),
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
    async fn reconcile_reviewed(&self, session_id: SessionId) {
        if let Err(error) = self.deps.level_moves.reconcile_reviewed(session_id).await {
            tracing::warn!(
                %session_id,
                error = &*error as &(dyn Error + 'static),
                "could not apply the session's permission level after an account move"
            );
        }
    }

    // Waits for a moved lead's first request on `to`: one the provider refused for the new
    // account's login was handed the previous account back, which one `changeFailed` records. A
    // hand-back that could not be made leaves the session on `to`, whose login is gone, so it is
    // the same failure to the person, and its cause is logged.
    fn watch_first_request(
        self: Arc<Self>,
        lead: LandingLead,
        to: ProviderAccountId,
        actor: DeviceId,
        first_request: BoxFuture<'static, Result<FirstRequestAfterMove, DriverError>>,
    ) -> BoxFuture<'static, ()> {
        async move {
            match first_request.await {
                Ok(FirstRequestAfterMove::Ran | FirstRequestAfterMove::Unobserved) => return,
                Ok(FirstRequestAfterMove::HandedBack) => {
                    self.reconcile_reviewed(lead.session_id).await
                }
                Err(error) => tracing::warn!(
                    session_id = %lead.session_id,
                    error = &error as &(dyn Error + 'static),
                    "a refused login after an account switch could not be handed back"
                ),
            }
            self.record_failed_with(
                &lead,
                &to,
                &actor,
                AgentBindingSwitchAccountState::ReauthRequired,
            )
            .await;
        }
        .boxed()
    }

    pub(super) async fn record_failed(
        &self,
        lead: &LandingLead,
        to: &ProviderAccountId,
        actor: &DeviceId,
        error: &DriverError,
    ) {
        tracing::warn!(
            session_id = %lead.session_id,
            error = error as &(dyn Error + 'static),
            "a session was not moved onto the account made current"
        );
        self.record_failed_with(lead, to, actor, account_state_of(error))
            .await;
    }

    async fn record_failed_with(
        &self,
        lead: &LandingLead,
        to: &ProviderAccountId,
        actor: &DeviceId,
        account_state: AgentBindingSwitchAccountState,
    ) {
        let session_id = lead.session_id;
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
    landing: &LandingLead,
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
        session_id: landing.session_id,
        agent_id: landing.lead.agent_id,
        actor: actor.clone(),
        // The lead still follows the current account: only where it landed moved.
        to: from.clone(),
        from,
        landed_provider_account_id: to.clone(),
        previous_landed_provider_account_id,
        hand_over_brief_bytes: None,
    })
}
