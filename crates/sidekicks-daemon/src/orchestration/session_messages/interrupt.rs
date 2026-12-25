//! A person's interrupt follows the displayed exchange once. A tool may interrupt only the
//! turn its own send started. Both paths use the normal versioned intervention and run queue.

use sidekicks_agent::tools::session::stop::SessionStopResult;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::run::children::{SessionInterruptOutcome, stop_failure_reason};
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, AgentRunInterveneResponse, InterventionInterruptRequest,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionExchangeEndedPayload, SessionMessageState};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::messaging::exchanges::{ExchangePeer, end_exchange_statement, exchanges_of};
use sidekicks_session::messaging::paused_queue::{HeldMessage, delivered_statement, held_for};
use sidekicks_session::run::read::{LiveRun, RunStateReader, safe_run_version};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventLinkage,
};

use super::SessionMessageService;
use super::paused::{MessageAppend, restored_context};
use super::send::SessionSendError;

// Capture before the interrupt. By the time a peer answers, this run can have another turn.
#[derive(Clone, Copy)]
struct InterruptedRun {
    run_id: RunId,
    turn_number: Option<SafeInt<1>>,
}

impl SessionMessageService {
    /// Stop only the still-current lead turn started by this tool's caller.
    pub(crate) async fn stop(
        &self,
        target: SessionId,
        caller: SessionId,
        name: String,
    ) -> Result<SessionStopResult, SessionSendError> {
        let Some(live) = self.lead_run(target).await? else {
            return Ok(SessionStopResult::Idle { name });
        };
        if self.states.started_by(target, caller) != Some(live.run_id) {
            return Ok(if self.states.started_by_session(target, live.run_id) {
                SessionStopResult::StartedBySession { name }
            } else {
                SessionStopResult::StartedByPerson { name }
            });
        }
        self.interrupt_run(
            &live,
            InterventionActor::Daemon(DaemonInterventionActor::Value),
        )
        .await?;
        Ok(SessionStopResult::Stopped { name })
    }

    /// Apply an IPC intervention, following only a current lead's ordinary interrupt.
    pub(crate) async fn intervene(
        &self,
        interventions: &InterventionService,
        request: AgentRunInterveneRequest,
        actor: InterventionActor,
    ) -> Result<AgentRunInterveneResponse, HandlerError> {
        let mut exchange = self
            .current_exchange(&request)
            .await
            .map_err(handler_error)?;
        let _gates = if let Some((session, _, peer)) = &exchange {
            let gates = self
                .deliveries
                .acquire_all([*session, peer.peer_session_id])
                .await;
            // A retry arriving during the first interrupt must not stop a later turn.
            let current = self
                .current_exchange(&request)
                .await
                .map_err(handler_error)?;
            exchange =
                current.filter(|(_, _, current)| current.peer_session_id == peer.peer_session_id);
            Some(gates)
        } else {
            None
        };
        let response = interventions
            .apply_intervention(request, actor.clone())
            .await?;
        if let Some((session, run, peer)) = exchange
            && interrupt_result(&response).is_ok()
        {
            self.interrupt_peer(session, Some(run), peer, actor)
                .await
                .map_err(handler_error)?;
        }
        Ok(response)
    }

    async fn current_exchange(
        &self,
        request: &AgentRunInterveneRequest,
    ) -> Result<Option<(SessionId, InterruptedRun, ExchangePeer)>, SessionSendError> {
        let AgentRunInterveneRequest::Interrupt(
            InterventionInterruptRequest::NextTurn {
                target_run_id,
                expected_run_version,
                deliver_first: None,
                ..
            }
            | InterventionInterruptRequest::ReturnToDraft {
                target_run_id,
                expected_run_version,
                ..
            },
        ) = request
        else {
            return Ok(None);
        };
        let run_id = *target_run_id;
        let expected = *expected_run_version;
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let runs = RunStateReader::new(reader);
                let Some(run) = runs.read_run(&run_id)? else {
                    return Ok(None);
                };
                if run.state.is_terminal()
                    || safe_run_version(run.version) != expected
                    || runs
                        .read_run_parentage(&run_id)?
                        .is_none_or(|run| run.parent_run_id.is_some())
                {
                    return Ok(None);
                }
                let Some(peer) = exchanges_of(reader, run.session_id, false)?.pop() else {
                    return Ok(None);
                };
                let target = InterruptedRun {
                    run_id,
                    turn_number: runs.read_open_turn(&run_id)?,
                };
                Ok(Some((run.session_id, target, peer)))
            })
            .await
    }

    /// Stop the lead and all of its direct exchange peers. Each failure belongs to one row.
    pub(crate) async fn interrupt_everything(
        &self,
        session: SessionId,
        actor: InterventionActor,
    ) -> Result<Vec<SessionInterruptOutcome>, SessionSendError> {
        let peers = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                exchanges_of(reader, session, true).map_err(SessionSendError::from)
            })
            .await?;
        let gates = self
            .deliveries
            .acquire_all(
                std::iter::once(session).chain(peers.iter().map(|peer| peer.peer_session_id)),
            )
            .await;
        let lead = self.interrupt_current(session, actor.clone()).await;
        let run = lead.as_ref().ok().copied().flatten();
        let mut outcomes = vec![interrupt_outcome(session, lead.err())];
        for peer in peers {
            let session_id = peer.peer_session_id;
            let result = self.interrupt_peer(session, run, peer, actor.clone()).await;
            outcomes.push(interrupt_outcome(session_id, result.err()));
        }
        drop(gates);
        Ok(outcomes)
    }

    async fn interrupt_current(
        &self,
        session: SessionId,
        actor: InterventionActor,
    ) -> Result<Option<InterruptedRun>, SessionSendError> {
        let Some(live) = self.lead_run(session).await? else {
            return Ok(None);
        };
        let run_id = live.run_id;
        let turn_number = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                RunStateReader::new(reader)
                    .read_open_turn(&run_id)
                    .map_err(SessionSendError::from)
            })
            .await?;
        self.interrupt_run(&live, actor).await?;
        Ok(Some(InterruptedRun {
            run_id,
            turn_number,
        }))
    }

    async fn interrupt_run(
        &self,
        live: &LiveRun,
        actor: InterventionActor,
    ) -> Result<(), SessionSendError> {
        let interventions = self
            .interventions
            .upgrade()
            .ok_or_else(|| SessionSendError::Internal("the daemon has stopped".into()))?;
        let request = AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::NextTurn {
            target_run_id: live.run_id,
            expected_run_version: safe_run_version(live.run.version),
            client_idempotency_key: mint_client_key(),
            reason: None,
            deliver_first: None,
        });
        let response = interventions
            .apply_intervention(request, actor)
            .await
            .map_err(|error| SessionSendError::Internal(Box::new(error)))?;
        interrupt_result(&response).map_err(|reason| SessionSendError::Refused(reason.to_owned()))
    }

    async fn interrupt_peer(
        &self,
        session: SessionId,
        run: Option<InterruptedRun>,
        peer: ExchangePeer,
        actor: InterventionActor,
    ) -> Result<(), SessionSendError> {
        let other = peer.peer_session_id;
        let peer_run = self.interrupt_current(other, actor).await;
        let held = self.held_messages(session, Some(other)).await?;
        let count = SafeInt::new(
            held.iter()
                .filter(|message| message.send.state != SessionMessageState::Delivered)
                .count() as u64,
        )
        .expect("a stored queue length is a safe integer");
        let mut events = Vec::new();
        for (here, there, name, run) in [
            (session, other, peer.peer_name, run),
            (
                other,
                session,
                peer.session_name,
                peer_run.as_ref().ok().copied().flatten(),
            ),
        ] {
            let event = SessionEvent::SessionExchangeEnded(SessionExchangeEndedPayload {
                peer_session_id: there,
                peer_name: name,
                undelivered_message_count: count,
                run_id: run.map(|target| target.run_id),
                turn_number: run.and_then(|target| target.turn_number),
            });
            let draft = SessionEventDraft::of_session(here, &event)?;
            events.push(
                self.appender
                    .envelope_of(draft, SessionEventLinkage::default())?,
            );
        }
        events[0]
            .1
            .transactional_prelude
            .push(end_exchange_statement(session, other));
        self.discard(held, events, None, "The exchange was interrupted.")
            .await?;
        self.list_feed.refresh([session, other]);
        peer_run.map(|_| ())
    }

    async fn held_messages(
        &self,
        session: SessionId,
        peer: Option<SessionId>,
    ) -> Result<Vec<HeldMessage>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                held_for(reader, session, peer).map_err(SessionSendError::from)
            })
            .await
    }

    /// The purge holds the delivery gate before marking the session unavailable.
    pub(crate) async fn discard_for_purge(
        &self,
        session: SessionId,
    ) -> Result<(), SessionSendError> {
        let held = self.held_messages(session, None).await?;
        self.cancel_calls(session);
        self.discard(held, Vec::new(), Some(session), "The session was deleted.")
            .await
    }

    async fn discard(
        &self,
        held: Vec<HeldMessage>,
        mut events: Vec<MessageAppend>,
        purged: Option<SessionId>,
        reason: &str,
    ) -> Result<(), SessionSendError> {
        for message in &held {
            if message.send.state == SessionMessageState::Delivered {
                // A turn we interrupt may have already read the message. End only the reply.
                if let Some((_, options)) = events.first_mut() {
                    options
                        .transactional_prelude
                        .push(delivered_statement(message));
                }
                continue;
            }
            let context = restored_context(message.source_session_id, &message.send);
            let sender = !context.is_terminal_caller && purged != Some(context.sender_session_id);
            let receiver = !context.is_terminal_target && purged != Some(context.target_session_id);
            let mut send = message.send.clone();
            send.state = SessionMessageState::NotDelivered;
            send.reason = Some(reason.to_owned());
            let mut updates = self.delivery_events(&send, sender, receiver, false, None)?;
            // A purge with no surviving local side deletes the queue row with the session.
            if let Some((_, options)) = updates.first_mut() {
                options
                    .transactional_prelude
                    .push(delivered_statement(message));
                if sender {
                    options.transactional_prelude.extend(Self::sender_notice(
                        &context,
                        send.state,
                        Some(reason),
                    ));
                }
                events.extend(updates);
            }
        }
        if !events.is_empty() {
            self.log
                .append_together(events)
                .await
                .map_err(SessionEventAppendError::from)?;
        }
        for message in held {
            let context = restored_context(message.source_session_id, &message.send);
            self.states.close(&message.send.message_id);
            if !context.is_terminal_caller && purged != Some(context.sender_session_id) {
                let delivered = message.send.state == SessionMessageState::Delivered;
                self.publish_progress(
                    &context,
                    if delivered {
                        SessionMessageState::Delivered
                    } else {
                        SessionMessageState::NotDelivered
                    },
                    (!delivered).then(|| reason.to_owned()),
                    delivered,
                    false,
                );
                if purged.is_none() {
                    self.drop_wait(&message.send.message_id, &context).await?;
                }
            }
        }
        Ok(())
    }
}

fn interrupt_outcome(
    session_id: SessionId,
    error: Option<SessionSendError>,
) -> SessionInterruptOutcome {
    SessionInterruptOutcome {
        session_id,
        failure: error.map(|error| {
            stop_failure_reason(match &error {
                SessionSendError::Refused(reason) => reason,
                SessionSendError::Provider(refusal) => refusal.code.as_str(),
                _ => "",
            })
        }),
    }
}

fn handler_error(error: SessionSendError) -> HandlerError {
    HandlerError::Internal(Box::new(error))
}

fn interrupt_result(response: &AgentRunInterveneResponse) -> Result<(), &str> {
    match response {
        AgentRunInterveneResponse::Applied { .. } | AgentRunInterveneResponse::Degraded { .. } => {
            Ok(())
        }
        AgentRunInterveneResponse::Rejected {
            rejection_reason, ..
        } => Err(rejection_reason.as_str()),
        AgentRunInterveneResponse::Failed { failure_reason, .. } => Err(failure_reason.as_str()),
        AgentRunInterveneResponse::Requested { .. }
        | AgentRunInterveneResponse::Accepted { .. }
        | AgentRunInterveneResponse::Expired { .. } => {
            Err("The provider did not confirm the stop.")
        }
    }
}
