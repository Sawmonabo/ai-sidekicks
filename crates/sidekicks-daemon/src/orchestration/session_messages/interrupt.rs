//! A person's interrupt follows the displayed exchange once. A tool may interrupt only the
//! turn its own send started. Both paths use the normal versioned intervention and run queue.

use sidekicks_agent::tools::session::stop::SessionStopResult;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::children::{SessionInterruptOutcome, stop_failure_reason};
use sidekicks_contracts::run::events::{DaemonInterventionActor, InterventionActor};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::intervention::{
    AgentRunInterveneRequest, AgentRunInterveneResponse, InterruptScope, InterventionId,
    InterventionInterruptRequest,
};
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::messaging::{SessionExchangeEndedPayload, SessionMessageState};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::session_messages::EventGrant;
use sidekicks_session::interventions::mint_client_key;
use sidekicks_session::interventions::service::{
    InterruptAdmission, InterventionError, InterventionReceipt, InterventionService,
};
use sidekicks_session::messaging::SessionMessagingError;
use sidekicks_session::messaging::exchanges::{ExchangePeer, exchanges_of};
use sidekicks_session::messaging::paused_queue::{
    HeldMessage, MessageSource, delivered_statement, held_for,
};
use sidekicks_session::messaging::webhooks::Subscription;
use sidekicks_session::queue_store::QueueItemReader;
use sidekicks_session::run::read::{RunStateReader, safe_run_version};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventLinkage,
};

use super::SessionMessageService;
use super::paused::{MessageAppend, ReceiverEvent};
use super::send::SessionSendError;
use super::states::{SendContext, StopOrigin, StopOrigins};

// A withdrawal closes an existing delivery without adding another copy of the body.
const WITHDRAWAL: ReceiverEvent = ReceiverEvent {
    run_id: None,
    already_recorded: true,
};

// Capture before the interrupt. By the time a peer answers, this run can have another turn.
#[derive(Clone, Copy, PartialEq, Eq)]
struct InterruptedRun {
    run_id: RunId,
    version: SafeInt<0>,
    turn_number: Option<SafeInt<1>>,
}

#[derive(Clone, Copy)]
enum InterruptSource {
    Tool,
    // The original lead's intervention id is unique, including across devices and restarts.
    Exchange(InterventionId),
    Everything,
}

struct LeadTarget {
    session: SessionId,
    run: InterruptedRun,
    peer: Option<PeerTarget>,
}

impl InterruptedRun {
    fn lead(reader: &rusqlite::Connection, session: SessionId) -> rusqlite::Result<Option<Self>> {
        let Some(lead) = QueueItemReader::new(reader).read_current_lead_run(&session)? else {
            return Ok(None);
        };
        if lead.state == RunState::Queued || lead.state.is_terminal() {
            return Ok(None);
        }
        let runs = RunStateReader::new(reader);
        let Some(run) = runs.read_run(&lead.run_id)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            run_id: lead.run_id,
            version: safe_run_version(run.version),
            turn_number: runs.read_open_turn(&lead.run_id)?,
        }))
    }

    fn scope(self, peer: Option<&ExchangePeer>) -> InterruptScope {
        InterruptScope {
            turn_number: self.turn_number,
            exchange_event_id: peer.map(|peer| peer.latest_event_id.clone()),
        }
    }

    fn request(self, source: InterruptSource) -> AgentRunInterveneRequest {
        let target_run_id = self.run_id;
        let expected_run_version = self.version;
        let client_idempotency_key = match source {
            InterruptSource::Exchange(id) => {
                ClientUuid::new(id.to_string()).expect("the original intervention has a UUID")
            }
            InterruptSource::Everything | InterruptSource::Tool => mint_client_key(),
        };
        AgentRunInterveneRequest::Interrupt(if matches!(source, InterruptSource::Everything) {
            InterventionInterruptRequest::ReturnToDraft {
                exchange_event_id: None,
                target_run_id,
                expected_run_version,
                client_idempotency_key,
                reason: None,
                deliver_first: None,
            }
        } else {
            InterventionInterruptRequest::NextTurn {
                exchange_event_id: None,
                target_run_id,
                expected_run_version,
                client_idempotency_key,
                reason: None,
                deliver_first: None,
            }
        })
    }
}

struct PeerTarget {
    exchange: ExchangePeer,
    run: Option<InterruptedRun>,
}

impl PeerTarget {
    fn read(reader: &rusqlite::Connection, exchange: ExchangePeer) -> rusqlite::Result<Self> {
        let run = InterruptedRun::lead(reader, exchange.peer_session_id)?;
        Ok(Self { exchange, run })
    }
}

impl SessionMessageService {
    /// Stop only the still-current lead turn started by this tool's caller.
    pub(crate) async fn stop(
        &self,
        target: SessionId,
        origins: StopOrigins,
        name: String,
        cancel: AppendCancellation,
    ) -> Result<SessionStopResult, SessionSendError> {
        let Some(live) = self.interrupt_target(target).await? else {
            return Ok(SessionStopResult::Idle { name });
        };
        match self
            .states
            .stop_origin(&origins, target, live.run_id, live.turn_number)
        {
            StopOrigin::Original => {}
            StopOrigin::Changed => return Err(SessionSendError::Denied),
            StopOrigin::OtherSession => return Ok(SessionStopResult::StartedBySession { name }),
            StopOrigin::Person => return Ok(SessionStopResult::StartedByPerson { name }),
        }
        let owner = self.own.clone();
        let cancel = cancel.requiring(move || {
            owner.upgrade().is_some_and(|service| {
                service
                    .states
                    .stop_origin(&origins, target, live.run_id, live.turn_number)
                    == StopOrigin::Original
            })
        });
        let stopped = self
            .interrupt_run(
                live.request(InterruptSource::Tool),
                InterruptAdmission::Tool {
                    scope: live.scope(None),
                    cancel,
                },
                InterventionActor::Daemon(DaemonInterventionActor::Value),
            )
            .await?;
        Ok(if stopped {
            SessionStopResult::Stopped { name }
        } else {
            SessionStopResult::Idle { name }
        })
    }

    /// Apply an IPC intervention, following only a current lead's ordinary interrupt.
    pub(crate) async fn intervene(
        &self,
        interventions: &InterventionService,
        request: AgentRunInterveneRequest,
        actor: InterventionActor,
    ) -> Result<InterventionReceipt, HandlerError> {
        let target = self.lead_target(&request).await.map_err(handler_error)?;
        let _gates = if let Some(LeadTarget {
            session,
            peer: Some(peer),
            ..
        }) = &target
        {
            Some(
                self.deliveries
                    .acquire_all([*session, peer.exchange.peer_session_id])
                    .await,
            )
        } else {
            None
        };
        // A retry answers from the original row, even if a new peer has appeared meanwhile.
        // Only the first live caller can complete the peer action from its own snapshot.
        let scope = target
            .as_ref()
            .map(|selected| InterruptAdmission::Selected(selected.run.scope(None)));
        let receipt = interventions
            .apply_intervention(request, actor.clone(), scope)
            .await?;
        if receipt.applied_interrupt.is_some()
            && let Some(target) = &target
        {
            let _sender = if target.peer.is_none() {
                Some(self.deliveries.acquire(target.session).await)
            } else {
                None
            };
            self.cancel_outbound(target.session, Some(target.run.run_id))
                .await
                .map_err(handler_error)?;
        }
        if let Some(id) = receipt.applied_interrupt
            && let Some(LeadTarget {
                session,
                run,
                peer: Some(peer),
            }) = target
        {
            self.interrupt_peer(
                session,
                Some(run),
                peer,
                actor,
                InterruptSource::Exchange(id),
            )
            .await
            .map_err(handler_error)?;
        }
        Ok(receipt)
    }

    async fn lead_target(
        &self,
        request: &AgentRunInterveneRequest,
    ) -> Result<Option<LeadTarget>, SessionSendError> {
        let (run_id, version, event_id) = match request {
            AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::NextTurn {
                target_run_id,
                expected_run_version,
                exchange_event_id,
                deliver_first: None,
                ..
            }) => (
                *target_run_id,
                *expected_run_version,
                exchange_event_id.clone(),
            ),
            AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::ReturnToDraft {
                target_run_id,
                expected_run_version,
                ..
            }) => (*target_run_id, *expected_run_version, None),
            // Send now and retry have their own guards and never reach an exchange.
            AgentRunInterveneRequest::Interrupt(InterventionInterruptRequest::NextTurn {
                deliver_first: Some(_),
                ..
            })
            | AgentRunInterveneRequest::FasterModelRetry { .. } => return Ok(None),
        };
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let runs = RunStateReader::new(&snapshot);
                let Some(parentage) = runs.read_run_parentage(&run_id)? else {
                    return Ok(None);
                };
                if parentage.parent_run_id.is_some() {
                    return Ok(None);
                }
                let session = parentage.session_id;
                let run = InterruptedRun {
                    run_id,
                    version,
                    turn_number: runs.read_open_turn(&run_id)?,
                };
                let peer = if let Some(event_id) = event_id {
                    exchanges_of(&snapshot, session, false)?
                        .pop()
                        .filter(|peer| peer.latest_event_id == event_id)
                        .map(|peer| PeerTarget::read(&snapshot, peer))
                        .transpose()?
                } else {
                    None
                };
                snapshot.commit()?;
                Ok(Some(LeadTarget { session, run, peer }))
            })
            .await
    }

    /// Stop the lead and all of its direct exchange peers. Each failure belongs to one row.
    pub(crate) async fn interrupt_everything(
        &self,
        session: SessionId,
        actor: InterventionActor,
    ) -> Result<Vec<SessionInterruptOutcome>, SessionSendError> {
        let (target, peers) = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let target = InterruptedRun::lead(&snapshot, session)?;
                let peers = exchanges_of(&snapshot, session, true)?
                    .into_iter()
                    .map(|peer| PeerTarget::read(&snapshot, peer))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                snapshot.commit()?;
                Ok::<_, SessionSendError>((target, peers))
            })
            .await?;
        let gates = self
            .deliveries
            .acquire_all(
                std::iter::once(session)
                    .chain(peers.iter().map(|peer| peer.exchange.peer_session_id)),
            )
            .await;
        let lead = self
            .interrupt_current(
                session,
                target,
                actor.clone(),
                InterruptSource::Everything,
                None,
            )
            .await;
        let run = lead.as_ref().ok().copied().flatten();
        if lead.is_ok() {
            self.cancel_outbound(session, None).await?;
        }
        let mut outcomes = vec![interrupt_outcome(session, lead.err())];
        for peer in peers {
            let session_id = peer.exchange.peer_session_id;
            let result = self
                .interrupt_peer(
                    session,
                    run,
                    peer,
                    actor.clone(),
                    InterruptSource::Everything,
                )
                .await;
            outcomes.push(interrupt_outcome(session_id, result.err()));
        }
        drop(gates);
        Ok(outcomes)
    }

    async fn interrupt_target(
        &self,
        session: SessionId,
    ) -> Result<Option<InterruptedRun>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let run = InterruptedRun::lead(&snapshot, session)?;
                snapshot.commit()?;
                Ok::<_, SessionSendError>(run)
            })
            .await
    }

    async fn interrupt_current(
        &self,
        session: SessionId,
        target: Option<InterruptedRun>,
        actor: InterventionActor,
        source: InterruptSource,
        peer: Option<&ExchangePeer>,
    ) -> Result<Option<InterruptedRun>, SessionSendError> {
        let Some(run) = target else {
            return Ok(None);
        };
        if self.interrupt_target(session).await? != target
            || !self
                .interrupt_run(
                    run.request(source),
                    InterruptAdmission::Selected(run.scope(peer)),
                    actor,
                )
                .await?
        {
            return Ok(None);
        }
        Ok(target)
    }

    // False means the target had already ended. No later turn was interrupted.
    async fn interrupt_run(
        &self,
        request: AgentRunInterveneRequest,
        scope: InterruptAdmission,
        actor: InterventionActor,
    ) -> Result<bool, SessionSendError> {
        let interventions = self
            .interventions
            .upgrade()
            .ok_or_else(|| SessionSendError::Internal("the daemon has stopped".into()))?;
        let response = match interventions
            .apply_intervention(request, actor, Some(scope))
            .await
            .map(|receipt| receipt.answer)
        {
            Err(InterventionError::Append(SessionEventAppendError::Append(
                EventAppendError::Canceled,
            ))) => return Err(SessionSendError::Denied),
            Err(InterventionError::Refused(error))
                if error.code == RefusalCode::AgentRunNotFound =>
            {
                return Ok(false);
            }
            Err(error) => return Err(SessionSendError::Internal(Box::new(error))),
            Ok(
                AgentRunInterveneResponse::Expired {
                    run_ended: true, ..
                }
                | AgentRunInterveneResponse::Rejected {
                    run_ended: true, ..
                },
            ) => return Ok(false),
            Ok(response) => response,
        };
        interrupt_result(&response)
            .map(|()| true)
            .map_err(|reason| SessionSendError::Refused(reason.to_owned()))
    }

    async fn interrupt_peer(
        &self,
        session: SessionId,
        run: Option<InterruptedRun>,
        target: PeerTarget,
        actor: InterventionActor,
        source: InterruptSource,
    ) -> Result<(), SessionSendError> {
        let PeerTarget {
            exchange: peer,
            run: selected,
        } = target;
        let other = peer.peer_session_id;
        let check = peer.clone();
        let ordinary = matches!(source, InterruptSource::Exchange(_));
        let current = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                if ordinary {
                    // While acquiring the gates the list may have switched to a different pair.
                    Ok::<_, SessionSendError>(
                        exchanges_of(reader, session, false)?
                            .pop()
                            .is_some_and(|displayed| {
                                displayed.latest_event_id == check.latest_event_id
                            }),
                    )
                } else {
                    Ok(check.is_current(reader, session)?)
                }
            })
            .await?;
        if !current {
            return Ok(());
        }
        let peer_run = self
            .interrupt_current(other, selected, actor, source, Some(&peer))
            .await;
        let end = peer.end_statement(session);
        let check = peer.clone();
        let held = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                if !check.is_current(reader, session)? {
                    return Ok::<_, SessionSendError>(None);
                }
                Ok(Some(held_for(
                    reader,
                    session,
                    Some(MessageSource::Hosted(other)),
                )?))
            })
            .await?;
        let Some(held) = held else {
            return peer_run.map(|_| ());
        };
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
        events[0].1.transactional_prelude.push(end);
        self.discard(held, events, None, "The exchange was interrupted.")
            .await?;
        self.list_feed.refresh([session, other]);
        peer_run.map(|_| ())
    }

    async fn held_messages(
        &self,
        session: SessionId,
        peer: Option<MessageSource>,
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
        self.cancel_outbound(session, None).await?;
        self.states.forget_remote_owner(session);
        self.discard(held, Vec::new(), Some(session), "The session was deleted.")
            .await
    }

    /// Cancel only work still in the daemon queue. A previously dispatched message
    /// might already have arrived. Its existing provider receipt remains authoritative.
    pub(super) async fn withdraw_events(
        &self,
        session: SessionId,
        grant: EventGrant,
    ) -> Result<(), SessionSendError> {
        let mut withdrawal = match grant {
            EventGrant::Webhook(id) => vec![Subscription::revoke(session, id)],
            EventGrant::RequestWatch(_) => Vec::new(),
        };
        let source = MessageSource::Event(grant);
        let pending = self.held_messages(session, Some(source)).await?;
        let mut events = Vec::new();
        for held in pending.into_iter().filter(|held| {
            held.source == source
                && held.send.target_session_id == session
                && !held.handed_over
                && held.attempts == 0
        }) {
            let mut send = held.send.clone();
            send.state = SessionMessageState::NotDelivered;
            send.reason = Some(
                match grant {
                    EventGrant::Webhook(_) => "This webhook was removed.",
                    EventGrant::RequestWatch(_) => "Follow-up stopped",
                }
                .into(),
            );
            let mut changes = self.delivery_events(&send, false, false, Some(WITHDRAWAL))?;
            withdrawal.push(delivered_statement(&held));
            events.append(&mut changes);
        }
        if let Some((_, options)) = events.first_mut() {
            options.transactional_prelude.extend(withdrawal);
            self.log
                .append_together(events)
                .await
                .map_err(SessionEventAppendError::from)?;
            self.list_feed.refresh([session]);
        } else if !withdrawal.is_empty() {
            self.writer
                .write(withdrawal)
                .await
                .map_err(SessionMessagingError::from)?;
        }
        Ok(())
    }

    async fn discard(
        &self,
        held: Vec<HeldMessage>,
        mut events: Vec<MessageAppend>,
        purged: Option<SessionId>,
        reason: &str,
    ) -> Result<(), SessionSendError> {
        for message in &held {
            let received = if matches!(message.source, MessageSource::Remote(_)) {
                let id =
                    sidekicks_contracts::run::queue::QueueItemId::new(&message.send.message_id)
                        .map_err(|e| SessionSendError::Internal(Box::new(e)))?;
                self.delivery(id)
                    .await?
                    .is_some_and(|row| !row.binding.outgoing && !row.finished)
            } else {
                false
            };
            if message.send.state == SessionMessageState::Delivered {
                // A turn we interrupt may have already read the message. End only the reply.
                if let Some((_, options)) = events.first_mut() {
                    if received {
                        options.transactional_prelude.push(
                            sidekicks_session::messaging::peers::progress(
                                &message.send.message_id,
                                true,
                                None,
                                None,
                            )
                            .map_err(|error| SessionSendError::Internal(Box::new(error)))?,
                        );
                    }
                    options
                        .transactional_prelude
                        .push(delivered_statement(message));
                }
                continue;
            }
            let context = SendContext::restored(message.source, &message.send);
            let sender = matches!(context.source, MessageSource::Hosted(id) if purged != Some(id));
            let receiver = !context.is_terminal_target && purged != Some(context.target_session_id);
            let mut send = message.send.clone();
            send.state = SessionMessageState::NotDelivered;
            send.reason = Some(reason.to_owned());
            let mut updates =
                self.delivery_events(&send, sender, false, receiver.then_some(WITHDRAWAL))?;
            // A purge with no surviving local side deletes the queue row with the session.
            if let Some((_, options)) = updates.first_mut() {
                options
                    .transactional_prelude
                    .push(delivered_statement(message));
                if received {
                    options
                        .transactional_prelude
                        .push(super::peers::progress(&send)?);
                }
                if sender {
                    options
                        .transactional_prelude
                        .extend(Self::sender_notice(&context, &send));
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
        if held
            .iter()
            .any(|item| matches!(item.source, MessageSource::Remote(_)))
        {
            self.receipt_changed();
        }
        for message in held {
            let context = SendContext::restored(message.source, &message.send);
            self.states.close(&message.send.message_id);
            if matches!(context.source, MessageSource::Hosted(id) if purged != Some(id)) {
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
                SessionSendError::Directory(_)
                | SessionSendError::Staging(_)
                | SessionSendError::Driver(_)
                | SessionSendError::Messaging(_)
                | SessionSendError::Event(_)
                | SessionSendError::Draft(_)
                | SessionSendError::Query(_)
                | SessionSendError::Read(_)
                | SessionSendError::Internal(_)
                | SessionSendError::RequestRefresh(_)
                | SessionSendError::Denied => "",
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
