//! Read the original event and the exact turn it opened. An index entry
//! never supplies message text or authorizes a read of the latest turn.
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::peer::stop::PeerTurn;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_messages::TerminalTurn;
use sidekicks_session::agent_tree::read::head::read_run_final_message;
use sidekicks_session::messaging::paused_queue::read_message_receipt;
use sidekicks_store::events::session::read::session_read_bound;

use super::super::waits::read_outcome;
use super::{
    Delivery, PeerReceipt, ReadLength, SessionMessageService, SessionMessageUpdatedPayload,
    SessionSendError, SessionWaitEnd, State,
};

impl SessionMessageService {
    /// Only a recorded terminal turn can supply the answer after a restart.
    /// Never hand off a second time to compensate for a lost terminal receipt.
    pub(super) async fn resume_terminal_receipt(
        &self,
        row: &Delivery,
    ) -> Result<(), SessionSendError> {
        let id = row.binding.route.message_id;
        let _hold = self.deliveries.acquire(row.local).await;
        if self.states.context(&id.to_string()).is_some() {
            return Ok(());
        }
        let Some(latest) = self.delivery(id).await? else {
            return Ok(());
        };
        if latest.finished {
            return Ok(());
        }
        let state = if latest.terminal_turn.is_some() {
            State::Delivered
        } else {
            State::NotDelivered
        };
        self.write_private(vec![
            super::peers::progress(
                &id.to_string(),
                true,
                Some(state),
                latest.terminal_turn.as_deref(),
            )
            .map_err(super::encode)?,
        ])
        .await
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
                let terminal: TerminalTurn = serde_json::from_str(turn).map_err(super::encode)?;
                if terminal.reference != row.local {
                    return Err(SessionSendError::Denied);
                }
                let end = self
                    .directory
                    .providers
                    .lookup(&terminal.provider)?
                    .wait_for_terminal_turn(row.local.to_string(), Some(turn.clone()))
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
                (Some(run), None) => {
                    self.exact_outcome(row, run, send.receiver_turn_number)
                        .await?
                }
                (None, _) => None,
            }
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
        turn: Option<SafeInt<1>>,
    ) -> Result<Option<SessionWaitEnd>, SessionSendError> {
        let session = row.local;
        let bound = session_read_bound(&*self.directory.read_damaged_from_sequence, &session, None);
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                if let Some(turn) = turn {
                    // A provider can confirm the answer before its run finishes.
                    // A later turn on the same run cannot supply its words.
                    let answer = read_run_final_message(reader, &session, run, Some(turn), bound)?;
                    Ok(Some(SessionWaitEnd::Finished {
                        answer: answer.unwrap_or_default(),
                    }))
                } else {
                    let (_, end) = read_outcome(reader, session, bound, Some(run), false)?;
                    Ok(end)
                }
            })
            .await
    }
}
