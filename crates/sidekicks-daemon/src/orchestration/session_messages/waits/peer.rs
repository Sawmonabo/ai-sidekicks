//! Only the caller keeps a wait. The remote owner returns a pinned position
//! before registration and answers a cancellable read on that position.

use sidekicks_client::error::ClientError;
use sidekicks_contracts::session::peer::SessionPeerWait;
use sidekicks_contracts::session::peer::wait::{PeerWaitRequest, PeerWaitResponse, PeerWaitTurn};
use sidekicks_provider::driver::import::terminal::{TurnPosition, turn_key};
use sidekicks_session::messaging::waits::PeerWait;

use super::{SessionId, SessionMessageService, SessionSendError, SessionWaitEnd};
use crate::orchestration::session_directory::reported::scoped_id;
use crate::orchestration::session_messages::peers::Endpoint;
use crate::remote::relay::client::State;

const ACCESS_ENDED: &str = "Access to the other computer ended.";

impl SessionMessageService {
    /// Verify the directory identity again on the owning computer. A switch
    /// between writers cannot retarget an already selected run or terminal turn.
    pub(crate) async fn read_peer_wait(
        &self,
        request: PeerWaitRequest,
    ) -> Result<Option<PeerWaitResponse>, SessionSendError> {
        let ended = |end| Some(PeerWaitResponse::Ended { end });
        let missing = || ended(SessionWaitEnd::NotFound {});
        let listing = self.directory.read_entries().await?;
        let Some(entry) = listing.selected(request.target) else {
            if matches!(request.continuation, Some(PeerWaitTurn::Hosted { .. })) {
                let id = request.target.session_id;
                let exists = self
                    .directory
                    .pool
                    .read(super::ReadLength::Short, move |reader| {
                        super::session_exists(reader, &id).map_err(SessionSendError::from)
                    })
                    .await?;
                if !exists {
                    return Ok(ended(SessionWaitEnd::Deleted {}));
                }
            }
            return Ok(missing());
        };
        let Some(session) = entry.recipient() else {
            return Ok(missing());
        };
        let end = if entry.origin.is_typed_in_terminal() {
            let position = match &request.continuation {
                None => TurnPosition::Latest(1),
                Some(PeerWaitTurn::Terminal { turn }) => TurnPosition::Named(turn.clone()),
                Some(PeerWaitTurn::Hosted { .. }) => return Ok(missing()),
            };
            let driver = self.directory.providers.lookup(&entry.provider)?;
            let Some(record) = driver.terminal_wait_turn(session, position).await? else {
                return Ok(if request.continuation.is_none() {
                    ended(SessionWaitEnd::Finished {
                        answer: String::new(),
                    })
                } else {
                    missing()
                });
            };
            if request.continuation.is_none() {
                return Ok(Some(PeerWaitResponse::Watch {
                    continuation: PeerWaitTurn::Terminal {
                        turn: turn_key(&record.turn),
                    },
                }));
            }
            driver
                .wait_for_terminal_turn(session.to_string(), Some(record.as_record()))
                .await?
        } else {
            match request.continuation {
                Some(PeerWaitTurn::Hosted { run_id }) => {
                    self.observe_hosted(session, Some(run_id), false, None)
                        .await?
                }
                Some(PeerWaitTurn::Terminal { .. }) => return Ok(missing()),
                None => {
                    let (run, end) = self.hosted_outcome(session, None, false).await?;
                    if end.is_none()
                        && let Some(run_id) = run
                    {
                        return Ok(Some(PeerWaitResponse::Watch {
                            continuation: PeerWaitTurn::Hosted { run_id },
                        }));
                    }
                    end
                }
            }
        };
        Ok(end.and_then(ended))
    }

    /// Only a confirmed loss of access retires an unresolved observation.
    /// A send or start is settled separately by its authenticated receipt.
    pub(in crate::orchestration::session_messages) async fn end_machine_waits(&self) {
        if super::lock(&self.pending).is_empty() {
            return;
        }
        let waits = match self.waits.every_wait().await {
            Ok(waits) => waits,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not read pending waits on other computers"
                );
                return;
            }
        };
        for row in waits {
            if row.target.result.is_some()
                || !matches!(
                    row.target.remote.as_ref().map(|peer| &peer.selection),
                    Some(PeerWaitResponse::Watch { .. })
                )
            {
                continue;
            }
            let key = (row.session_id, row.tool_call_id, row.target.caller_run);
            let end = SessionWaitEnd::Failed {
                notice: ACCESS_ENDED.to_owned(),
            };
            if let Err(error) = self.complete(key, row.target, end).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not retire a wait on another computer"
                );
            }
        }
    }

    pub(super) async fn observe_peer(
        &self,
        session: SessionId,
        peer: &PeerWait,
    ) -> Result<Option<SessionWaitEnd>, SessionSendError> {
        let continuation = match &peer.selection {
            PeerWaitResponse::Ended { end } => return Ok(Some(end.clone())),
            PeerWaitResponse::Watch { continuation } => continuation.clone(),
        };
        let lost = || SessionSendError::Refused(ACCESS_ENDED.into());
        let peers = self.peers.get().ok_or_else(lost)?;
        let mut change = peers.outbox.subscribe();
        let grant = loop {
            if let Some(grant) = peers.grant().await {
                break grant;
            }
            if change.changed().await.is_err() {
                return Ok(None);
            }
        };
        let request = PeerWaitRequest {
            target: peer.target,
            continuation: Some(continuation),
        };
        let cancel = grant.stop.child_token();
        let _guard = cancel.clone().drop_guard();
        loop {
            change.mark_unchanged();
            let Some(control) = peers.control.upgrade() else {
                return Ok(None);
            };
            if grant.stop.is_cancelled() {
                return Err(lost());
            }
            if grant.active_machines().is_some() {
                let endpoint = Endpoint::of(&grant, &peer.machine)
                    .filter(|endpoint| {
                        endpoint.pin == peer.pin
                            && scoped_id(&peer.machine, endpoint.key, peer.target.session_id)
                                == session
                    })
                    .ok_or_else(lost)?;
                if let Ok(client) = control.machine_client(&grant, &peer.machine, &cancel).await {
                    drop(control);
                    let mut status = client.status.clone();
                    let result = async {
                        loop {
                            let generation = {
                                let Ok(reading) = status
                                    .wait_for(|r| !matches!(r.state, State::Connecting(_)))
                                    .await
                                else {
                                    return Ok(None);
                                };
                                if !matches!(reading.state, State::Connected(_)) {
                                    return Err(lost());
                                }
                                reading.generation
                            };
                            if !endpoint.current(&grant) {
                                return Err(lost());
                            }
                            match client
                                .rpc
                                .call_current_cancel_on_drop::<SessionPeerWait>(&request, &cancel)
                                .await
                            {
                                Ok(PeerWaitResponse::Ended { end }) if endpoint.current(&grant) => {
                                    return Ok(Some(end));
                                }
                                Err(ClientError::Unavailable { .. }) => {
                                    if status
                                        .wait_for(|r| {
                                            r.generation != generation
                                                || matches!(r.state, State::Refused(_))
                                        })
                                        .await
                                        .is_err()
                                    {
                                        return Ok(None);
                                    }
                                }
                                _ => {
                                    return Err(SessionSendError::Refused(
                                        "The other computer could not read this turn.".into(),
                                    ));
                                }
                            }
                        }
                    };
                    let end = tokio::select! {
                        biased;
                        ()=cancel.cancelled()=>return Err(lost()),
                        ()=grant.until_disabled(&peer.machine)=>None,
                        end=result=>end?,
                    };
                    if end.is_some() {
                        return Ok(end);
                    }
                    continue;
                }
            }
            // Registration may still be starting on recovery. Only a live
            // reading or a new client registration may release this wait.
            drop(control);
            tokio::select! {
                ()=cancel.cancelled()=>return Err(lost()),
                result=change.changed()=>if result.is_err(){return Ok(None)},
            }
        }
    }
}
