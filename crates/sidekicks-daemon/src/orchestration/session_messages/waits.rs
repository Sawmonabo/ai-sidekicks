//! Each call registers all of its targets before delivery. One completion wins the call,
//! cancels its other observations and either answers the held call or wakes its session.

use std::collections::HashMap;
use std::sync::{Mutex, Weak};

use rusqlite::OptionalExtension;
use sidekicks_agent::tools::session::{send, start, wait};
use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::SessionMessageState;
use sidekicks_contracts::session::tool::SessionToolUpdatedPayload;
use sidekicks_provider::driver::agent_tools::AgentToolWait;
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::driver::session_messages::{
    SessionMessageKind, SessionWaitEnd, SessionWaitWording,
};
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_session::agent_tree::read::head::read_run_final_message;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::messaging::waits::{SessionWait, WaitTarget};
use sidekicks_session::queue_store::{CurrentLeadRun, QueueItemReader};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use sidekicks_store::events::session::read::session_read_bound;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::{SendContext, SendMove};

type WaitKey = (SessionId, ToolCallId);
type WaitResult = Result<SessionWaitWording, SessionSendError>;

/// A single winner closes all observations of the same tool call.
pub(super) struct Pending {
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
    attached: bool,
}

impl WaitTicket {
    /// Transfer an immediate answer's wait to the daemon, or hold until the first outcome.
    pub(crate) async fn answer(mut self) -> WaitResult {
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
        if let Some(pending) = service.take_call(&key) {
            pending.stop.cancel();
            if !service.stop.is_cancelled() {
                tokio::spawn(async move {
                    if let Err(error) = service.waits.remove_call(&key.0, &key.1).await {
                        tracing::error!(%error,"canceling a session wait failed");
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
        let key = (call.session_id, call.tool_call_id.clone());
        self.waits
            .record(&key.0, &key.1, form, targets, call.terminal.is_some())
            .await?;
        let (send, held) = if form == AgentToolWait::Held {
            let (send, receive) = oneshot::channel();
            (Some(send), Some(receive))
        } else {
            (None, None)
        };
        let stop = self.stop.child_token();
        lock(&self.pending).insert(
            key.clone(),
            Pending {
                stop: stop.clone(),
                held: send,
            },
        );
        let ticket = WaitTicket {
            key: key.clone(),
            owner: self.own.clone(),
            held,
            names: targets.iter().map(|target| target.name.clone()).collect(),
            attached: true,
        };
        for target in targets {
            self.follow(key.clone(), stop.clone(), target.clone(), None, false);
        }
        Ok(ticket)
    }

    /// Rebuild whole calls before starting any observations. The earliest target might
    /// already have finished while the daemon was away.
    pub(super) async fn recover_waits(&self) -> Result<(), SessionSendError> {
        let waits = self.waits.every_wait().await?;
        let mut calls = lock(&self.pending);
        for wait in waits {
            let key = (wait.session_id, wait.tool_call_id);
            let stop = calls
                .entry(key.clone())
                .or_insert_with(|| Pending {
                    stop: self.stop.child_token(),
                    held: None,
                })
                .stop
                .clone();
            self.follow(key, stop, wait.target, wait.turn_record, wait.received);
        }
        Ok(())
    }

    /// A deleted caller can no longer consume any wait result.
    pub(super) fn cancel_calls(&self, caller: SessionId) {
        lock(&self.pending).retain(|(session, _), pending| {
            if *session != caller {
                return true;
            }
            pending.stop.cancel();
            false
        });
    }

    fn take_call(&self, key: &WaitKey) -> Option<Pending> {
        lock(&self.pending).remove(key)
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
                tracing::error!(%error,"the session wait could not be answered");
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
        let waiting_for_delivery = target.message_id.is_some() && !received;
        if let Some(provider) = &target.terminal_provider {
            if waiting_for_delivery {
                // The provider will supply the new turn's record when it accepts the send.
                return Ok(None);
            }
            return Ok(self
                .directory
                .providers
                .lookup(provider)?
                .wait_for_terminal_turn(session.to_string(), turn)
                .await?);
        }
        let mut changed = self.log.change_count(&session);
        let mut deleted = self.log.change_count(&DAEMON_SCOPE_SENTINEL_SESSION_ID);
        let mut exact = turn
            .as_deref()
            .map(RunId::new)
            .transpose()
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        loop {
            let bound =
                session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
            let (run, end) = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    read_outcome(reader, session, bound, exact, waiting_for_delivery)
                })
                .await?;
            if exact.is_none()
                && !waiting_for_delivery
                && let Some(id) = run
            {
                self.waits.bind_run(key.0, &key.1, session, id).await?;
            }
            if end.is_some() {
                return Ok(end);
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
            .waits_of(context.sender_session_id)
            .await?
            .into_iter()
            .find(|row| {
                row.target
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
        let key = (row.session_id, row.tool_call_id);
        let stop = lock(&self.pending).get(&key).map(|call| call.stop.clone());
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
            let key = (row.session_id, row.tool_call_id);
            if let Some(pending) = self.take_call(&key) {
                pending.stop.cancel();
            }
            self.waits.remove_call(&key.0, &key.1).await?;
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
                (row.session_id, row.tool_call_id),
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
        let end = if let Some(end) = &change.end {
            end.clone()
        } else if matches!(
            change.state,
            SessionMessageState::Held
                | SessionMessageState::Refused
                | SessionMessageState::NotDelivered
        ) {
            SessionWaitEnd::Failed {
                notice: change.reason.clone().unwrap_or_else(|| {
                    if change.state == SessionMessageState::Held {
                        "Messages need the person's approval.".to_owned()
                    } else {
                        "The message was not delivered.".to_owned()
                    }
                }),
            }
        } else {
            return Ok(false);
        };
        let Some(row) = self.waits_for(&change.message_id, &change.context).await? else {
            return Ok(false);
        };
        self.complete((row.session_id, row.tool_call_id), row.target, end)
            .await?;
        Ok(true)
    }

    async fn finish_row(
        &self,
        key: &WaitKey,
        run: RunId,
        target: &WaitTarget,
        end: &SessionWaitEnd,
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
            .filter(|row| row.tool_call_id == key.1)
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
            body: if let SessionWaitEnd::Finished { answer } = end {
                answer.split_once('\n').map(|(_, rest)| rest.to_owned())
            } else {
                None
            },
            failed: matches!(
                end,
                SessionWaitEnd::Failed { .. } | SessionWaitEnd::NotFound { .. }
            ),
        };
        let draft = SessionEventDraft::of_session(key.0, &SessionEvent::SessionToolUpdated(row))?;
        self.appender
            .append(
                draft,
                SessionEventLinkage {
                    transactional_prelude: vec![session_exists_statement(&key.0)],
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }

    async fn complete(
        &self,
        key: WaitKey,
        target: WaitTarget,
        end: SessionWaitEnd,
    ) -> Result<(), SessionSendError> {
        let Some(pending) = self.take_call(&key) else {
            return Ok(());
        };
        pending.stop.cancel();
        if self.stop.is_cancelled() {
            return Ok(());
        }
        if let Some(run) = target.caller_run {
            self.finish_row(&key, run, &target, &end).await?;
        }
        let name = target.name;
        if let Some(held) = pending.held {
            if target.message_id.is_some()
                && let SessionWaitEnd::Finished { answer } = &end
                && let Err(error) = self
                    .held_reply(&key, target.session_id, name.clone(), answer.clone())
                    .await
            {
                let _received = held.send(Err(error));
                return Ok(());
            }
            let result = match self.waits.remove_call(&key.0, &key.1).await {
                Ok(_) => Ok(SessionWaitWording::Ended { name, end }),
                Err(error) => Err(error.into()),
            };
            // A closed tool connection has canceled its call.
            let _received = held.send(result);
        } else {
            self.arrive(
                key.0,
                target.session_id,
                name,
                SessionMessageKind::WakeUp(end),
                target.wake_id,
            )
            .await?;
            self.waits.remove_call(&key.0, &key.1).await?;
        }
        Ok(())
    }
}

/// Read the exact receiving run, or pin the lead run on the first observation.
pub(super) fn read_outcome(
    reader: &rusqlite::Connection,
    session: SessionId,
    bound: i64,
    exact: Option<RunId>,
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
            .read_run(&run_id)?
            .filter(|row| row.session_id == session)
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
    let end = match state {
        RunState::Completed => SessionWaitEnd::Finished {
            answer: read_run_final_message(reader, &session, run_id, bound)?.unwrap_or_default(),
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
