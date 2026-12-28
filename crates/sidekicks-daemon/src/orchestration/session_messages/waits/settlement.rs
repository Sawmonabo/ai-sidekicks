//! The first result owns the wait until its caller takes it or loses its turn.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_agent::tools::session::{send, start, wait};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::tool::{SessionToolUpdate, SessionToolUpdatedPayload};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::callback_tools::tasks::ChildWaitRegistration;
use sidekicks_provider::driver::session_messages::{
    SessionMessageKind, SessionWaitEnd, SessionWaitWording,
};
use sidekicks_provider::tool_call_action::tool_word;
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::messaging::paused_queue::MessageSource;
use sidekicks_session::messaging::waits::{SessionWaitStore, WaitTarget};
use sidekicks_session::run::read::{RunParentage, RunStateReader};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use tokio_util::sync::CancellationToken;

use super::{SessionMessageService, SessionSendError, WaitKey};

struct Settlement {
    key: WaitKey,
    target: WaitTarget,
    end: SessionWaitEnd,
    child: Option<Arc<ChildWaitRegistration>>,
    held: bool,
    committed: CancellationToken,
}

impl SessionMessageService {
    pub(super) async fn wait_owner(
        &self,
        key: &WaitKey,
        run: RunId,
    ) -> Result<Option<RunParentage>, SessionSendError> {
        let session = key.0;
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok(RunStateReader::new(reader)
                    .read_run_parentage(&run)?
                    .filter(|row| row.session_id == session))
            })
            .await
    }

    pub(super) async fn child_wait(
        &self,
        key: &WaitKey,
        wake: QueueItemId,
    ) -> Result<Option<Arc<ChildWaitRegistration>>, SessionSendError> {
        let Some(run) = key.2 else {
            return Ok(None);
        };
        if self
            .wait_owner(key, run)
            .await?
            .is_some_and(|row| row.parent_run_id.is_none())
        {
            return Ok(None);
        }
        let calls = self.child_waits.get().ok_or(SessionSendError::Denied)?;
        let registration = calls
            .wait_on_child(run, wake.to_string())
            .ok_or(SessionSendError::Denied)?;
        // A final hook can race the first read. Only the original child can take this result.
        if self
            .wait_owner(key, run)
            .await?
            .is_none_or(|row| row.state.is_terminal())
        {
            registration.ended().cancel();
        }
        Ok(Some(Arc::new(registration)))
    }

    /// Keep the winning observation alive independently of its reporting transport.
    /// A peer receipt can retire once the same result is recoverable locally.
    pub(in crate::orchestration::session_messages) async fn complete(
        &self,
        key: WaitKey,
        target: WaitTarget,
        end: SessionWaitEnd,
    ) -> Result<(), SessionSendError> {
        let Some(service) = self.own.upgrade() else {
            return Ok(());
        };
        let committed = {
            let mut pending = lock(&self.pending);
            let Some(call) = pending
                .get_mut(&key)
                .filter(|call| call.wakes.contains(&target.wake_id))
            else {
                return Ok(());
            };
            if let Some((_, committed)) = &call.winner {
                committed.clone()
            } else {
                let stop = call.stop.clone();
                let committed = stop.child_token();
                call.winner = Some((target.wake_id, committed.clone()));
                let settlement = Settlement {
                    key,
                    target,
                    end,
                    child: call.child.clone(),
                    held: call.held.is_some(),
                    committed: committed.clone(),
                };
                tokio::spawn(async move {
                    let _ = stop
                        .run_until_cancelled(std::pin::pin!(service.settle(settlement)))
                        .await;
                });
                committed
            }
        };
        committed.cancelled().await;
        if self.stop.is_cancelled() {
            return Err(SessionSendError::Denied);
        }
        Ok(())
    }

    async fn settle(&self, settlement: Settlement) {
        let mut delay = Duration::from_secs(1);
        loop {
            match self.try_settle(&settlement).await {
                Ok(result) => {
                    if let Some(call) = self.take_call(&settlement.key, settlement.target.wake_id) {
                        call.stop.cancel();
                        if let Some(held) = call.held {
                            let _received = held.send(result.ok_or(SessionSendError::Denied));
                        }
                    }
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "retrying the original session wait outcome"
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            }
        }
    }

    async fn try_settle(
        &self,
        settlement: &Settlement,
    ) -> Result<Option<SessionWaitWording>, SessionSendError> {
        let Settlement {
            key,
            target,
            end,
            child,
            held,
            committed,
        } = settlement;
        let rows = self.waits.waits_of(key.0).await?;
        let targets = rows
            .iter()
            .filter(|row| row.tool_call_id == key.1 && row.target.caller_run == key.2);
        let Some(row) = targets
            .clone()
            .find(|row| row.target.wake_id == target.wake_id)
        else {
            return Ok(None);
        };
        let end = if let Some(saved) = &row.target.result {
            saved
        } else {
            let prelude = SessionWaitStore::select(key.0, &key.1, target, end);
            if let Some(run) = key.2 {
                let names = targets.map(|row| format!("@{}", row.target.name)).collect();
                self.finish_row(key, run, target, end, prelude, names)
                    .await?;
            } else {
                self.writer
                    .write(prelude)
                    .await
                    .map_err(sidekicks_session::messaging::SessionMessagingError::from)?;
            }
            end
        };
        committed.cancel();
        let name = target.name.clone();
        if let Some(child) = child
            && !*held
        {
            child
                .deliver(name.clone(), target.session_id, end.clone())
                .await;
        } else {
            let remote = if let Some(id) = target.message_id {
                self.delivery(id).await?.is_some_and(|row| {
                    row.binding.outgoing
                        && row.binding.peer == target.session_id
                        && row.local == key.0
                })
            } else {
                target.remote.is_some()
            };
            let source = if remote {
                MessageSource::Remote(target.session_id)
            } else {
                MessageSource::peer(target.session_id, target.terminal_provider.is_some())
            };
            if *held {
                if target.message_id.is_some()
                    && let SessionWaitEnd::Finished { answer } = end
                {
                    self.held_reply(key, target.wake_id, source, name.clone(), answer.clone())
                        .await?;
                }
            } else {
                self.arrive(
                    key.0,
                    key.2.is_none(),
                    source,
                    name.clone(),
                    SessionMessageKind::WakeUp(end.clone()),
                    target.wake_id,
                )
                .await?;
            }
        }
        self.waits
            .remove_call(&key.0, &key.1, key.2, target.wake_id)
            .await?;
        Ok(Some(SessionWaitWording::Ended {
            name,
            end: end.clone(),
        }))
    }

    async fn finish_row(
        &self,
        key: &WaitKey,
        run: RunId,
        target: &WaitTarget,
        end: &SessionWaitEnd,
        mut prelude: Vec<WriteStatement>,
        names: Vec<String>,
    ) -> Result<(), SessionSendError> {
        let name = &target.name;
        let standalone = target.message_id.is_none();
        let mut wait_answer_start = None;
        let result = match end {
            SessionWaitEnd::Finished { answer } => {
                let first = answer.split('\n').next().unwrap_or_default();
                let mut result = format!("@{name} finished");
                if !first.is_empty() {
                    result.push_str(" · ");
                }
                wait_answer_start = Some(SafeInt::from_usize(result.len()));
                result.push_str(first);
                result
            }
            SessionWaitEnd::NeedsPerson { .. } => format!("@{name} is waiting on you"),
            SessionWaitEnd::Deleted {} => format!("@{name} deleted"),
            SessionWaitEnd::NotFound {} => format!("@{name} not found"),
            SessionWaitEnd::Failed { notice } => format!("@{name} failed · {notice}"),
        };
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
            output_items: None,
            wait_answer_start,
            task_answer_start: None,
            body: match end {
                SessionWaitEnd::Finished { answer } => {
                    answer.split_once('\n').map(|(_, rest)| rest.to_owned())
                }
                SessionWaitEnd::NeedsPerson { what } => (!standalone).then(|| what.clone()),
                SessionWaitEnd::Deleted {}
                | SessionWaitEnd::NotFound {}
                | SessionWaitEnd::Failed { .. } => None,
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
                    // One indexed link to the original wait result, including
                    // when the sender repeats its native call after restart.
                    correlation_id: target.message_id.map(|id| {
                        FreeFormText::new(id.to_string())
                            .expect("a message UUID fits in an event link")
                    }),
                    transactional_prelude: prelude,
                    ..SessionEventLinkage::default()
                },
            )
            .await?;
        Ok(())
    }
}
