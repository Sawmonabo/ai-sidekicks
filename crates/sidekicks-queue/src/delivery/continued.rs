//! The messages a paused run's resume delivers, never another kind of item: read and marked
//! handed under the session lock, admitted once the driver continued the run, given back when it
//! did not, and kept when the resume went out with no answer back. A kept message is read by no
//! later continue and stays handed past the run's end, until the provider shows it took it or its
//! own record says what became of it, which is final only once no live provider process still holds
//! it. After the daemon's restart, when no hand is remembered, a resumed run's record settles the
//! waiting messages the same way: one it holds admitted, and when it is unreadable every one ended
//! not delivered in the run's own write, or alone where the run is left as it is. An item an
//! undo's release reserved as the run's opening goes first; while an undo or a compaction holds the
//! session's lead the read answers held, reading nothing, and the run is owed a resume at the
//! hold's release. A paused run continued in a session no process of this daemon holds since its
//! restart has the session opened first, as its first admission would. A paused run continued
//! while the restart still holds its session's lead, a helper beneath it or the lead itself, keeps
//! its messages reserved. The lead receives only its own input. Helpers retain their messages
//! for a separate hand to the actual recipient once the provider resumes.

use std::error::Error;

use futures::future::BoxFuture;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemDeliveryFailureCause, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::attachments::{compose_message_text, resolve_message_attachments};
use sidekicks_provider::driver::message_handing::MessageHanding;
use sidekicks_provider::driver::run_control::WaitingMessage;
use sidekicks_provider::port::run_pause::{
    ContinuedMessages, ContinuedMessagesError, ContinuedRead, SessionOpening,
};
use sidekicks_session::driver_resolution::read_run_driver;
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord, RecordedQueueItemState};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_session::run::state_change::RunWriteCompanions;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use crate::delivery::bridge::requires_recipient;
use crate::delivery::run_end::{failed_delivery, not_delivered_ends};
use crate::delivery::state::{
    HandReply, HandRoute, HandedMessage, PendingReceipt, is_kept_by_process, is_native_input,
};
use crate::delivery::{DeliveryError, QueueDelivery, needs_speed_opening, reordered_of};
use crate::provider_session::held_run_continue::{HeldContinueMessages, KeptInput, KeptMessages};
use crate::read;
use crate::recorder::QueueRecordError;

// The provider sessions were dropped: the daemon is stopping, so no session opens.
#[derive(Debug, thiserror::Error)]
#[error("the daemon stopped before session {session_id} was opened")]
struct SessionsStopped {
    session_id: SessionId,
}

impl QueueDelivery {
    // The unhanded lead messages waiting for `run_id` of `session_id`, a continue that did not go
    // read again (one a resume keeps excepted), each marked handed by the continue to a provider
    // that takes messages as `handing` says, in the queue's order, the item an undo's release
    // reserved first. Under a lead hold it answers held, nothing read, the reservation left
    // for the release's own resume and the run owed a resume at the release. Called under the
    // session's queue lock, which the hold is set under.
    async fn read_continued(
        &self,
        session_id: SessionId,
        run_id: RunId,
        run_version: i64,
        handing: MessageHanding,
    ) -> Result<ContinuedRead, DeliveryError> {
        if self.is_lead_held(session_id)
            && self
                .shared
                .deps
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, DeliveryError>(
                        RunStateReader::new(reader)
                            .read_run_parentage(&run_id)?
                            .is_some_and(|run| run.parent_run_id.is_none()),
                    )
                })
                .await?
            && self.lock_state().owe_resume_after_hold(session_id, run_id)
        {
            return Ok(ContinuedRead::Held);
        }
        // Waiting here would deadlock an interrupt behind the continuing run.
        // The reservation stays until the interrupt or earlier write settles.
        {
            let mut state = self.lock_state();
            if state.interrupt_holds.contains_key(&run_id) || state.holds_followers(run_id) {
                state
                    .deferred_resumes
                    .insert(run_id, (session_id, run_version));
                return Ok(ContinuedRead::Held);
            }
        }
        // Taken before the read, which leaves a reserved item out as an opening.
        let reserved = self.shared.deps.openings.take_reserved(run_id);
        let process = self.shared.deps.processes.process_identity(&session_id);
        let route = HandRoute::Continue {
            is_kept: false,
            waits_for_hook: false,
            handing,
        };
        let (items, scoped) = {
            let (mut waiting, mut state) = self.lead_waiting_under_lock(run_id).await?;
            waiting.retain(|item| {
                item.body
                    .as_message()
                    .is_some_and(|message| message.quota.is_none())
            });
            let mut lead_waiting = reordered_of(&waiting, reserved).unwrap_or(waiting);
            // A deferred continue carries words before registration. Leave a
            // scoped message and those behind it queued for a live hand instead.
            if let Some(end) = lead_waiting.iter().position(|item| {
                needs_speed_opening(item) || (process.is_none() && requires_recipient(item))
            }) {
                lead_waiting.truncate(end);
            }
            let items = state.unhanded_of(lead_waiting, true);
            let scoped = items.iter().any(requires_recipient);
            if !scoped {
                state.mark_handed(&items, run_id, route, process);
            }
            (items, scoped)
        };
        let items = if scoped {
            let deps = &self.shared.deps;
            let driver =
                read_run_driver::<DeliveryError>(&deps.pool, &deps.providers, run_id).await?;
            let recipient = self.bridge_recipient(session_id, run_id).await;
            let mut accepted = Vec::new();
            for item in items {
                if let Err(error) = recipient.check_item(&item, driver.as_ref()).await {
                    let outcome = failed_delivery(
                        QueueItemDeliveryFailureCause::ContinueFailed,
                        Some(&error),
                    );
                    deps.recorder
                        .record_outcome(&item, outcome, &WireInstant::now())
                        .await?;
                    self.forget_hand(item.id);
                } else {
                    accepted.push(item);
                }
            }
            // The session hold and delivery chain cover the read. Recheck hands
            // after the recipient lookup before assigning a shared write key.
            let mut state = self.lock_state();
            let items = state.unhanded_of(accepted, true);
            state.mark_handed(&items, run_id, route, process);
            items
        } else {
            items
        };
        Ok(ContinuedRead::Messages(
            items
                .iter()
                .filter_map(|item| {
                    let message = item.body.as_message()?;
                    Some(WaitingMessage {
                        origin: message.provider_origin(),
                        id: item.id,
                        attachments: message.attachment_ids(),
                        skills: message.skill_picks.clone().unwrap_or_default(),
                        content: message.provider_words(),
                    })
                })
                .collect(),
        ))
    }

    // Admits the messages this resume of `run_id` read; one an earlier resume keeps waits for its
    // own settle.
    async fn admit_continued(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        let continued = {
            let mut state = self.lock_state();
            // The routing answer can precede a helper hook or a user input echo.
            for handed in state
                .hands_mut()
                .filter(|handed| handed.session_id == session_id && handed.run_id == run_id)
            {
                if let HandRoute::Continue {
                    is_kept: false,
                    waits_for_hook: true,
                    handing,
                } = handed.route
                {
                    if handed.provider_id == Some(handed.write_key) {
                        handed.receipt.get_or_insert(PendingReceipt::Unanswered);
                    }
                    handed.route = HandRoute::Driver(handing);
                }
            }
            let confirmed = state.continued_of(session_id, run_id, false);
            for &id in &confirmed {
                state.report(id, HandReply::Taken(run_id));
            }
            confirmed
        };
        for item_id in continued {
            self.record_reply(session_id, item_id).await?;
        }
        Ok(())
    }

    /// Retry owner checks and receipt writes on the session's delivery chain
    /// without asking the driver or sending any words.
    pub(crate) async fn record_replies(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        self.run_between_hands(session_id, async {
            let reported: Vec<_> = self
                .lock_state()
                .hands()
                .filter(|(_, hand)| {
                    hand.run_id == run_id
                        && hand.session_id == session_id
                        && matches!(
                            hand.receipt,
                            Some(PendingReceipt::Checking { .. } | PendingReceipt::Confirmed(_))
                        )
                })
                .map(|(id, _)| *id)
                .collect();
            for id in reported {
                self.record_reply(session_id, id).await?;
            }
            Ok(())
        })
        .await
    }

    // Settles each of `settled` that a resume or steer kept, its outcome known: one of `taken`
    // still waiting admitted into the run, the provider having taken it, every other one given
    // back to go once more under its own id, and one no longer waiting forgotten.
    async fn settle_kept_continue(
        &self,
        session_id: SessionId,
        run_id: RunId,
        settled: &[QueueItemId],
        taken: &[QueueItemId],
    ) -> Result<(), DeliveryError> {
        let mut exhausted = Vec::new();
        for &id in settled {
            let kept = self.lock_state().hand_of(&id).is_some_and(|hand| {
                hand.session_id == session_id && hand.run_id == run_id && hand.needs_record()
            });
            if kept && !taken.contains(&id) && !self.allow_delivery_retry(session_id, id).await? {
                exhausted.push(id);
            }
        }
        // Every receipt in this reply is final, even if the first write fails.
        let mut freed = None;
        let confirmed = {
            let mut state = self.lock_state();
            let mut confirmed = Vec::new();
            for &id in settled {
                let Some(hand) = state.hand_of(&id) else {
                    continue;
                };
                if hand.session_id != session_id || hand.run_id != run_id || !hand.needs_record() {
                    continue;
                }
                if taken.contains(&id) {
                    state.report(id, HandReply::Taken(run_id));
                    confirmed.push(id);
                } else if exhausted.contains(&id) {
                    state.report(
                        id,
                        HandReply::Refused(failed_delivery(
                            QueueItemDeliveryFailureCause::HandFailed,
                            None,
                        )),
                    );
                    confirmed.push(id);
                } else if matches!(hand.receipt, Some(PendingReceipt::Checking { .. })) {
                    state.report(id, HandReply::GivenBack);
                    confirmed.push(id);
                } else {
                    if hand.order.is_some() {
                        freed = Some(hand.session_id);
                    }
                    state.forget_hand(&id);
                }
            }
            confirmed
        };
        if let Some(session_id) = freed {
            self.hand_followers(session_id, run_id);
        }
        for id in confirmed {
            self.record_reply(session_id, id).await?;
        }
        Ok(())
    }

    // Ends each of `message_ids` that a resume or steer kept not delivered, the provider's
    // record of it unreadable, so the person decides whether to send it again; one no longer
    // waiting is forgotten.
    async fn fail_kept_continue(
        &self,
        session_id: SessionId,
        run_id: RunId,
        message_ids: &[QueueItemId],
    ) -> Result<(), DeliveryError> {
        let kept = {
            let mut state = self.lock_state();
            let mut kept = Vec::new();
            for &id in message_ids {
                if state.hand_of(&id).is_some_and(|hand| {
                    hand.session_id == session_id && hand.run_id == run_id && hand.needs_record()
                }) {
                    let unread = failed_delivery(
                        QueueItemDeliveryFailureCause::ProviderRecordUnreadable,
                        None,
                    );
                    state.report(id, HandReply::Refused(unread));
                    kept.push(id);
                }
            }
            kept
        };
        for item_id in kept {
            self.record_reply(session_id, item_id).await?;
        }
        Ok(())
    }

    /// Only the lead's own messages can accompany its restart. Reserve the
    /// helpers' ids without resolving their words or attachments for the lead.
    pub(crate) async fn kept_input(
        &self,
        session_id: SessionId,
        lead_run_id: RunId,
    ) -> Result<KeptInput, Box<dyn Error + Send + Sync>> {
        let mut kept = KeptInput::default();
        for (&id, hand) in self.lock_state().hands() {
            if hand.session_id == session_id && is_kept_without_process(hand) {
                kept.reservations.entry(hand.run_id).or_default().push(id);
            }
        }
        let Some(ids) = kept.reservations.remove(&lead_run_id) else {
            return Ok(kept);
        };
        let mut items = Vec::new();
        for id in ids {
            if let Some(item) = read::item::<DeliveryError>(&self.shared.deps.pool, id).await?
                && item.session_id == session_id
                && item.target_run_id == Some(lead_run_id)
                && item.goes_to_lead()
                && item.state == RecordedQueueItemState::Queued
            {
                items.push(item);
            }
        }
        items.sort_by_key(|item| item.position);
        let mut texts = Vec::new();
        for item in items {
            let Some(message) = item.body.as_message() else {
                continue;
            };
            let files = resolve_message_attachments(
                &*self.shared.deps.attachments,
                &session_id,
                &message.attachment_ids(),
            )
            .await?;
            texts.push(compose_message_text(
                message.provider_words().as_str(),
                &files,
            ));
            kept.reservations
                .entry(lead_run_id)
                .or_default()
                .push(item.id);
        }
        if !texts.is_empty() {
            kept.lead_words = Some(texts.join("\n\n"));
        }
        Ok(kept)
    }

    /// Forgets the hands of the messages a continue of `run_id` kept while no provider process held
    /// its session, so the run's next continue reads them again. Called once a failed continue
    /// moved the run back to `paused`, under the session's queue lock.
    pub(crate) fn forget_kept_words(&self, run_id: RunId) {
        self.lock_state()
            .retain_hands(|handed| handed.run_id != run_id || !is_kept_without_process(handed));
    }

    /// Only physical helper inputs and relays from the previous process need a history check.
    /// A live hand or a held continuation keeps ownership of its own receipt.
    pub async fn helper_dispatches_after_restart(
        &self,
        session: SessionId,
        run: RunId,
    ) -> Result<Vec<QueueItemRecord>, DeliveryError> {
        let mut writes = self
            .shared
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                let queue = QueueItemReader::new(reader);
                let mut dispatched = Vec::new();
                for item in queue.public_waiting_for_run(&run)? {
                    if item.session_id != session {
                        continue;
                    }
                    if (is_native_input(&item)
                        && queue.dispatch(session, item.id)?.provider_id.is_some())
                        || queue.relay_needs_receipt(&item)?
                    {
                        dispatched.push(item);
                    }
                }
                Ok::<_, DeliveryError>(dispatched)
            })
            .await?;
        let held = self.held_continue_messages(session);
        writes.retain(|item| !self.is_handed(&item.id) && !held.contains(&item.id));
        Ok(writes)
    }

    /// Admits into `run_id` each of `taken` still waiting, the provider's own record of the run's
    /// conversation holding it after the daemon's restart, or a held lead's continue carrying it as
    /// that lead's own words, so no hand sends it again. Called by a resume's ingress for
    /// each lead run and by a restart before a helper's original binding can change,
    /// under the session's transition lock alone. Fails at the first read or record that fails,
    /// the admissions before it kept.
    pub async fn admit_taken_after_restart(
        &self,
        run_id: RunId,
        taken: &[QueueItemId],
    ) -> Result<(), DeliveryError> {
        for item_id in taken {
            self.admit_taken(*item_id, run_id).await?;
        }
        Ok(())
    }

    /// Queue keys owned by an outstanding continuation, including held
    /// helpers. Only the original hand can settle them.
    pub fn held_continue_messages(&self, session_id: SessionId) -> HeldContinueMessages {
        self.shared
            .deps
            .provider_sessions
            .upgrade()
            .map_or_default(|sessions| sessions.held_continue_messages(session_id))
    }

    /// The queried messages still waiting for `run_id`, in queue order, and the companions
    /// that end each as not delivered when the provider record is unreadable.
    /// Called under the session's transition lock alone; fails as the read or an event draft fails.
    pub async fn read_unread_ends(
        &self,
        run_id: RunId,
        queried: &[QueueItemId],
    ) -> Result<(Vec<QueueItemRecord>, RunWriteCompanions), DeliveryError> {
        let waiting: Vec<QueueItemRecord> =
            read::public_waiting::<DeliveryError>(&self.shared.deps.pool, run_id)
                .await?
                .into_iter()
                .filter(|item| queried.contains(&item.id))
                .collect();
        let companions =
            not_delivered_ends(&waiting, &WireInstant::now()).map_err(QueueRecordError::from)?;
        Ok((waiting, companions))
    }

    /// Ends `items`, at least one, which [`QueueDelivery::read_unread_ends`] read, not delivered
    /// in one write of their own, for a resumed run whose finalize left it as it is and so wrote
    /// none of their ends, then forgets their hands and raises their queues. Fails as the write
    /// fails, refused when one of them has left `queued`; nothing is written then.
    pub async fn fail_unread_after_restart(
        &self,
        items: &[QueueItemRecord],
    ) -> Result<(), DeliveryError> {
        let ends =
            not_delivered_ends(items, &WireInstant::now()).map_err(QueueRecordError::from)?;
        self.shared.deps.recorder.record_ends(ends).await?;
        self.settle_ended(items);
        Ok(())
    }

    /// Whether a provider process of this daemon holds `session_id` now. A continue that failed
    /// leaves a lead such a process holds as the process has it.
    pub(crate) fn has_live_process(&self, session_id: SessionId) -> bool {
        self.shared
            .deps
            .processes
            .process_identity(&session_id)
            .is_some()
    }

    /// Forgets the hand of each of `items` and raises their queues, once a write that moved them
    /// out of `queued` committed: a resumed run's own write or
    /// [`QueueDelivery::fail_unread_after_restart`]'s.
    pub fn settle_ended(&self, items: &[QueueItemRecord]) {
        for item in items {
            self.forget_hand(item.id);
        }
        self.shared.deps.recorder.raise_committed(items, false);
    }

    // Admits `item_id` into `run_id` while it still waits, its provider having taken it; its
    // hand, if any, is forgotten once the write lands or the item has already moved.
    pub(super) async fn admit_taken(
        &self,
        item_id: QueueItemId,
        run_id: RunId,
    ) -> Result<(), DeliveryError> {
        match read::item::<DeliveryError>(&self.shared.deps.pool, item_id).await? {
            Some(item) if item.state == RecordedQueueItemState::Queued => {
                self.record_admission(&item, run_id).await?;
            }
            Some(item) if matches!(item.state, RecordedQueueItemState::NotDelivered { .. }) => {
                self.admit_undelivered(item, run_id).await?;
                self.forget_hand(item_id);
            }
            Some(_) | None => {
                self.forget_hand(item_id);
            }
        }
        Ok(())
    }
}

impl KeptMessages for QueueDelivery {
    fn deliver_carried(
        &self,
        run_id: RunId,
        message_ids: Vec<QueueItemId>,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        Box::pin(async move { Ok(self.admit_taken_after_restart(run_id, &message_ids).await?) })
    }

    fn release_helper(&self, run_id: RunId, message_ids: &[QueueItemId]) {
        let mut state = self.lock_state();
        for id in message_ids {
            if state
                .hand_of(id)
                .is_some_and(|hand| hand.run_id == run_id && is_kept_without_process(hand))
            {
                state.forget_hand(id);
            }
        }
    }
}

impl ContinuedMessages for QueueDelivery {
    fn open_session(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<SessionOpening, ContinuedMessagesError>> {
        Box::pin(async move {
            let sessions = self
                .shared
                .deps
                .provider_sessions
                .upgrade()
                .ok_or(SessionsStopped { session_id })?;
            let resumed = sessions.resume_after_restart(session_id).await?;
            Ok(if resumed.is_deferred {
                SessionOpening::Deferred
            } else {
                SessionOpening::Opened
            })
        })
    }

    fn continue_held_lead(&self, session_id: SessionId, helper_run_id: RunId) {
        self.shared
            .deps
            .held_lead_continuation
            .continue_held_lead(session_id, helper_run_id);
    }

    fn hold_session(&self, session_id: SessionId) -> BoxFuture<'_, KeyHold<'_, SessionId>> {
        Box::pin(self.shared.deps.session_lock.hold_session(session_id))
    }

    fn read(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        run_version: i64,
        handing: MessageHanding,
    ) -> BoxFuture<'_, Result<ContinuedRead, ContinuedMessagesError>> {
        let session_id = *hold.key();
        Box::pin(async move {
            let read = self.read_continued(session_id, run_id, run_version, handing);
            Ok(self.run_between_hands(session_id, read).await?)
        })
    }

    fn admit(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<(), ContinuedMessagesError>> {
        let session_id = *hold.key();
        Box::pin(async move {
            if self
                .lock_state()
                .continued_of(session_id, run_id, false)
                .is_empty()
            {
                return Ok(());
            }
            let result = self
                .run_between_hands(session_id, self.admit_continued(session_id, run_id))
                .await;
            self.shared
                .deps
                .continuation
                .continue_interrupted_run(session_id, run_id);
            Ok(result?)
        })
    }

    fn release(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<(), ContinuedMessagesError>> {
        let session_id = *hold.key();
        Box::pin(async move {
            // Let every receipt that reached the chain before the driver
            // refused the resume settle before giving any words back.
            let released = self
                .run_between_hands(session_id, async {
                    let mut state = self.lock_state();
                    let ids = state.continued_of(session_id, run_id, false);
                    for &id in &ids {
                        if state
                            .hand_of(&id)
                            .is_some_and(|hand| hand.receipt.is_some())
                        {
                            state.report(id, HandReply::GivenBack);
                        } else {
                            state.forget_hand(&id);
                        }
                    }
                    !ids.is_empty()
                })
                .await;
            if released {
                self.shared
                    .deps
                    .continuation
                    .continue_interrupted_run(session_id, run_id);
            }
            Ok(())
        })
    }

    fn keep(&self, hold: &KeyHold<'_, SessionId>, run_id: RunId) {
        let mut was_pending = false;
        for handed in self.lock_state().hands_mut() {
            if let HandRoute::Continue { is_kept, .. } = &mut handed.route
                && handed.session_id == *hold.key()
                && handed.run_id == run_id
                && !*is_kept
            {
                *is_kept = true;
                was_pending = true;
            }
        }
        if was_pending {
            self.shared
                .deps
                .continuation
                .continue_interrupted_run(*hold.key(), run_id);
        }
    }

    fn kept(&self, hold: &KeyHold<'_, SessionId>, run_id: RunId) -> Vec<QueueItemId> {
        let held = self.held_continue_messages(*hold.key());
        let mut kept = self.lock_state().continued_of(*hold.key(), run_id, true);
        kept.retain(|id| !held.contains(id));
        kept
    }

    fn kept_writes(&self, hold: &KeyHold<'_, SessionId>, run_id: RunId) -> Vec<Vec<QueueItemId>> {
        let live_process = self.shared.deps.processes.process_identity(hold.key());
        let held = self.held_continue_messages(*hold.key());
        let state = self.lock_state();
        let mut writes: Vec<Vec<QueueItemId>> = Vec::new();
        for id in state.awaiting_record(*hold.key(), run_id) {
            let Some(hand) = state.hand_of(&id) else {
                continue;
            };
            if held.contains(&id) || is_kept_by_process(hand, live_process) {
                continue;
            }
            // Hands are in dispatch order. A partially recorded continue still
            // needs its original first id to find the provider's receipt.
            match writes.last_mut() {
                Some(write) if write.first() == Some(&hand.write_key) => write.push(id),
                _ if hand.write_key == id => writes.push(vec![id]),
                _ => writes.push(vec![hand.write_key, id]),
            }
        }
        writes
    }

    fn settle_kept(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        settled: &[QueueItemId],
        taken: &[QueueItemId],
    ) -> BoxFuture<'_, Result<(), ContinuedMessagesError>> {
        let settled = settled.to_vec();
        let taken = taken.to_vec();
        let session_id = *hold.key();
        Box::pin(async move {
            let recorded = self
                .run_between_hands(
                    session_id,
                    self.settle_kept_continue(session_id, run_id, &settled, &taken),
                )
                .await;
            if recorded.is_err() {
                self.shared
                    .deps
                    .continuation
                    .continue_interrupted_run(session_id, run_id);
            }
            Ok(recorded?)
        })
    }

    fn fail_kept(
        &self,
        hold: &KeyHold<'_, SessionId>,
        run_id: RunId,
        message_ids: &[QueueItemId],
    ) -> BoxFuture<'_, Result<(), ContinuedMessagesError>> {
        let message_ids = message_ids.to_vec();
        let session_id = *hold.key();
        Box::pin(async move {
            Ok(self
                .run_between_hands(
                    session_id,
                    self.fail_kept_continue(session_id, run_id, &message_ids),
                )
                .await?)
        })
    }
}
// A message reserved without a process has never crossed the provider boundary.
fn is_kept_without_process(handed: &HandedMessage) -> bool {
    handed.receipt.is_none()
        && matches!(handed.route, HandRoute::Continue { is_kept: true, .. })
        && handed.process.is_none()
}
