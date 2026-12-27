//! A held answer needs its own client id in the provider's input. Observe the
//! exact item on the original queue even while resume buffers notifications.

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::ports::ContinueGivenBackListener;
use sidekicks_provider::driver::session_control::held_run_continue::HeldRunContinue;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ProviderTurnAnswer};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until};

use super::Continuations;
use crate::app_server_protocol::{TURN_START_METHOD, USER_MESSAGE_ITEM_TYPE};
use crate::run::start::record::CodexTurnStartOutcome;
use crate::session::errors::{CodexError, CodexUnansweredCause};
use crate::session::establishment::answer_steer::{CodexAnswerTarget, HeldAnswer};
use crate::session::history::CodexListedTurn;
use crate::session::history::{CodexSoughtMessage, CodexTurnListing, find_codex_turn};
use crate::session::slots::no_live_session_refusal;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::CodexTurnStartParams;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, read_codex_object,
};

impl Continuations {
    /// Merge the observed turns. When a continuation failed before dispatch, the
    /// returned answers still own their waits. A missing turn cannot end those runs
    /// before the queue restores them. Pending and accepted inputs keep their receipt.
    pub(in crate::session::establishment) fn answer(
        &self,
        result: &mut DriverResumeResult,
        held: Option<&HeldRunContinue>,
    ) {
        let DriverResumeResult::Resumed {
            runs,
            carried_continue,
            ..
        } = result
        else {
            return;
        };
        *carried_continue = self.carried;
        for taken in &self.runs {
            match runs.iter_mut().find(|answer| answer.run_id == taken.run_id) {
                Some(answer) => answer.turn = taken.turn,
                None => runs.push(taken.clone()),
            }
        }
        let Some(held) = held else { return };
        if self.carried.is_some()
            || held
                .dispatch
                .as_ref()
                .is_some_and(|dispatch| dispatch.is_queued())
            || !self.runs.iter().any(|taken| {
                taken.run_id == held.lead_run_id && taken.turn == ProviderTurnAnswer::Gone
            })
        {
            return;
        }
        for answer in runs {
            if answer.turn == ProviderTurnAnswer::Gone
                && (answer.run_id == held.lead_run_id
                    || held
                        .entries
                        .iter()
                        .any(|entry| entry.run_id == answer.run_id))
            {
                answer.turn = ProviderTurnAnswer::Waiting;
            }
        }
    }
}

/// Keep the original owner through the write. A listed or conflicting
/// turn cannot confirm this new dispatch, including through a late echo.
pub(super) async fn start(
    record: &CodexSessionRecord,
    connection: &CodexAppServerConnection,
    run_id: RunId,
    target: Option<&CodexAnswerTarget>,
    listed: &[CodexListedTurn],
    params: &mut CodexTurnStartParams,
) -> Result<(CodexTurnStartOutcome, bool), CodexError> {
    let Some(target) = target else {
        let admission = record.thread_settings.hook_admission()?;
        admission.verify(&record.service)?;
        let reply = connection
            .request_guarded_start(TURN_START_METHOD, params, &admission.guards())
            .await;
        return Ok((
            CodexTurnStartOutcome::of_request(reply, TURN_START_METHOD),
            true,
        ));
    };
    if !target.matches(record) {
        return Err(no_live_session_refusal(record.session_id));
    }
    let key = target.answer.message_id;
    params.client_user_message_id = Some(key.to_string());
    let owner = &record.inbound.answer_echo;
    let pending = owner.expect(&record.thread_id, None, key, run_id, &target.answer.hand);
    if let Some(expected) = lock(&owner.pending).as_mut() {
        expected
            .excluded
            .extend(listed.iter().map(|listed| listed.id.clone()));
        expected.excluded.extend(
            record
                .active_turns
                .iter()
                .filter(|(_, owner)| *owner != run_id)
                .map(|(turn, _)| turn.clone()),
        );
    }
    let reply = connection
        .request_held_input(
            TURN_START_METHOD,
            params,
            pending.remaining(),
            &target.guards(None),
            target.dispatch.as_ref(),
        )
        .await;
    Ok(pending.started(connection, &record.thread_id, reply).await)
}

/// A fresh wire key prevents an earlier hand of the same card confirming this one.
pub(crate) fn new_turn_key(hand: &RuntimeBindingId) -> QueueItemId {
    QueueItemId::new(hand.as_str()).unwrap_or_else(|_| {
        QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item's id")
    })
}

/// An unknown receipt keeps the queue's claim even on malformed success.
pub(crate) fn unconfirmed(method: &str) -> CodexError {
    CodexError::Unanswered {
        method: method.to_owned(),
        cause: CodexUnansweredCause::InvalidReply,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UserMessage {
    #[serde(rename = "type")]
    kind: String,
    client_id: Option<String>,
}

impl UserMessage {
    fn confirms(&self, key: &str) -> bool {
        self.kind == USER_MESSAGE_ITEM_TYPE && self.client_id.as_deref() == Some(key)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompletedItem {
    thread_id: String,
    turn_id: String,
    item: UserMessage,
}

#[derive(Debug)]
struct ExpectedEcho {
    thread: String,
    turn: Option<String>,
    steer: Option<Weak<HeldAnswer>>,
    excluded: Vec<String>,
    key: String,
    run_id: RunId,
    hand: RuntimeBindingId,
    received: oneshot::Sender<String>,
}

/// The establishing slot serializes held inputs on one receiver. A dropped
/// wait cannot keep observing the next hand, even on the same conversation.
#[derive(Debug, Default)]
pub(crate) struct AnswerEcho {
    pending: Mutex<Option<ExpectedEcho>>,
    listener: OnceLock<(SessionId, Weak<dyn ContinueGivenBackListener>)>,
    hold: Mutex<Weak<Instant>>,
}

impl AnswerEcho {
    /// Route late evidence through this receiver's original continuation port.
    pub(super) fn listen(
        &self,
        session: SessionId,
        listener: Option<&Arc<dyn ContinueGivenBackListener>>,
    ) {
        if let Some(listener) = listener {
            self.listener
                .get_or_init(|| (session, Arc::downgrade(listener)));
        }
    }

    /// Share the current notification hold. Releasing it ends the bound.
    pub(crate) fn during(&self, deadline: &Arc<Instant>) {
        *lock(&self.hold) = Arc::downgrade(deadline);
    }

    /// Cover the wait behind previous sends and the fallback's admission,
    /// leaving the comparison time to release this same hold.
    pub(crate) fn remaining(&self) -> Duration {
        lock(&self.hold)
            .upgrade()
            .map_or(CODEX_REQUEST_TIMEOUT, |end| {
                end.saturating_duration_since(Instant::now()) / 2
            })
    }

    /// Register before the write so an echo can precede the RPC response.
    pub(crate) fn expect(
        self: &Arc<Self>,
        thread: &str,
        steer: Option<(&str, &Arc<HeldAnswer>)>,
        key: QueueItemId,
        run_id: RunId,
        hand: &RuntimeBindingId,
    ) -> AnswerReceipt {
        let (received, echo) = oneshot::channel();
        let deadline = Instant::now() + self.remaining();
        *lock(&self.pending) = Some(ExpectedEcho {
            thread: thread.to_owned(),
            turn: steer.map(|(turn, _)| turn.to_owned()),
            steer: steer.map(|(_, held)| Arc::downgrade(held)),
            excluded: Vec::new(),
            key: key.to_string(),
            run_id,
            hand: hand.clone(),
            received,
        });
        AnswerReceipt {
            owner: Arc::clone(self),
            key,
            echo,
            deadline,
        }
    }

    /// Observe only the provider's completed user item. The frame itself
    /// follows normal queue ordering and remains buffered until comparison.
    pub(crate) fn observe(&self, params: &RawValue) {
        if lock(&self.pending).is_some()
            && let Some(frame) = read_codex_object::<CompletedItem>(params.get())
            && frame.item.kind == USER_MESSAGE_ITEM_TYPE
            && let Some(key) = frame.item.client_id
        {
            self.taken(&frame.thread_id, frame.turn_id, &key);
        }
    }

    // A live echo, a returned input and a matching history item race here.
    // Publish once even if the request is cancelled before resume can return.
    fn taken(&self, thread: &str, turn: String, key: &str) {
        let mut pending = lock(&self.pending);
        if let Some(expected) = pending.as_ref()
            && thread == expected.thread
            && !turn.is_empty()
            && expected.turn.as_ref().is_none_or(|id| *id == turn)
            && expected.key == key
            && !expected.excluded.contains(&turn)
            && let Some(expected) = pending.take()
        {
            if let Some(answer) = expected.steer.and_then(|held| held.upgrade()) {
                answer.confirm();
            }
            let _closed = expected.received.send(turn);
            drop(pending);
            if let Some((session, listener)) = self.listener.get()
                && let Some(listener) = listener.upgrade()
            {
                listener.continue_taken(*session, expected.run_id, &expected.hand);
            }
        }
    }
}

/// The pending provider echo for one dispatch, bounded together with the write.
pub(crate) struct AnswerReceipt {
    owner: Arc<AnswerEcho>,
    key: QueueItemId,
    echo: oneshot::Receiver<String>,
    deadline: Instant,
}

impl AnswerReceipt {
    /// The request and its later receipt share one deadline.
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// A known prior turn cannot be the turn started by this input.
    pub(crate) fn excluding(self, turns: Vec<String>) -> Self {
        if let Some(expected) = lock(&self.owner.pending).as_mut()
            && expected.key == self.key.to_string()
        {
            expected.excluded = turns;
        }
        self
    }

    /// A fallback turn remains inside its caller's original send deadline.
    pub(crate) fn within(mut self, remaining: Duration) -> Self {
        self.deadline = self.deadline.min(Instant::now() + remaining);
        self
    }

    /// A successful start may already include its input. Preserve a named turn
    /// for routing even when Codex has not yet confirmed the answers it took.
    pub(crate) async fn started(
        mut self,
        connection: &CodexAppServerConnection,
        thread: &str,
        reply: Result<Box<RawValue>, CodexError>,
    ) -> (CodexTurnStartOutcome, bool) {
        #[derive(Deserialize)]
        struct Started {
            turn: Turn,
        }
        #[derive(Deserialize)]
        struct Turn {
            items: Vec<UserMessage>,
        }
        let echoed = reply
            .as_deref()
            .ok()
            .and_then(|reply| read_codex_object::<Started>(reply.get()))
            .is_some_and(|reply| {
                reply
                    .turn
                    .items
                    .iter()
                    .any(|item| item.confirms(&self.key.to_string()))
            });
        let outcome = CodexTurnStartOutcome::of_request(reply, TURN_START_METHOD);
        if let CodexTurnStartOutcome::Started { turn_id } = &outcome
            && lock(&self.owner.pending).as_ref().is_some_and(|pending| {
                pending.key == self.key.to_string() && pending.excluded.contains(turn_id)
            })
        {
            return (
                CodexTurnStartOutcome::Unclear(unconfirmed(TURN_START_METHOD)),
                false,
            );
        }
        let turn = match &outcome {
            CodexTurnStartOutcome::NotStarted(_) => return (outcome, false),
            CodexTurnStartOutcome::Started { turn_id } if echoed => {
                self.owner
                    .taken(thread, turn_id.clone(), &self.key.to_string());
                if self
                    .echo
                    .try_recv()
                    .is_ok_and(|accepted| accepted == *turn_id)
                {
                    return (outcome, true);
                }
                return (
                    CodexTurnStartOutcome::Unclear(unconfirmed(TURN_START_METHOD)),
                    false,
                );
            }
            CodexTurnStartOutcome::Started { turn_id } => {
                if let Some(pending) = lock(&self.owner.pending).as_mut()
                    && pending.key == self.key.to_string()
                {
                    pending.turn = Some(turn_id.clone());
                }
                Some(turn_id.as_str())
            }
            CodexTurnStartOutcome::Unclear(_) => None,
        };
        match self.confirm(connection, thread, turn).await {
            Some(turn_id) => (CodexTurnStartOutcome::Started { turn_id }, true),
            None => (outcome, false),
        }
    }

    /// The reader may already have queued the echo. Race a later echo against
    /// bounded history reads on the same dial, never a second write.
    pub(crate) async fn confirm(
        mut self,
        connection: &CodexAppServerConnection,
        thread: &str,
        turn: Option<&str>,
    ) -> Option<String> {
        let key = self.key.to_string();
        let deadline = self.deadline;
        let history = async {
            let now = Instant::now();
            for when in [now, now + deadline.saturating_duration_since(now) / 2] {
                sleep_until(when).await;
                if connection.is_closed() {
                    break;
                }
                let sought = CodexSoughtMessage {
                    message_id: &key,
                    opener_id: None,
                    // Providing a turn here would match the turn alone.
                    turn_id: None,
                };
                match find_codex_turn(connection, thread, sought).await {
                    Ok(CodexTurnListing::Listed { turn_id }) => return Some(turn_id),
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not confirm a held Codex answer"
                    ),
                    Ok(_) => {}
                }
            }
            None
        };
        tokio::select! {
            biased;
            Ok(id) = &mut self.echo => Some(id),
            () = sleep_until(deadline) => None,
            Some(id) = history => {
                self.owner.taken(thread, id, &key);
                self.echo.try_recv().ok()
            },
        }
        .filter(|id| turn.is_none_or(|expected| expected == id))
    }
}
