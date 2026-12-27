//! Follow the same provider turn after restart without replaying a send.

use sidekicks_contracts::event::envelope::DAEMON_SCOPE_SENTINEL_SESSION_ID;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{
    SessionMessageKind, SessionMessageState, SessionWaitEnd,
};
use sidekicks_provider::driver::session_messages::TerminalTurn;
use sidekicks_provider::port::session_message_reading_publisher::{
    SessionMessageReading, SessionMessageReadingPublisher,
};
use sidekicks_session::run::read::RunStateReader;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::SessionMessageService;
use super::send::SessionSendError;
use super::states::SendContext;
use super::waits::read_outcome;

impl SessionMessageService {
    /// Track the chain through the whole run, even when the message joined a running turn.
    pub(super) fn track_chain(&self, session: SessionId, run: RunId, chain: Vec<String>) {
        if !self.states.remember_chain(session, run, chain) {
            return;
        }
        let Some(service) = self.own.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            let mut changed = service.log.change_count(&session);
            let mut deleted = service.log.change_count(&DAEMON_SCOPE_SENTINEL_SESSION_ID);
            loop {
                let live = service
                    .directory
                    .pool
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, SessionSendError>(
                            RunStateReader::new(reader)
                                .read_run(&run)?
                                .is_some_and(|row| {
                                    row.session_id == session && !row.state.is_terminal()
                                }),
                        )
                    })
                    .await;
                match live {
                    Ok(false) => break,
                    Err(error) => {
                        tracing::error!(%error,"could not follow the incoming session chain");
                        break;
                    }
                    Ok(true) => {}
                }
                tokio::select! {
                    ()=service.stop.cancelled()=>break,
                    result=changed.changed()=>if result.is_err(){break},
                    result=deleted.changed()=>if result.is_err(){break},
                }
            }
            service.states.release_chain(session, run);
        });
    }

    /// Recover the original sender and provider receipt for each in-flight message.
    pub(super) async fn recover_sends(&self) -> Result<(), SessionSendError> {
        let sends = self.outstanding().await?;
        if sends.is_empty() {
            return Ok(());
        }
        for send in sends {
            let sender = SessionId::new(&send.source_session_id)
                .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
            let target = send.target_session_id;
            let context = SendContext::restored(sender, &send);
            if !send.is_terminal_target
                && matches!(&send.content, Some(SessionMessageKind::TaskResult { .. }))
            {
                self.recover_task_result(&context, send.message_id).await?;
                continue;
            }
            let run = send.receiver_run_id.filter(|_| send.starts_turn);
            let turn = send
                .turn_record
                .clone()
                .or_else(|| run.map(|id| id.to_string()));
            self.states.restore(&send, context, run, turn.clone());
            let message_id = send.message_id;
            if let Some(run) = run
                && let Some(SessionMessageKind::Message { hop_chain, .. }) = send.content
            {
                self.track_chain(target, run, hop_chain);
            }
            let Some(turn_record) = turn else { continue };
            if send.state != SessionMessageState::Delivered {
                continue;
            }
            let terminal = if send.is_terminal_target {
                serde_json::from_str::<TerminalTurn>(&turn_record)
                    .ok()
                    .filter(|turn| send.by_person || turn.reference == target)
                    .and_then(|turn| {
                        self.directory
                            .providers
                            .lookup(&turn.provider)
                            .ok()
                            .map(|driver| (driver, turn.reference))
                    })
            } else {
                None
            };
            let Some(service) = self.own.upgrade() else {
                break;
            };
            tokio::spawn(async move {
                let end = tokio::select! {
                    ()=service.stop.cancelled()=>return,
                    answer=async{
                        if let Some(run)=run{
                            service.recovered_answer(target,run).await
                        }else if let Some((driver, reference))=terminal{
                            Ok(driver.wait_for_terminal_turn(reference.to_string(),Some(turn_record.clone())).await?)
                        }else{Ok(Some(SessionWaitEnd::NotFound{}))}
                    }=>answer,
                };
                let reading = match end {
                    Ok(Some(SessionWaitEnd::Finished { answer })) => {
                        SessionMessageReading::Answered {
                            message_id,
                            turn_record,
                            answer: Some(answer),
                        }
                    }
                    Ok(Some(SessionWaitEnd::Failed { notice })) => SessionMessageReading::Failed {
                        message_id,
                        turn_record,
                        notice,
                    },
                    Ok(Some(SessionWaitEnd::Deleted {} | SessionWaitEnd::NotFound {})) => {
                        SessionMessageReading::NotDelivered { message_id }
                    }
                    Ok(None | Some(SessionWaitEnd::NeedsPerson { .. })) => return,
                    Err(error) => SessionMessageReading::Failed {
                        message_id,
                        turn_record,
                        notice: error.to_string(),
                    },
                };
                service.publish(reading);
            });
        }
        Ok(())
    }

    async fn recovered_answer(
        &self,
        session: SessionId,
        run: RunId,
    ) -> Result<Option<SessionWaitEnd>, SessionSendError> {
        let mut changed = self.log.change_count(&session);
        let mut deleted = self.log.change_count(&DAEMON_SCOPE_SENTINEL_SESSION_ID);
        loop {
            let bound =
                session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
            let (_, end) = self
                .directory
                .pool
                .read(ReadLength::Short, move |reader| {
                    read_outcome(reader, session, bound, Some(run), false)
                })
                .await?;
            if !matches!(end, None | Some(SessionWaitEnd::NeedsPerson { .. })) {
                return Ok(end);
            }
            tokio::select! {
                result=changed.changed()=>if result.is_err(){return Ok(None)},
                result=deleted.changed()=>if result.is_err(){return Ok(None)},
            }
        }
    }
}
