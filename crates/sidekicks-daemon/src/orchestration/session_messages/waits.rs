//! Each call registers all of its targets before delivery. One completion wins the call,
//! cancels its other observations and either answers the held call or wakes its session.

use sidekicks_session::messaging::paused_queue::MessageSource;
use std::collections::HashMap;
use std::sync::{Mutex, Weak};

use rusqlite::OptionalExtension;
use sidekicks_agent::tools::session::{send, start, wait};
use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionMessageState, SessionMessageUpdatedPayload};
use sidekicks_contracts::session::tool::{SessionToolUpdate, SessionToolUpdatedPayload};
use sidekicks_provider::driver::agent_tools::AgentToolWait;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::import::terminal::TurnPosition;
use sidekicks_provider::driver::session_messages::{
    SessionMessageKind, SessionWaitEnd, SessionWaitWording, TerminalTurn,
};
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_session::agent_tree::read::head::read_run_final_message;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::messaging::paused_queue::{read_message_receipt, receiver_opening};
use sidekicks_session::messaging::waits::{SessionWait, SessionWaitStore, WaitTarget};
use sidekicks_session::queue_store::{CurrentLeadRun, QueueItemReader};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::{SendContext, SendMove};

mod peer;

pub(super) type WaitKey = (SessionId, ToolCallId, Option<RunId>);
type WaitResult = Result<SessionWaitWording, SessionSendError>;

/// Waits can answer when a person is needed. A recovered send must follow
/// its original run through that pause to publish the eventual answer.
pub(super) enum HostedWait<'a> {
    /// Register the first observed lead turn unless delivery will name it.
    Local {
        key: &'a WaitKey,
        target: &'a WaitTarget,
        run: Option<RunId>,
        waiting_for_delivery: bool,
    },
    /// A remote observer already selected this run before registration.
    Peer(RunId),
    /// An existing delivery receipt identifies this exact run.
    Reply(RunId, &'a str),
}

/// Only the original waiting tool call can acquire this receiving turn.
pub(super) fn wait_receipt(
    context: &SendContext,
    message_id: &str,
    turn: Option<&str>,
) -> Option<WriteStatement> {
    if !context.waiting {
        return None;
    }
    Some(sidekicks_session::messaging::waits::receive_statement(
        context.source.peer_id()?,
        context.tool_call_id.as_ref()?,
        context.run_id,
        context.target_session_id,
        message_id,
        turn,
    ))
}

pub(super) fn delivery_failure(
    state: SessionMessageState,
    reason: Option<&str>,
) -> Option<SessionWaitEnd> {
    let fallback = match state {
        SessionMessageState::Held => "Messages need the person's approval.",
        SessionMessageState::Refused | SessionMessageState::NotDelivered => {
            "The message was not delivered."
        }
        _ => return None,
    };
    Some(SessionWaitEnd::Failed {
        notice: reason.unwrap_or(fallback).to_owned(),
    })
}

/// A single winner closes all observations of the same tool call.
pub(super) struct Pending {
    wakes: Vec<QueueItemId>,
    stop: CancellationToken,
    held: Option<oneshot::Sender<WaitResult>>,
}

/// The active subscriptions belonging to each waiting call.
pub(super) type PendingCalls = Mutex<HashMap<WaitKey, Pending>>;

/// A wait whose tool call still owns it. A closed response cancels the observation.
pub(crate) struct WaitTicket {
    key: WaitKey,
    owner: Weak<SessionMessageService>,
    held: Option<oneshot::Receiver<WaitResult>>,
    names: Vec<String>,
    /// Only a successful send writes its wait. A standalone wait is already registered.
    pub(crate) registration: Option<WriteStatement>,
    after_send: Option<WaitTarget>,
    wake: QueueItemId,
    attached: bool,
}

impl WaitTicket {
    /// Transfer an immediate answer's wait to the daemon, or hold until the first outcome.
    pub(crate) async fn answer(mut self) -> WaitResult {
        if let Some(target) = self.after_send.take()
            && let Some(service) = self.owner.upgrade()
        {
            let stop = lock(&service.pending)
                .get(&self.key)
                .filter(|call| call.wakes.contains(&self.wake))
                .map(|call| call.stop.clone());
            if let Some(stop) = stop {
                service.follow(self.key.clone(), stop, target, None, false);
            }
        }
        let result = if let Some(held) = self.held.take() {
            held.await
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?
        } else {
            Ok(SessionWaitWording::Called {
                names: std::mem::take(&mut self.names),
            })
        };
        self.attached = false;
        result
    }
}

impl Drop for WaitTicket {
    fn drop(&mut self) {
        if !self.attached {
            return;
        }
        let Some(service) = self.owner.upgrade() else {
            return;
        };
        let key = self.key.clone();
        let wake = self.wake;
        if let Some(pending) = service.take_call(&key, wake) {
            pending.stop.cancel();
            if !service.stop.is_cancelled() {
                tokio::spawn(async move {
                    // The caller can disappear during a handoff. If already accepted,
                    // remove the registration only after its receipt has committed.
                    let _delivery = service.deliveries.acquire(key.0).await;
                    if let Err(error) = service.waits.remove_call(&key.0, &key.1, key.2, wake).await
                    {
                        tracing::error!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "canceling a session wait failed"
                        );
                    }
                });
            }
        }
    }
}

impl SessionMessageService {
    /// Register the call, including a send's message id before the provider can echo it.
    pub(crate) async fn begin_wait(
        &self,
        call: &CallbackToolInvocation,
        form: AgentToolWait,
        targets: &[WaitTarget],
    ) -> Result<WaitTicket, SessionSendError> {
        let first = targets
            .first()
            .ok_or_else(|| SessionSendError::Refused("Choose a session to wait on.".into()))?;
        let key = (call.session_id, call.tool_call_id.clone(), first.caller_run);
        let after_send = first.message_id.map(|_| first.clone());
        let registration = after_send
            .as_ref()
            .map(|_| SessionWaitStore::registration(&key.0, &key.1, form, targets));
        let (send, held) = if form == AgentToolWait::Held {
            let (send, receive) = oneshot::channel();
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let stop = self.stop.child_token();
        {
            let mut pending = lock(&self.pending);
            let std::collections::hash_map::Entry::Vacant(entry) = pending.entry(key.clone())
            else {
                return Err(SessionSendError::Refused(
                    "This call is already waiting.".into(),
                ));
            };
            entry.insert(Pending {
                wakes: targets.iter().map(|target| target.wake_id).collect(),
                stop: stop.clone(),
                held: send,
            });
        }
        let ticket = WaitTicket {
            key: key.clone(),
            owner: self.own.clone(),
            held,
            names: targets.iter().map(|target| target.name.clone()).collect(),
            wake: first.wake_id,
            registration,
            after_send,
            attached: true,
        };
        if ticket.after_send.is_none() {
            self.waits
                .record(&key.0, &key.1, form, targets, call.terminal.is_some())
                .await?;
            for target in targets {
                self.follow(key.clone(), stop.clone(), target.clone(), None, false);
            }
        }
        Ok(ticket)
    }

    /// Rebuild whole calls before starting any observations. The earliest target might
    /// already have finished while the daemon was away.
    pub(super) async fn recover_waits(&self) -> Result<(), SessionSendError> {
        let waits = self.waits.every_wait().await?;
        let mut calls = lock(&self.pending);
        for wait in waits {
            let key = (wait.session_id, wait.tool_call_id, wait.target.caller_run);
            let pending = calls.entry(key.clone()).or_insert_with(|| Pending {
                wakes: Vec::new(),
                stop: self.stop.child_token(),
                held: None,
            });
            pending.wakes.push(wait.target.wake_id);
            let stop = pending.stop.clone();
            self.follow(key, stop, wait.target, wait.turn_record, wait.received);
        }
        Ok(())
    }

    /// A deleted caller can no longer consume any wait result.
    pub(super) fn cancel_calls(&self, caller: SessionId) {
        lock(&self.pending).retain(|(session, _, _), pending| {
            if *session != caller {
                return true;
            }
            pending.stop.cancel();
            false
        });
    }

    fn take_call(&self, key: &WaitKey, wake: QueueItemId) -> Option<Pending> {
        let mut calls = lock(&self.pending);
        if !calls.get(key)?.wakes.contains(&wake) {
            return None;
        }
        calls.remove(key)
    }

    fn follow(
        &self,
        key: WaitKey,
        stop: CancellationToken,
        target: WaitTarget,
        turn: Option<String>,
        received: bool,
    ) {
        let Some(service) = self.own.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            let outcome = tokio::select! {
                ()=stop.cancelled()=>return,
                outcome=service.observe(&key,&target,turn,received)=>outcome,
            };
            let end = match outcome {
                Ok(Some(end)) => end,
                Ok(None) => return,
                Err(error) => SessionWaitEnd::Failed {
                    notice: error.to_string(),
                },
            };
            if let Err(error) = service.complete(key, target, end).await {
                tracing::error!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the session wait could not be answered"
                );
            }
        });
    }

    async fn observe(
        &self,
        key: &WaitKey,
        target: &WaitTarget,
        turn: Option<String>,
        received: bool,
    ) -> Result<Option<SessionWaitEnd>, SessionSendError> {
        let session = target.session_id;
        if let Some(end) = &target.result {
            return Ok(Some(end.clone()));
        }
        if let Some(peer) = &target.remote {
            return self.observe_peer(session, peer).await;
        }
        let waiting_for_delivery = target.message_id.is_some() && !received;
        // A refusal can commit just before a crash, removing the open send
        // before this wait had time to consume its result.
        if !received && let Some(message) = target.message_id {
            // The scoped id cannot be read as a local run. The owner receipt
            // completes the same registered wait, including after recovery.
            if self.delivery(message).await?.is_some_and(|row| {
                row.binding.outgoing && row.local == key.0 && row.binding.peer == session
            }) {
                return Ok(None);
            }
            let sender = key.0;
            let caller = key.2;
            let call = key.1.clone();
            let log = if caller.is_some() { sender } else { session };
            let recorded = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    read_message_receipt(reader, log, &message.to_string())
                        .map_err(SessionSendError::from)
                })
                .await?;
            if let Some((_, send)) = recorded
                && send.waiting
                && send.source_session_id == sender.text().as_str()
                && send.target_session_id == session
                && send.sender_origin == MessageSource::peer(sender, caller.is_none()).origin()
                && send.is_terminal_target == target.terminal_provider.is_some()
                && (caller.is_none() || (send.run_id == caller && send.tool_call_id == Some(call)))
                && let Some(end) = delivery_failure(send.state, send.reason.as_deref())
            {
                return Ok(Some(end));
            }
        }
        // Delivery without an identified turn is final. It cannot authorize
        // reading whatever happens to be the newest turn on the next launch.
        if target.message_id.is_some() && received && turn.is_none() {
            return Ok(Some(SessionWaitEnd::Finished {
                answer: String::new(),
            }));
        }
        if let Some(provider) = &target.terminal_provider {
            if waiting_for_delivery {
                // The provider will supply the new turn's record when it accepts the send.
                return Ok(None);
            }
            let driver = self.directory.providers.lookup(provider)?;
            let record = match turn {
                Some(record) => {
                    let Some(turn) = serde_json::from_str::<TerminalTurn>(&record)
                        .ok()
                        .filter(|turn| turn.belongs_to(session, provider))
                    else {
                        return Ok(Some(SessionWaitEnd::NotFound {}));
                    };
                    turn
                }
                None => {
                    let Some(latest) = driver
                        .terminal_wait_turn(session, TurnPosition::Latest(1))
                        .await?
                    else {
                        return Ok(Some(SessionWaitEnd::Finished {
                            answer: String::new(),
                        }));
                    };
                    self.waits
                        .bind_turn(key.0, &key.1, target, &latest.as_record())
                        .await?;
                    latest
                }
            };
            return Ok(driver.wait_for_terminal_turn(session, record).await?);
        }
        let exact = turn
            .as_deref()
            .map(RunId::new)
            .transpose()
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        self.observe_hosted(
            session,
            HostedWait::Local {
                key,
                target,
                run: exact,
                waiting_for_delivery,
            },
        )
        .await
    }

    async fn hosted_outcome(
        &self,
        session: SessionId,
        exact: Option<RunId>,
        message: Option<String>,
        waiting_for_delivery: bool,
    ) -> Result<(Option<RunId>, Option<SessionWaitEnd>), SessionSendError> {
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                read_outcome(
                    reader,
                    session,
                    bound,
                    exact,
                    message.as_deref(),
                    waiting_for_delivery,
                )
            })
            .await
    }

    pub(super) async fn observe_hosted(
        &self,
        session: SessionId,
        watch: HostedWait<'_>,
    ) -> Result<Option<SessionWaitEnd>, SessionSendError> {
        let (mut exact, message, waiting_for_delivery) = match watch {
            HostedWait::Local {
                run,
                waiting_for_delivery,
                target,
                ..
            } => (
                run,
                target.message_id.map(|id| id.to_string()),
                waiting_for_delivery,
            ),
            HostedWait::Peer(id) => (Some(id), None, false),
            HostedWait::Reply(id, message) => (Some(id), Some(message.to_owned()), false),
        };
        let mut changed = self.log.change_count(&session);
        let mut deleted = self.log.change_count(&DAEMON_SCOPE_SENTINEL_SESSION_ID);
        loop {
            let (run, end) = self
                .hosted_outcome(session, exact, message.clone(), waiting_for_delivery)
                .await?;
            if exact.is_none()
                && !waiting_for_delivery
                && let Some(id) = run
                && let HostedWait::Local { key, target, .. } = watch
            {
                self.waits
                    .bind_turn(key.0, &key.1, target, id.text().as_str())
                    .await?;
            }
            match end {
                None => {}
                Some(SessionWaitEnd::NeedsPerson { .. })
                    if matches!(watch, HostedWait::Reply(..)) => {}
                _ => return Ok(end),
            }
            exact = run;
            tokio::select! {
                result = changed.changed(), if !waiting_for_delivery => {
                    if result.is_err() {
                        return Ok(None);
                    }
                }
                result = deleted.changed() => {
                    if result.is_err() {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// A terminal caller has no sender log. Only its durable wait owns its
    /// call id, never the receiving run that stored the arrival.
    pub(super) async fn restore_sender(
        &self,
        source: MessageSource,
        send: &SessionMessageUpdatedPayload,
    ) -> Result<SendContext, SessionSendError> {
        let mut context = SendContext::restored(source, send);
        if matches!(source, MessageSource::Terminal(_)) && context.waiting {
            context.tool_call_id = self
                .waits_for(&send.message_id, &context)
                .await?
                .map(|row| row.tool_call_id);
        }
        Ok(context)
    }

    async fn waits_for(
        &self,
        message_id: &str,
        context: &SendContext,
    ) -> Result<Option<SessionWait>, SessionSendError> {
        if !context.waiting {
            return Ok(None);
        }
        Ok(self
            .waits
            .waits_of(context.source.peer_id().ok_or(SessionSendError::Denied)?)
            .await?
            .into_iter()
            .find(|row| {
                row.target.caller_run == context.run_id
                    && (context.tool_call_id.as_ref() == Some(&row.tool_call_id)
                        || (matches!(context.source, MessageSource::Terminal(_))
                            && context.tool_call_id.is_none()))
                    && row.target.session_id == context.target_session_id
                    && row
                        .target
                        .message_id
                        .is_some_and(|id| id.to_string() == message_id)
            }))
    }

    /// Follow the receiving turn as soon as its receipt and the wait binding commit.
    pub(super) async fn follow_delivery(
        &self,
        id: &str,
        context: &SendContext,
        turn: Option<String>,
    ) -> Result<(), SessionSendError> {
        let Some(row) = self.waits_for(id, context).await? else {
            return Ok(());
        };
        // Two terminals have no hosted receipt event to carry the original turn.
        if matches!(context.source, MessageSource::Terminal(_))
            && context.is_terminal_target
            && let Some(receipt) = wait_receipt(context, id, turn.as_deref())
        {
            self.writer
                .write(vec![receipt])
                .await
                .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
        }
        let key = (row.session_id, row.tool_call_id, row.target.caller_run);
        let stop = lock(&self.pending)
            .get(&key)
            .filter(|call| call.wakes.contains(&row.target.wake_id))
            .map(|call| call.stop.clone());
        if let Some(stop) = stop {
            self.follow(key, stop, row.target, turn, true);
        }
        Ok(())
    }

    /// An interrupt ends the waiting turn as well. It must not wake the interrupted session.
    pub(crate) async fn drop_wait(
        &self,
        message_id: &str,
        context: &SendContext,
    ) -> Result<(), SessionSendError> {
        if let Some(row) = self.waits_for(message_id, context).await? {
            let key = (row.session_id, row.tool_call_id, row.target.caller_run);
            if let Some(pending) = self.take_call(&key, row.target.wake_id) {
                pending.stop.cancel();
            }
            self.waits
                .remove_call(&key.0, &key.1, key.2, row.target.wake_id)
                .await?;
        }
        Ok(())
    }

    /// Close a waiting call whose send was discarded while queued.
    pub(crate) async fn fail_queued_wait(
        &self,
        message_id: &str,
        context: &SendContext,
        reason: &str,
    ) -> Result<(), SessionSendError> {
        if let Some(row) = self.waits_for(message_id, context).await? {
            self.complete(
                (row.session_id, row.tool_call_id, row.target.caller_run),
                row.target,
                SessionWaitEnd::Failed {
                    notice: reason.to_owned(),
                },
            )
            .await?;
        }
        Ok(())
    }

    /// A receipt with an immediate outcome ends the original wait.
    pub(super) async fn finish_wait(&self, change: &SendMove) -> Result<bool, SessionSendError> {
        let Some(end) = change
            .end
            .clone()
            .or_else(|| delivery_failure(change.state, change.reason.as_deref()))
        else {
            return Ok(false);
        };
        let Some(row) = self.waits_for(&change.message_id, &change.context).await? else {
            return Ok(false);
        };
        self.complete(
            (row.session_id, row.tool_call_id, row.target.caller_run),
            row.target,
            end,
        )
        .await?;
        Ok(true)
    }

    async fn finish_row(
        &self,
        key: &WaitKey,
        run: RunId,
        target: &WaitTarget,
        end: &SessionWaitEnd,
        mut prelude: Vec<WriteStatement>,
    ) -> Result<(), SessionSendError> {
        let name = &target.name;
        let standalone = target.message_id.is_none();
        let result = match end {
            SessionWaitEnd::Finished { answer } => {
                let first = answer.lines().next().unwrap_or_default();
                if first.is_empty() {
                    format!("@{name} finished")
                } else {
                    format!("@{name} finished · {first}")
                }
            }
            SessionWaitEnd::NeedsPerson { .. } => format!("@{name} is waiting on you"),
            SessionWaitEnd::Deleted {} => format!("@{name} deleted"),
            SessionWaitEnd::NotFound {} => format!("@{name} not found"),
            SessionWaitEnd::Failed { notice } => format!("@{name} failed · {notice}"),
        };
        let names = self
            .waits
            .waits_of(key.0)
            .await?
            .into_iter()
            .filter(|row| row.tool_call_id == key.1 && row.target.caller_run == key.2)
            .map(|row| format!("@{}", row.target.name))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(());
        }
        let tool_name = if standalone {
            wait::DESCRIPTION.name
        } else if target.started {
            start::DESCRIPTION.name
        } else {
            send::DESCRIPTION.name
        };
        let row = SessionToolUpdatedPayload {
            run_id: run,
            tool_call_id: key.1.clone(),
            word: tool_word(tool_name)
                .expect("every registered session tool has its own name")
                .into_string(),
            subject: if standalone {
                names.join(", ")
            } else {
                format!("@{name}")
            },
            result: Some(result),
            task_answer_start: None,
            body: if let SessionWaitEnd::Finished { answer } = end {
                answer.split_once('\n').map(|(_, rest)| rest.to_owned())
            } else {
                None
            },
            failed: matches!(
                end,
                SessionWaitEnd::Failed { .. }
                    | SessionWaitEnd::NotFound { .. }
                    | SessionWaitEnd::Deleted { .. }
            ),
        };
        let draft = SessionEventDraft::of_session(
            key.0,
            &SessionEvent::SessionToolUpdated(SessionToolUpdate::Call(row)),
        )?;
        prelude.push(session_exists_statement(&key.0));
        self.appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: prelude,
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }

    pub(super) async fn complete(
        &self,
        key: WaitKey,
        target: WaitTarget,
        end: SessionWaitEnd,
    ) -> Result<(), SessionSendError> {
        let Some(pending) = self.take_call(&key, target.wake_id) else {
            return Ok(());
        };
        pending.stop.cancel();
        if self.stop.is_cancelled() {
            return Ok(());
        }
        let end = if let Some(saved) = &target.result {
            saved.clone()
        } else {
            let prelude = if pending.held.is_none() {
                SessionWaitStore::select(key.0, &key.1, &target, &end)
            } else {
                Vec::new()
            };
            if let Some(run) = target.caller_run {
                self.finish_row(&key, run, &target, &end, prelude).await?;
            } else if !prelude.is_empty() {
                self.writer
                    .write(prelude)
                    .await
                    .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            }
            end
        };
        let remote = if let Some(id) = target.message_id {
            self.delivery(id).await?.is_some_and(|row| {
                row.binding.outgoing && row.binding.peer == target.session_id && row.local == key.0
            })
        } else {
            target.remote.is_some()
        };
        let source = if remote {
            MessageSource::Remote(target.session_id)
        } else {
            MessageSource::peer(target.session_id, target.terminal_provider.is_some())
        };
        let name = target.name;
        if let Some(held) = pending.held {
            if target.message_id.is_some()
                && let SessionWaitEnd::Finished { answer } = &end
                && let Err(error) = self
                    .held_reply(&key, source, name.clone(), answer.clone())
                    .await
            {
                let _received = held.send(Err(error));
                return Ok(());
            }
            let result = match self
                .waits
                .remove_call(&key.0, &key.1, key.2, target.wake_id)
                .await
            {
                Ok(_) => Ok(SessionWaitWording::Ended { name, end }),
                Err(error) => Err(error.into()),
            };
            // A closed tool connection has canceled its call.
            let _received = held.send(result);
        } else {
            self.arrive(
                key.0,
                source,
                name,
                SessionMessageKind::WakeUp(end),
                target.wake_id,
            )
            .await?;
            self.waits
                .remove_call(&key.0, &key.1, key.2, target.wake_id)
                .await?;
        }
        Ok(())
    }
}

/// Read the exact receiving run, or pin the lead run on the first observation.
fn read_outcome(
    reader: &rusqlite::Connection,
    session: SessionId,
    bound: i64,
    exact: Option<RunId>,
    message: Option<&str>,
    waiting_for_delivery: bool,
) -> Result<(Option<RunId>, Option<SessionWaitEnd>), SessionSendError> {
    if !session_exists(reader, &session)? {
        return Ok((None, Some(SessionWaitEnd::Deleted {})));
    }
    if waiting_for_delivery {
        return Ok((None, None));
    }
    let current = if let Some(run_id) = exact {
        RunStateReader::new(reader)
            .read_run_parentage(&run_id)?
            .filter(|row| row.session_id == session && row.parent_run_id.is_none())
            .map(|row| CurrentLeadRun {
                run_id,
                state: row.state,
            })
    } else {
        QueueItemReader::new(reader).read_current_lead_run(&session)?
    };
    let Some(CurrentLeadRun { run_id, state }) = current else {
        return Ok((
            None,
            Some(if exact.is_some() {
                SessionWaitEnd::NotFound {}
            } else {
                SessionWaitEnd::Finished {
                    answer: String::new(),
                }
            }),
        ));
    };
    let mut turn = None;
    if let Some(id) = message
        && (state.is_terminal()
            || matches!(
                state,
                RunState::WaitingForInput | RunState::WaitingForApproval
            ))
    {
        let opening = match read_message_receipt(reader, session, id)? {
            Some((_, send)) if send.target_session_id == session && send.starts_turn => {
                receiver_opening(reader, &send, bound)?
            }
            _ => None,
        };
        let Some((_, number)) = opening.filter(|(opening, _)| *opening == run_id) else {
            return Ok((Some(run_id), Some(SessionWaitEnd::NotFound {})));
        };
        turn = Some(number);
    }
    let end = match state {
        RunState::Completed => SessionWaitEnd::Finished {
            answer: read_run_final_message(reader, &session, run_id, turn, bound)?
                .unwrap_or_default(),
        },
        RunState::WaitingForInput | RunState::WaitingForApproval => {
            let what: Option<String> = reader
                .query_row(
                    "SELECT notice_text FROM attention_entries
                WHERE run_id=?1 AND resolved_at IS NULL ORDER BY created_at DESC LIMIT 1",
                    [run_id.to_string()],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            SessionWaitEnd::NeedsPerson {
                what: what.unwrap_or_else(|| {
                    if state == RunState::WaitingForApproval {
                        "approval".into()
                    } else {
                        "an answer".into()
                    }
                }),
            }
        }
        RunState::Failed | RunState::Stopped | RunState::Interrupted => {
            let notice = reader
                .query_row(
                    "SELECT coalesce(json_extract(payload,'$.providerFailureDetail'),
                json_extract(payload,'$.failureCause')) AS notice FROM session_events
                WHERE session_id=?1 AND run_id=?2 AND sequence<?3 AND notice IS NOT NULL
                ORDER BY sequence DESC LIMIT 1",
                    rusqlite::params![session.to_string(), run_id.to_string(), bound],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .unwrap_or_else(|| format!("The turn {}.", <&'static str>::from(state)));
            SessionWaitEnd::Failed { notice }
        }
        RunState::Queued
        | RunState::Starting
        | RunState::Running
        | RunState::Pausing
        | RunState::Paused => return Ok((Some(run_id), None)),
    };
    Ok((Some(run_id), Some(end)))
}
