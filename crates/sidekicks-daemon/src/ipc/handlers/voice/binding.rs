//! A microphone gesture belongs to the selected lead, its original sign-in and the native
//! conversation that was active at admission. A retry cannot acquire a different payer.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountNotification;
use sidekicks_contracts::provider::driver::capabilities::ProviderLeg;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::voice::{
    VoiceAccountNotEntitledDetails, VoiceAccountNotEntitledReason, VoiceBinding, VoiceKind,
    VoiceListTarget,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::account::sign_in::InFlightGuard;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::binding_switch::target_binding;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::registry::provider_leg_unsupported;
use sidekicks_provider::voice::VoiceCallLeg;
use sidekicks_provider::voice::state::VoiceWork;
use sidekicks_session::agents::projection::read_agent_row;
use sidekicks_session::idle_sleep::SleepHold;
use sidekicks_session::run::stored_leg::{LeadBinding, read_lead_binding_on};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::MutexGuard;
use tokio::sync::broadcast::error::RecvError;

use super::{VoiceMethods, internal, operation_ended};
use crate::ipc::handlers::driver::DriverMethodReadError;

/// The live session and the revision the gesture started on.
pub(super) struct Selection {
    /// The verified driver.
    pub(super) driver: Arc<dyn ProviderDriver>,
    /// The exact native conversation. Dictation also works before the first turn.
    pub(super) conversation: Option<String>,
    payer: RegisteredAccount,
    sequence: i64,
}

/// The same admissions as a session start. Only the sleep hold and withdrawal listener
/// move to the operation. Account changes can proceed once the start settles.
pub(super) struct Admission<'a> {
    /// Healthy selection verified after all lock waits.
    pub(super) selection: Selection,
    /// The machine's microphone and operation owners.
    pub(super) work: MutexGuard<'a, VoiceWork>,
    /// Keep the session awake until the operation's terminal result.
    pub(super) sleep: SleepHold,
    /// An observed login change ends this operation even in a background session.
    pub(super) withdrawn: BoxFuture<'static, ()>,
    _transition: KeyHold<'a, SessionId>,
    _provider: KeyReadHold<'a, ProviderId>,
    _credential: Arc<InFlightGuard>,
}

fn active_lead(
    snapshot: &rusqlite::Connection,
    session: &SessionId,
    bound: i64,
) -> rusqlite::Result<Option<LeadBinding>> {
    if matches!(
        read_session_state(snapshot, session)?,
        None | Some(SessionState::Closed | SessionState::PurgeRequested)
    ) {
        return Ok(None);
    }
    read_lead_binding_on(snapshot, session, bound, None, true)
}

struct SpeakingVoice {
    payer: RegisteredAccount,
    conversation: Option<(SessionId, String)>,
}

impl VoiceMethods {
    /// A session address never falls back to an account-wide connection. Recheck the
    /// stored conversation and sign-in after the driver's bounded read.
    pub(super) async fn speaking_voice(
        &self,
        provider: &ProviderId,
        target: &VoiceListTarget,
        leg: &dyn VoiceCallLeg,
    ) -> Result<Option<NonEmptyText>, HandlerError> {
        let Some(before) = self.speaking_target(provider, target).await? else {
            return Ok(None);
        };
        let name = leg
            .speaking_voice(before.payer.account_id.clone(), before.conversation.clone())
            .await;
        if name.is_some()
            && self
                .speaking_target(provider, target)
                .await?
                .is_some_and(|after| {
                    before.payer.same_payer_as(&after.payer)
                        && before.conversation == after.conversation
                })
        {
            return Ok(name);
        }
        Ok(None)
    }

    async fn speaking_target(
        &self,
        provider: &ProviderId,
        target: &VoiceListTarget,
    ) -> Result<Option<SpeakingVoice>, HandlerError> {
        let provider = provider.clone();
        let target = target.clone();
        let damage = Arc::clone(&self.sources.read_damaged_from_sequence);
        Ok(self
            .sources
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let snapshot = reader.unchecked_transaction()?;
                    let (id, conversation) = match target {
                        VoiceListTarget::Account(id) => (id, None),
                        VoiceListTarget::Session(session) => {
                            let bound = session_read_bound(&*damage, &session, None);
                            let Some(lead) = active_lead(&snapshot, &session, bound)? else {
                                return Ok(None);
                            };
                            if lead.lead.binding.provider_name != provider {
                                return Ok(None);
                            }
                            let Some(account) = lead.payer().cloned() else {
                                return Ok(None);
                            };
                            let Some(thread) = lead.binding.and_then(|leg| leg.resume_handle)
                            else {
                                return Ok(None);
                            };
                            (account, Some((session, thread)))
                        }
                    };
                    Ok(query_registered_account(&snapshot, &id)?
                        .filter(|payer| {
                            payer.provider == provider
                                && (conversation.is_some() || payer.is_default)
                        })
                        .map(|payer| SpeakingVoice {
                            payer,
                            conversation,
                        }))
                },
            )
            .await?)
    }

    /// Reconcile the payment and conversation in one snapshot. A switch in flight can
    /// leave the actual payer different from the provider's new default.
    pub(super) async fn selected(
        &self,
        session: SessionId,
        kind: VoiceKind,
        expected: Option<&VoiceBinding>,
    ) -> Result<Selection, HandlerError> {
        let bound = session_read_bound(&*self.sources.read_damaged_from_sequence, &session, None);
        let (lead, account, moving) = self
            .sources
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let snapshot = reader.unchecked_transaction()?;
                    let lead = active_lead(&snapshot, &session, bound)?
                        .ok_or_else(|| session_not_found(&session))?;
                    let binding = &lead.lead.binding;
                    let row = read_agent_row(&snapshot, &lead.lead.agent_id)?
                        .ok_or_else(|| session_not_found(&session))?;
                    let moving = row.pending_switch.is_some_and(|pending| {
                        let to = target_binding(binding, &pending.switch.pending_axes, None);
                        to.provider_name != binding.provider_name
                            || to.provider_account_id != binding.provider_account_id
                    });
                    let payer = match &binding.provider_account_id {
                        Some(id) => CurrentProviderAccount::Current(id.clone()),
                        None => select_current_account(&snapshot, &binding.provider_name)?,
                    };
                    let account = match payer.into_required() {
                        Ok(id) => Ok(query_registered_account(&snapshot, &id)?),
                        Err(error) => Err(error),
                    };
                    Ok((lead, account, moving))
                },
            )
            .await?;
        let account = account?.ok_or_else(operation_ended)?;
        let provider = lead.lead.binding.provider_name;
        if moving
            || account.provider != provider
            || expected.is_some_and(|original| {
                original.provider != provider
                    || original.account_id != account.account_id
                    || original.credential_generation != account.credential_generation
                    || original.pinned != lead.lead.binding.provider_account_id.is_some()
            })
            || lead
                .binding
                .as_ref()
                .is_some_and(|leg| leg.spawn_config.provider_account_id != account.account_id)
        {
            return Err(operation_ended());
        }
        let driver = self.sources.providers.lookup(&provider)?;
        let offered = self
            .sources
            .providers
            .descriptor(&provider)?
            .voice_kinds
            .contains(&kind);
        match kind {
            VoiceKind::Dictation => {
                let leg = driver
                    .dictation()
                    .filter(|_| offered)
                    .ok_or_else(|| provider_leg_unsupported(&provider, ProviderLeg::Dictation))?;
                if !leg.entitled(account.account_id.clone()).await? {
                    return Err(DomainError::new(
                        "This account does not offer dictation.",
                        RefusalCode::VoiceAccountNotEntitled,
                    )
                    .with_detail(VoiceAccountNotEntitledDetails {
                        reason: VoiceAccountNotEntitledReason::SignInKindNotEntitled,
                        provider,
                    })
                    .into());
                }
            }
            VoiceKind::Call => {
                if !offered || driver.voice_call().is_none() {
                    return Err(provider_leg_unsupported(&provider, ProviderLeg::VoiceCall).into());
                }
            }
        }
        Ok(Selection {
            driver,
            payer: account,
            sequence: lead.sequence,
            conversation: lead.binding.and_then(|binding| binding.resume_handle),
        })
    }

    /// Wake outside transition locks, then serialize with account changes, closing and other
    /// voice work. Refuse stale gestures before they can replace the previous owner.
    pub(super) async fn admit(
        &self,
        session: SessionId,
        kind: VoiceKind,
        expected: &VoiceBinding,
        context: &HandlerContext,
    ) -> Result<Admission<'_>, HandlerError> {
        self.require_on(session, kind)?;
        let prepare = async {
            let selected = self.selected(session, kind, Some(expected)).await?;
            let sleep = self.sleep.hold(session).await.map_err(internal)?;
            let credential = self
                .starts
                .hold_account_free(expected.account_id.clone())
                .await?
                .ok_or(HandlerError::Canceled)?;
            let provider = self
                .starts
                .provider_locks()
                .read(expected.provider.clone())
                .await;
            let transition = self.transitions.acquire(session).await;
            let work = self.activity.lifecycle.lock().await;
            Ok::<_, HandlerError>((selected, sleep, credential, provider, transition, work))
        };
        let (original, sleep, credential, provider, transition, mut work) = context
            .cancellation
            .run_until_cancelled(prepare)
            .await
            .ok_or(HandlerError::Canceled)??;
        self.require_on(session, kind)?;
        let withdrawn = self.withdrawal(original.payer.clone(), expected.pinned);
        let current = self.selected(session, kind, Some(expected)).await?;
        if !original.payer.same_payer_as(&current.payer)
            || original.sequence != current.sequence
            || original.conversation != current.conversation
            || !Arc::ptr_eq(&original.driver, &current.driver)
        {
            return Err(operation_ended());
        }
        if context.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        if kind == VoiceKind::Call && current.conversation.is_none() {
            return Err(DomainError::new(
                "Open a conversation before starting a call.",
                RefusalCode::ProviderUnavailable,
            )
            .into());
        }
        work.finish(&self.activity).await?;
        if context.cancellation.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        Ok(Admission {
            selection: current,
            work,
            sleep,
            withdrawn,
            _credential: credential,
            _provider: provider,
            _transition: transition,
        })
    }

    // Subscribe before the final account snapshot. A missing notification or opaque
    // resync rereads this one account instead of guessing which sign-in changed.
    fn withdrawal(&self, payer: RegisteredAccount, pinned: bool) -> BoxFuture<'static, ()> {
        let mut updates = self.updates.subscribe();
        let pool = Arc::clone(&self.sources.pool);
        async move {
            loop {
                match updates.recv().await {
                    Err(RecvError::Closed) => return,
                    Err(RecvError::Lagged(_)) => {}
                    Ok(update) => match update.into_notification() {
                        Some(ProviderAccountNotification::AccountChanged { account })
                            if account.account_id() == &payer.account_id => {}
                        Some(ProviderAccountNotification::AccountRemoved { account_id })
                            if account_id == payer.account_id =>
                        {
                            return;
                        }
                        Some(_) => continue,
                        None => {}
                    },
                }
                let id = payer.account_id.clone();
                let selected = pool
                    .read(
                        ReadLength::Short,
                        move |reader| -> Result<_, DriverMethodReadError> {
                            Ok(query_registered_account(reader, &id)?)
                        },
                    )
                    .await;
                if !matches!(selected, Ok(Some(account)) if payer.same_payer_as(&account) &&
                    (pinned || account.is_default))
                {
                    return;
                }
            }
        }
        .boxed()
    }
}
