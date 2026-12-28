//! The account switch as a session's start reaches it: a start waits while a sign-in or a home
//! reset holds the account it starts on, as a switch's move does, and a resume that failed on an
//! account since removed has the switch follow its provider's current account once more.

use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::account::sign_in::InFlightGuard;
use sidekicks_provider::driver::contract::account::MoveTarget;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::keyed_lock::read_write::{KeyReadHold, KeyedReadWriteLock};
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::ProviderSessions;
use super::errors::ProviderSessionError;

/// What a session's start asks of the account switch.
pub trait SessionAccountStarts: Send + Sync {
    /// A capacity check for an unpinned opening. Run before taking any transition or
    /// account hold and resolve the payer again after any change.
    fn check_capacity(
        &self,
        session: SessionId,
        binding: &AgentProviderBinding,
    ) -> Option<BoxFuture<'static, ()>>;

    /// The switch takes the exclusive hold from its read of the leads through driver acceptance.
    fn provider_locks(&self) -> &KeyedReadWriteLock<ProviderId>;

    /// Defer new account moves for the destination until the lead's brief settles.
    fn watch_hand_over(
        &self,
        session: SessionId,
        destination: &SessionLead,
    ) -> Option<HandOverFollow>;

    /// Observe a named handoff through the driver's landing or its replacement.
    fn pending_move(
        &self,
        target: MoveTarget,
        provider: &ProviderId,
    ) -> Option<tokio::sync::watch::Receiver<()>>;

    /// Waits until no sign-in or home reset holds `provider_account_id`, a switch's hold on it
    /// shared, and answers a hold that keeps them off the account until it is dropped; `None`
    /// once the switch has stopped. A sign-in with an unconfirmed writer refuses the start.
    fn hold_account_free(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<Arc<InFlightGuard>>, DomainError>>;

    /// Has `provider`'s current account followed once more, on a task of its own, where
    /// `provider_account_id`, the account a resume failed on, is no longer registered; a follow
    /// asked while one is under way for the provider is the same follow.
    fn follow_if_account_gone(&self, provider: ProviderId, provider_account_id: ProviderAccountId);
}

/// Release the destination on settlement, withdrawal or cancellation without
/// retaining a provider lock across the brief's delivery.
#[must_use]
pub struct HandOverFollow(Box<dyn Fn() + Send + Sync>);

impl HandOverFollow {
    /// Pair an enrollment with its release on every exit.
    pub fn new(release: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Box::new(release))
    }
}

impl Drop for HandOverFollow {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// A switch to a different account can change the stored leg even while this account is held.
pub(crate) struct StartAccountHold<'lock> {
    provider: ProviderId,
    account: ProviderAccountId,
    _guards: Option<(Arc<InFlightGuard>, KeyReadHold<'lock, ProviderId>)>,
}

impl StartAccountHold<'_> {
    /// Whether the requested pair still matches the provider and account held for opening.
    pub(crate) fn covers(&self, provider: &ProviderId, account: &ProviderAccountId) -> bool {
        &self.provider == provider && &self.account == account
    }
}

impl ProviderSessions {
    /// No provider work or lock on a pin or when automatic switching is off.
    pub(crate) fn check_capacity(
        &self,
        session: SessionId,
        binding: &AgentProviderBinding,
    ) -> Option<BoxFuture<'static, ()>> {
        if binding.provider_account_id.is_some() || self.deps.stop.is_cancelled() {
            return None;
        }
        self.account_starts.port()?.check_capacity(session, binding)
    }

    /// Before a conversation exists, use its explicit pin or the current account.
    /// Fails on a read error or a missing default.
    pub(super) async fn first_account(
        &self,
        lead: &SessionLead,
    ) -> Result<ProviderAccountId, ProviderSessionError> {
        if let Some(pin) = &lead.binding.provider_account_id {
            return Ok(pin.clone());
        }
        let provider = lead.binding.provider_name.clone();
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(
                    select_current_account(reader, &provider)?.into_required()?,
                )
            })
            .await
    }

    /// The caller holds the lead's switch lock until the delivery settles.
    pub fn watch_hand_over(
        &self,
        session: SessionId,
        destination: &SessionLead,
    ) -> Option<HandOverFollow> {
        if destination.binding.provider_account_id.is_some() {
            return None;
        }
        self.account_starts
            .port()?
            .watch_hand_over(session, destination)
    }

    /// An unsent opening may wait for its own handoff. Release every lock first,
    /// then read the effective binding again. Never wait when servicing a live turn.
    pub fn pending_move(
        &self,
        target: MoveTarget,
        provider: &ProviderId,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        self.account_starts.port()?.pending_move(target, provider)
    }

    /// Wait only for this conversation, with no locks needed by the landing.
    /// Fails if the session is unavailable or the daemon stops.
    pub(crate) async fn wait_for_landing(
        &self,
        target: MoveTarget,
        provider: &ProviderId,
    ) -> Result<(), ProviderSessionError> {
        while let Some(mut pending) = self.pending_move(target, provider) {
            // A remote or still-frozen session cannot start here. Its deferred
            // move may never come back to this machine.
            self.refuse_ended(target.session_id).await?;
            tokio::select! {
                _ = pending.changed() => {}
                () = self.deps.stop.cancelled() => {
                    return Err(ProviderSessionError::daemon_stopping(target.session_id));
                }
            }
        }
        Ok(())
    }

    /// A cold lead can become writable before the switch takes its deferred
    /// move. Return no hold after a wait so the caller rereads the actual payer.
    /// Live turns and an uncommitted brief may be needed to finish the move.
    /// Fails if the session ends, the credentials are unavailable or shutdown starts.
    pub(super) async fn hold_lead_start(
        &self,
        session_id: SessionId,
        lead: &SessionLead,
        account: ProviderAccountId,
        resuming: bool,
    ) -> Result<Option<StartAccountHold<'_>>, ProviderSessionError> {
        let provider = &lead.binding.provider_name;
        let pending = || {
            resuming
                && lead.binding.provider_account_id.is_none()
                && self.cold_lead_moving(session_id, provider)
        };
        if !pending() {
            let hold = self
                .hold_start_account_free(session_id, provider.clone(), account)
                .await?;
            // The provider reader now excludes registration of another move.
            if !pending() {
                return Ok(Some(hold));
            }
        }
        self.wait_for_landing(session_id.into(), provider).await?;
        Ok(None)
    }

    /// A live turn uses the driver's boundary and can itself owe an answer.
    pub(crate) fn cold_lead_moving(&self, session_id: SessionId, provider: &ProviderId) -> bool {
        !self.is_opened(session_id) && self.pending_move(session_id.into(), provider).is_some()
    }

    /// Fail if the process closed or belongs to a different provider.
    pub(super) fn require_turn_provider(
        &self,
        hold: &KeyHold<'_, SessionId>,
        expected: Option<&ProviderId>,
    ) -> Result<ProviderId, ProviderSessionError> {
        let session_id = *hold.key();
        self.opened_provider(session_id)
            .filter(|open| expected.is_none_or(|id| open == id))
            .ok_or(ProviderSessionError::NotOpen { session_id })
    }

    /// A canceled capture can return an idle process before its account move lands.
    /// Serialize the final binding read with a choice still publishing its moves.
    /// Release both holds before waiting so the move can take the same locks.
    /// Fails on an unavailable conversation or daemon shutdown.
    pub(super) async fn hold_idle_turn(
        &self,
        session_id: SessionId,
        expected: Option<&ProviderId>,
    ) -> Result<(KeyHold<'_, SessionId>, Option<KeyReadHold<'_, ProviderId>>), ProviderSessionError>
    {
        loop {
            let hold = self.hold_start(session_id).await?;
            let Some(starts) = self.account_starts.port() else {
                return Ok((hold, None));
            };
            let provider = self.require_turn_provider(&hold, expected)?;
            let reader = starts.provider_locks().try_read(provider.clone());
            if reader.is_some() && self.pending_move(session_id.into(), &provider).is_none() {
                return Ok((hold, reader));
            }
            // An explicit pin never owes a move, even while a switch for
            // other conversations holds the provider writer.
            let (lead, _) = self
                .read_resume_source(session_id, Some(provider.clone()))
                .await?
                .ok_or(ProviderSessionError::NoConversation { session_id })?;
            if lead.binding.provider_account_id.is_some() {
                return Ok((hold, None));
            }
            drop(hold);
            if reader.is_some() {
                drop(reader);
                self.wait_for_landing(session_id.into(), &provider).await?;
            } else {
                drop(self.read_start_provider(session_id, provider).await?);
            }
        }
    }

    /// Waits for the session to finish moving or closing, unless shutdown cancels the start.
    pub(super) async fn hold_start(
        &self,
        session_id: SessionId,
    ) -> Result<KeyHold<'_, SessionId>, ProviderSessionError> {
        let hold = tokio::select! {
            held = async {
                let hold = self.deps.transition_lock.acquire(session_id).await;
                // The close can already be stored while its listener still sees an open process.
                self.refuse_ended(session_id).await?;
                Ok::<_, ProviderSessionError>(hold)
            } => held?,
            () = self.deps.stop.cancelled() => {
                return Err(ProviderSessionError::daemon_stopping(session_id));
            }
        };
        self.refuse_stopping(session_id)?;
        Ok(hold)
    }

    /// Wait for a sign-in before taking any queue, switch or transition lock.
    pub(crate) async fn hold_start_credentials(
        &self,
        session_id: SessionId,
        account: ProviderAccountId,
    ) -> Result<Option<Arc<InFlightGuard>>, ProviderSessionError> {
        self.refuse_stopping(session_id)?;
        let Some(starts) = self.account_starts.port() else {
            return Ok(None);
        };
        let guard = tokio::select! {
            guard = starts.hold_account_free(account) => guard?,
            () = self.deps.stop.cancelled() => None,
        };
        self.refuse_stopping(session_id)?;
        Ok(Some(guard.ok_or_else(|| {
            ProviderSessionError::daemon_stopping(session_id)
        })?))
    }

    /// A command already holding the queue must let a waiting switch go first.
    pub(crate) fn try_hold_start_provider(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> Result<KeyReadHold<'_, ProviderId>, ProviderSessionError> {
        self.account_starts
            .require_port()?
            .provider_locks()
            .try_read(provider)
            .ok_or_else(|| DriverError::SessionTurnInFlight { session_id }.into())
    }

    /// After an unsent start lost a try-lock under the queue, wait outside all
    /// holds. Neither lock may wait on the other. Fails on shutdown or session close.
    pub(crate) async fn wait_for_existing_start(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> Result<(), ProviderSessionError> {
        drop(self.read_start_provider(session_id, provider).await?);
        drop(self.hold_start(session_id).await?);
        Ok(())
    }

    /// Keep sign-ins and switches off the target account until the start finishes.
    pub(crate) async fn hold_start_account_free(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        account: ProviderAccountId,
    ) -> Result<StartAccountHold<'_>, ProviderSessionError> {
        let credentials = self
            .hold_start_credentials(session_id, account.clone())
            .await?;
        self.hold_start_provider(session_id, provider, account, credentials)
            .await
    }

    /// Finish a start that already holds the credentials it used to check its catalog.
    /// The caller rechecks the selection after obtaining the provider lock.
    pub(crate) async fn hold_start_provider(
        &self,
        session_id: SessionId,
        provider: ProviderId,
        account: ProviderAccountId,
        credentials: Option<Arc<InFlightGuard>>,
    ) -> Result<StartAccountHold<'_>, ProviderSessionError> {
        let guards = if let Some(guard) = credentials {
            let read = self
                .read_start_provider(session_id, provider.clone())
                .await?;
            Some((guard, read))
        } else {
            None
        };
        self.refuse_stopping(session_id)?;
        Ok(StartAccountHold {
            provider,
            account,
            _guards: guards,
        })
    }

    async fn read_start_provider(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> Result<KeyReadHold<'_, ProviderId>, ProviderSessionError> {
        let locks = self.account_starts.require_port()?.provider_locks();
        tokio::select! {
            read = locks.read(provider) => Ok(read),
            () = self.deps.stop.cancelled() => {
                Err(ProviderSessionError::daemon_stopping(session_id))
            }
        }
    }

    // Has the switch follow the current account of `leg`'s provider where the account `leg`
    // stands on is gone, once a resume on it failed.
    pub(super) fn follow_if_leg_account_gone(&self, leg: &RuntimeBinding) {
        if let Some(starts) = self.account_starts.port() {
            starts.follow_if_account_gone(
                leg.provider_name.clone(),
                leg.spawn_config.provider_account_id.clone(),
            );
        }
    }
}
