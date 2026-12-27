//! Read the original event and the exact turn it opened. An index entry
//! never supplies message text or authorizes a read of the latest turn.
use std::error::Error;

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::peer::stop::PeerTurn;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_provider::driver::session_messages::{SessionMessageReceipt, TerminalTurn};
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReadingPublisher;
use sidekicks_session::agent_tree::read::head::read_run_final_message;
use sidekicks_session::messaging::paused_queue::{read_message_receipt, receiver_opening};
use sidekicks_store::events::session::read::session_read_bound;

use super::{
    Delivery, PeerReceipt, ReadLength, SessionMessageService, SessionMessageUpdatedPayload,
    SessionSendError, SessionWaitEnd, State,
};

// A turn alone proves receipt, never that this prompt opened it. Only a
// Delivered or Replied state can authorize reading this turn's answer.
fn terminal_turn(row: &Delivery, record: &str) -> Result<TerminalTurn, SessionSendError> {
    let turn: TerminalTurn = serde_json::from_str(record).map_err(super::encode)?;
    if turn.reference != row.local
        || row.binding.route.target.conversation != Some(row.local)
        || row.binding.terminal_provider.as_ref() != Some(&turn.provider)
        || row.binding.terminal_conversation.as_ref() != Some(&turn.conversation)
    {
        return Err(SessionSendError::Denied);
    }
    Ok(turn)
}

impl SessionMessageService {
    /// True when no driver owns the observation and a registry change can
    /// supply missing evidence. A restart never authorizes a second handoff.
    pub(super) async fn resume_terminal_receipt(
        &self,
        row: &Delivery,
        changes: &mut Vec<futures::future::BoxFuture<'static, ()>>,
    ) -> Result<bool, SessionSendError> {
        let id = row.binding.route.message_id;
        let _hold = self.deliveries.acquire(row.local).await;
        if self.states.context(&id.to_string()).is_some() {
            return Ok(false);
        }
        let Some(latest) = self.delivery(id).await? else {
            return Ok(false);
        };
        if latest.finished {
            return Ok(false);
        }
        let binding = &latest.binding;
        if binding.outgoing
            || !binding.terminal
            || binding.route != row.binding.route
            || binding.pin != row.binding.pin
            || binding.machine != row.binding.machine
            || binding.route.target.conversation != Some(latest.local)
        {
            return Err(SessionSendError::Denied);
        }
        let turn = latest
            .terminal_turn
            .as_deref()
            .map(|record| terminal_turn(&latest, record))
            .transpose()?;
        let (state, record) = if latest.terminal_state == Some(State::Delivered) {
            // The driver already distinguished an opening from a steer.
            (State::Delivered, latest.terminal_turn.clone())
        } else {
            let provider = binding
                .terminal_provider
                .as_ref()
                .ok_or(SessionSendError::Denied)?;
            let conversation = binding
                .terminal_conversation
                .clone()
                .ok_or(SessionSendError::Denied)?;
            let driver = self.directory.providers.lookup(provider)?;
            let context = super::SendContext::peer(
                binding.peer,
                latest.local,
                binding.route,
                true,
                binding.peer.to_string(),
                latest.local.to_string(),
            );
            // A driver can publish a later observation while the first read is returning.
            if !self.states.restore_peer_terminal(&latest, context) {
                return Ok(false);
            }
            let result = driver
                .terminal_message_receipt(
                    latest.local,
                    id,
                    true,
                    conversation,
                    turn.map(|turn| turn.turn),
                )
                .await;
            let result = match result {
                Ok(receipt) => receipt,
                Err(error) => {
                    self.states.close(&id.to_string());
                    tracing::warn!(
                        %id,
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not confirm a peer terminal receipt"
                    );
                    return Ok(true);
                }
            };
            if !matches!(
                result,
                SessionMessageReceipt::Observing | SessionMessageReceipt::OpeningUnconfirmed { .. }
            ) {
                self.states.close(&id.to_string());
            }
            match result {
                SessionMessageReceipt::Observing => return Ok(false),
                SessionMessageReceipt::Unconfirmed => return Ok(true),
                SessionMessageReceipt::Awaiting(changed) => {
                    changes.push(changed);
                    return Ok(true);
                }
                SessionMessageReceipt::OpeningUnconfirmed { .. } => {
                    // An immediate observation and later evidence use the same ordered path.
                    if let Some(reading) = result.reading(id.to_string(), true) {
                        self.publish(reading);
                    }
                    return Ok(false);
                }
                SessionMessageReceipt::Absent if latest.terminal_turn.is_some() => return Ok(true),
                SessionMessageReceipt::Absent => (State::NotDelivered, None),
                SessionMessageReceipt::Delivered { turn_record } => {
                    if let Some(record) = &turn_record {
                        let verified = terminal_turn(&latest, record)?;
                        if latest
                            .terminal_turn
                            .as_ref()
                            .is_some_and(|observed| observed != &verified.as_record())
                        {
                            return Err(SessionSendError::Denied);
                        }
                    }
                    (State::Delivered, turn_record)
                }
            }
        };
        self.write_private(vec![
            super::peers::progress(&id.to_string(), true, Some(state), record.as_deref())
                .map_err(super::encode)?,
        ])
        .await?;
        Ok(false)
    }
    pub(super) async fn original(
        &self,
        row: &Delivery,
    ) -> Result<SessionMessageUpdatedPayload, SessionSendError> {
        let local = row.local;
        let id = row.binding.route.message_id.to_string();
        let (_, send) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                read_message_receipt(reader, local, &id).map_err(SessionSendError::from)
            })
            .await?
            .ok_or(SessionSendError::Denied)?;
        let (source, target) = if row.binding.outgoing {
            (local, row.binding.peer)
        } else {
            (row.binding.peer, local)
        };
        if send.target_session_id != target || send.source_session_id != source.text().as_str() {
            return Err(SessionSendError::Denied);
        }
        Ok(send)
    }

    pub(super) async fn owner_receipt(
        &self,
        row: &Delivery,
    ) -> Result<PeerReceipt, SessionSendError> {
        if let Some(state) = row.terminal_state {
            let end = if row.finished
                && matches!(state, State::Delivered | State::Replied)
                && let Some(turn) = &row.terminal_turn
            {
                let terminal = terminal_turn(row, turn)?;
                let end = self
                    .directory
                    .providers
                    .lookup(&terminal.provider)?
                    .wait_for_terminal_turn(row.local, terminal)
                    .await?;
                Some(end.ok_or(SessionSendError::Denied)?)
            } else {
                None
            };
            let state = if matches!(end, Some(SessionWaitEnd::Finished { .. })) {
                State::Replied
            } else {
                state
            };
            let reason = (state == State::NotDelivered)
                .then(|| "The provider could not confirm delivery.".to_owned());
            return Ok(PeerReceipt::Recorded {
                state,
                finished: row.finished,
                turn: None,
                reason,
                end,
            });
        }
        let send = self.original(row).await?;
        let end = if send.state == State::Replied {
            match (send.receiver_run_id, &send.reason) {
                (Some(_), Some(notice)) => Some(SessionWaitEnd::Failed {
                    notice: notice.clone(),
                }),
                (Some(run), None) => self.exact_outcome(row, run, send.clone()).await?,
                (None, _) => None,
            }
        } else if row.finished
            && send.state == State::Delivered
            && !send.starts_turn
            && self
                .lost_opening(row.local, row.binding.route.message_id)
                .await?
        {
            Some(SessionWaitEnd::NotFound {})
        } else {
            None
        };
        Ok(PeerReceipt::Recorded {
            state: send.state,
            finished: row.finished,
            turn: match (send.receiver_run_id, send.receiver_turn_number) {
                (Some(run_id), Some(turn_number))
                    if !row.finished && send.starts_turn && send.state == State::Delivered =>
                {
                    Some(PeerTurn {
                        message_id: row.binding.route.message_id,
                        run_id,
                        turn_number,
                    })
                }
                _ => None,
            },
            reason: send.reason,
            end,
        })
    }

    async fn exact_outcome(
        &self,
        row: &Delivery,
        run: RunId,
        send: SessionMessageUpdatedPayload,
    ) -> Result<Option<SessionWaitEnd>, SessionSendError> {
        let session = row.local;
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let Some((_, turn)) =
                    receiver_opening(reader, &send, bound)?.filter(|(opening, _)| *opening == run)
                else {
                    return Ok(Some(SessionWaitEnd::NotFound {}));
                };
                let answer = read_run_final_message(reader, &session, run, Some(turn), bound)?;
                Ok(Some(SessionWaitEnd::Finished {
                    answer: answer.unwrap_or_default(),
                }))
            })
            .await
    }
}
