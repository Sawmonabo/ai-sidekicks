//! A live quota failure can authorize one fresh, app-authored opening. The wait lives only in
//! this daemon. The event log and the queue alone can never recreate that authority.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::driver::usage_limit::ProviderUsageLimitSignal;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::summary::LeadTurnRetry;
use sidekicks_contracts::run::queue::{MessageContent, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::QuotaContinuation;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::account::resolver::{
    active_credential_guard, credential_guard, current_account_guard,
};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::run::posture::opening::OpeningPermit;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::queue_store::quota::quota_wait_guard;
use sidekicks_session::queue_store::{
    QueueItemReader, QueueMessageBody, RecordedQueueItemState, current_failed_lead_statement,
};
use sidekicks_session::run::agent::{SessionLead, lead_binding_guard};
use sidekicks_session::run::read::read_run_provider;
use sidekicks_session::run::stored_leg::{
    BindingMatch, LeadBinding, read_lead_binding_on, selected_binding_guard,
};
use sidekicks_std::keyed_wait::KeyedWaits;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{WriteStatement, run_statement};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::RunQueue;
use super::receipts::SendKey;
use crate::error::QueueError;
use crate::send::{QueueSendItem, QueueSendMessage, SendDestination, SendTarget};

/// The account service owns both consent and capacity for this specific interruption.
pub trait QuotaPolicy: Send + Sync {
    /// The provider's refusal, including the login and any reset boundary.
    fn signal(&self) -> &ProviderUsageLimitSignal;

    /// True while the original opt-in is still in effect.
    fn enabled(&self, provider: &ProviderId) -> bool;

    /// The authenticated payer with confirmed capacity, if one is ready for this model.
    fn ready<'a>(
        &'a self,
        model: &'a str,
    ) -> BoxFuture<'a, Option<(ProviderAccountId, CredentialGeneration)>>;
}

/// Follow the one committed limit and changes that can make it ready or obsolete.
pub struct QuotaFailure {
    /// The session whose run failed.
    pub session: SessionId,
    /// The failed run and its terminal version.
    pub turn: LeadTurnRetry,
    /// The failure's committed sequence.
    pub sequence: i64,
    /// Account service for this interruption.
    pub policy: Arc<dyn QuotaPolicy>,
    /// Updates to capacity and account movement.
    pub capacity: watch::Receiver<()>,
    /// Machine settings changes, including a disabled opt-in.
    pub settings: watch::Receiver<MachineSettings>,
    /// Committed session changes such as a new message, an archive or a Stop.
    pub activity: watch::Receiver<u64>,
    /// Canceled by shutdown or a request to withdraw this wait.
    pub cancel: CancellationToken,
}

struct Wait {
    notice: QuotaContinuation,
    cancel: CancellationToken,
    authority: AppendCancellation,
    policy: Arc<dyn QuotaPolicy>,
    destination: Option<(ProviderAccountId, CredentialGeneration)>,
    permit: Option<OpeningPermit>,
    lead: SessionLead,
    guard: WriteStatement,
}

/// Only a live wait can be canceled or dispatched. Removal spends it exactly once.
#[derive(Default)]
pub(crate) struct QuotaWaits {
    by_session: Mutex<HashMap<SessionId, Wait>>,
    changes: KeyedWaits<SessionId, ()>,
}

impl QuotaWaits {
    // Revoke before acknowledging a cancellation. A native write that accepted any
    // bytes has priority and cannot be taken back as a pending message.
    fn revoke(&self, session: SessionId, item: Option<QueueItemId>) -> Option<QueueItemId> {
        let mut pending = lock(&self.by_session);
        let wait = pending.get(&session)?;
        if item.is_some_and(|item| item != wait.notice.queue_item_id) {
            return None;
        }
        let wait = pending.remove(&session)?;
        let withdrawn = wait.permit.as_ref().is_none_or(OpeningPermit::withdraw);
        wait.cancel.cancel();
        drop(pending);
        self.changes.settle_all(&session, ());
        withdrawn.then_some(wait.notice.queue_item_id)
    }

    /// Resolve only the live intent announced to this queue client.
    pub(super) fn session_for(&self, item: QueueItemId) -> Option<SessionId> {
        lock(&self.by_session)
            .iter()
            .find_map(|(session, wait)| (wait.notice.queue_item_id == item).then_some(*session))
    }

    /// No wait outlives the queue.
    pub(crate) fn close(&self) {
        for (_, wait) in lock(&self.by_session).drain() {
            wait.cancel.cancel();
        }
    }

    /// The original opening is the only one entitled to spend a pending wait.
    pub(crate) fn pending(&self, session: SessionId, item: QueueItemId) -> bool {
        lock(&self.by_session)
            .get(&session)
            .is_some_and(|wait| wait.notice.queue_item_id == item && !wait.authority.is_canceled())
    }

    /// Recheck the actual binding and the interrupted chat just before provider delivery.
    /// A restart, a lost payer or a change of consent leaves no grant to claim.
    pub(crate) async fn prepare(
        &self,
        pool: &DatabaseReadPool,
        session: SessionId,
        item: QueueItemId,
        binding: &RuntimeBindingId,
        committed: &SessionLead,
    ) -> Result<OpeningPermit, QueueError> {
        let (policy, destination, guard) = {
            let pending = lock(&self.by_session);
            let wait = pending
                .get(&session)
                .filter(|wait| wait.notice.queue_item_id == item && &wait.lead == committed)
                .ok_or(QueueError::Canceled)?;
            (
                Arc::clone(&wait.policy),
                wait.destination.clone().ok_or(QueueError::Canceled)?,
                wait.guard.clone(),
            )
        };
        if policy
            .ready(committed.binding.model_id.as_str())
            .await
            .as_ref()
            != Some(&destination)
        {
            return Err(QueueError::Canceled);
        }
        let payer = destination.0.clone();
        let binding = binding.clone();
        let provider = committed.binding.provider_name.clone();
        let ready = pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let (account, generation) = destination;
                Ok::<_, QueueError>(
                    read_binding(&snapshot, &binding)?.is_some_and(|leg| {
                        leg.provider_name == provider
                            && !leg.spawn_config.is_account_pinned
                            && leg.spawn_config.provider_account_id == account
                    }) && run_statement(&snapshot, &guard)?.row_count == 1
                        && run_statement(&snapshot, &current_account_guard(&account, &provider))?
                            .row_count
                            == 1
                        && run_statement(&snapshot, &credential_guard(&account, generation, true))?
                            .row_count
                            == 1,
                )
            })
            .await?;
        let mut pending = lock(&self.by_session);
        let wait = pending
            .get_mut(&session)
            .filter(|wait| {
                ready
                    && wait.notice.queue_item_id == item
                    && wait.permit.is_none()
                    && !wait.authority.is_canceled()
            })
            .ok_or(QueueError::Canceled)?;
        let authority = wait.authority.clone();
        let permit =
            OpeningPermit::new(payer, move || !authority.is_canceled(), wait.cancel.clone());
        wait.permit = Some(permit.clone());
        Ok(permit)
    }
}

impl RunQueue {
    /// Cancel an intent or a durable opening still waiting behind an admission gate.
    /// An opening already reserved by the engine settles alongside its start.
    pub(super) async fn cancel_quota(
        &self,
        session: SessionId,
        item: Option<QueueItemId>,
    ) -> Result<bool, QueueError> {
        let Some(item) = self.admission.quota.revoke(session, item) else {
            return Ok(false);
        };
        let hold = self.session_lock.hold_checked(session).await?;
        if let Some(queued) = crate::read::item::<QueueError>(&self.pool, item).await?
            && queued.state == RecordedQueueItemState::Queued
            && queued.body.is_quota_continuation()
            && !self.delivery.is_opening(&queued)
        {
            self.settle_canceled(&hold, queued).await?;
        }
        Ok(true)
    }

    /// Follow this session's waiting status, subscribing before reading the initial value.
    pub fn quota_changes(&self, session: SessionId) -> BoxStream<'static, ()> {
        self.admission.quota.changes.follow(session)
    }

    /// The current cancellable intent, absent after dispatch or cancellation.
    pub fn pending_quota(&self, session: SessionId) -> Option<QuotaContinuation> {
        lock(&self.admission.quota.by_session)
            .get(&session)
            .map(|wait| wait.notice.clone())
    }

    /// Start one tracked wait from a committed failure. No work runs on the event pump.
    pub fn wait_for_quota(self: &Arc<Self>, mut failure: QuotaFailure) {
        let queue = Arc::clone(self);
        self.continues.spawn(async move {
            let session = failure.session;
            let item = QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is an id");
            let result = queue.continue_chat(&mut failure, item).await;
            let cleanup = queue.cancel_quota(session, Some(item)).await;
            let result = result.and(cleanup);
            if let Err(error) = result && !error.is_canceled() {
                tracing::warn!(%session, error = &RedactedError::new(&error) as &(dyn Error + 'static),
                    "could not continue a chat after its usage limit");
            }
        });
    }

    async fn continue_chat(
        &self,
        failure: &mut QuotaFailure,
        item: QueueItemId,
    ) -> Result<(), QueueError> {
        let session = failure.session;
        let turn = failure.turn;
        let signal = failure.policy.signal();
        let login =
            active_credential_guard(&signal.provider_account_id, signal.credential_generation);
        let guard = quota_wait_guard(session, turn.run_id, failure.sequence, item);
        let Some(source) = self.quota_source(session, turn, &guard, &login).await? else {
            return Ok(());
        };
        let provider = source.lead.binding.provider_name.clone();
        let model = source.lead.binding.model_id.clone();
        let policy = Arc::clone(&failure.policy);
        let authority = AppendCancellation::while_current(failure.cancel.clone(), move || {
            policy.enabled(&provider)
        });
        let waits = &self.admission.quota;
        {
            let mut pending = lock(&waits.by_session);
            if self.continues.is_closed()
                || authority.is_canceled()
                || pending.contains_key(&session)
            {
                return Ok(());
            }
            pending.insert(
                session,
                Wait {
                    notice: QuotaContinuation {
                        run_id: turn.run_id,
                        queue_item_id: item,
                        resets_at: signal
                            .reset_boundary
                            .as_ref()
                            .map(|reset| reset.resets_at.clone()),
                    },
                    authority: authority.clone(),
                    cancel: failure.cancel.clone(),
                    policy: Arc::clone(&failure.policy),
                    destination: None,
                    permit: None,
                    lead: source.lead,
                    guard: guard.clone(),
                },
            );
        }
        waits.changes.settle_all(&session, ());
        loop {
            if authority.is_canceled() {
                return Ok(());
            }
            let Some(source) = self.quota_source(session, turn, &guard, &login).await? else {
                return Ok(());
            };
            if source.lead.binding.model_id != model {
                return Ok(());
            }
            if let Some(destination) = failure.policy.ready(model.as_str()).await
                && source.payer() == Some(&destination.0)
            {
                // Let cancellation poll only a reference and drop the preparation before
                // taking the session lock or attempting another capacity check.
                let prepared = {
                    let work = std::pin::pin!(self.prepare_quota(session));
                    authority.prepare(work).await
                };
                let Some(prepared) = prepared else {
                    return Ok(());
                };
                let prepared = prepared?;
                let Some(hold) = self
                    .session_lock
                    .hold_before_commit(session, &authority)
                    .await
                else {
                    return Ok(());
                };
                let hold = hold?;
                let Some(current) = self.quota_source(session, turn, &guard, &login).await? else {
                    return Ok(());
                };
                if current.lead != source.lead
                    || current.payer() != Some(&destination.0)
                    || self.delivery.is_lead_held(session)
                    || self.admission.reached_limit(session).await?.is_some()
                    || failure.policy.ready(model.as_str()).await.as_ref() != Some(&destination)
                {
                    return Ok(());
                }
                let mut guards = self.quota_guards(session, &current, &destination, guard.clone());
                guards.push(login);
                {
                    let mut pending = lock(&waits.by_session);
                    let Some(wait) = pending
                        .get_mut(&session)
                        .filter(|wait| wait.notice.queue_item_id == item)
                    else {
                        return Ok(());
                    };
                    wait.lead = current.lead;
                    wait.destination = Some(destination.clone());
                }
                let mut body = QueueMessageBody::words(quota_words(signal, &destination.0));
                body.quota = Some(turn.run_id);
                let message = QueueSendMessage {
                    item_id: item,
                    destination: SendDestination::Prepared(Box::new(prepared)),
                    run_config: self.admission.lead_run_config(session).await?,
                    body,
                    client_idempotency_key: SendKey::internal(mint_client_key()),
                };
                self.sends
                    .send(
                        &hold,
                        QueueSendItem::Message {
                            message,
                            device_id: None,
                        },
                        Some(SendTarget::Quota(turn, authority.clone(), guards)),
                    )
                    .await?;
                drop(hold);
                while !authority.is_canceled() {
                    tokio::select! {
                        () = failure.cancel.cancelled() => break,
                        result = failure.settings.changed() => if result.is_err() { break; },
                        result = failure.capacity.changed() => {
                            if result.is_err() || failure.policy.ready(model.as_str()).await
                                .as_ref() != Some(&destination)
                            {
                                break;
                            }
                        },
                        result = failure.activity.changed() => if result.is_err() { break; },
                    }
                    if !self.still_queued(item, &guard).await? {
                        break;
                    }
                }
                return Ok(());
            }
            tokio::select! {
                () = failure.cancel.cancelled() => return Ok(()),
                result = failure.settings.changed() => if result.is_err() { return Ok(()); },
                result = failure.capacity.changed() => if result.is_err() { return Ok(()); },
                result = failure.activity.changed() => if result.is_err() { return Ok(()); },
            }
        }
    }

    /// Recovery may find an item between enqueue and delivery. It has no live grant.
    pub(super) async fn withdraw_quota_openings(
        &self,
        session: SessionId,
    ) -> Result<(), QueueError> {
        let hold = self.session_lock.hold_checked(session).await?;
        let queued = self
            .pool
            .read(ReadLength::Short, move |reader| {
                let items = QueueItemReader::new(reader);
                let mut canceled = Vec::new();
                for run in items.waiting_targets(&session)? {
                    for item in items.public_waiting_for_run(&run)? {
                        if item.body.is_quota_continuation() {
                            canceled.push(item);
                        }
                    }
                }
                Ok::<_, QueueError>(canceled)
            })
            .await?;
        for item in queued {
            if !self.admission.quota.pending(session, item.id) {
                self.settle_canceled(&hold, item).await?;
            }
        }
        Ok(())
    }

    async fn still_queued(
        &self,
        item: QueueItemId,
        guard: &WriteStatement,
    ) -> Result<bool, QueueError> {
        let guard = guard.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, QueueError>(
                    QueueItemReader::new(reader)
                        .get(&item)?
                        .is_some_and(|item| matches!(item.state, RecordedQueueItemState::Queued))
                        && run_statement(reader, &guard)?.row_count == 1,
                )
            })
            .await
    }

    async fn prepare_quota(
        &self,
        session: SessionId,
    ) -> Result<crate::admission::start::WorkTarget, QueueError> {
        self.check_session_state(session).await?;
        self.lost_folders.refuse_lost_folder(session, None).await?;
        self.provider_sessions
            .require_writer(session, WriterRead::Current)
            .await?;
        Ok(self.admission.admit_new_work(session).await?.0)
    }

    async fn quota_source(
        &self,
        session: SessionId,
        turn: LeadTurnRetry,
        guard: &WriteStatement,
        login: &WriteStatement,
    ) -> Result<Option<LeadBinding>, QueueError> {
        if (self.read_damaged_from_sequence)(&session).is_some() {
            return Ok(None);
        }
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        let guard = guard.clone();
        let login = login.clone();
        self.pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let current = current_failed_lead_statement(&session, turn);
                if run_statement(&snapshot, &current)?.row_count != 1
                    || run_statement(&snapshot, &guard)?.row_count != 1
                    || run_statement(&snapshot, &login)?.row_count != 1
                {
                    return Ok::<_, QueueError>(None);
                }
                let Some(source) = read_lead_binding_on(&snapshot, &session, bound, None, true)?
                else {
                    return Ok(None);
                };
                let Some(resume) = &source.binding else {
                    return Ok(None);
                };
                if resume.run_id != turn.run_id
                    || resume.spawn_config.is_account_pinned
                    || source.lead.binding.provider_account_id.is_some()
                    || read_run_provider(&snapshot, &turn.run_id)?
                        .is_none_or(|run| run.binding_id != resume.id)
                {
                    return Ok(None);
                }
                Ok(Some(source))
            })
            .await
    }

    fn quota_guards(
        &self,
        session: SessionId,
        source: &LeadBinding,
        (account, generation): &(ProviderAccountId, CredentialGeneration),
        guard: WriteStatement,
    ) -> Vec<WriteStatement> {
        let bound = session_read_bound(&*self.read_damaged_from_sequence, &session, None);
        vec![
            guard,
            lead_binding_guard(&session, source.sequence, bound),
            selected_binding_guard(
                &session,
                &source.lead,
                bound,
                source
                    .binding
                    .as_ref()
                    .expect("a quota wait has a resumable binding"),
                BindingMatch::Destination,
            ),
            current_account_guard(account, &source.lead.binding.provider_name),
            credential_guard(account, *generation, true),
        ]
    }
}

// On the original account, ready() requires fresh provider capacity after any named reset.
fn quota_words(signal: &ProviderUsageLimitSignal, payer: &ProviderAccountId) -> MessageContent {
    let reason = if payer != &signal.provider_account_id {
        "Usage is available on the new account."
    } else if signal.reset_boundary.is_some() {
        "The usage limit has reset."
    } else {
        "Usage is available again."
    };
    MessageContent::new(format!("{reason} Please pick up where you left off."))
        .expect("a quota continuation fits a message")
}
