//! Release a pending address only from the current account reading. Serialize
//! submissions per computer, but let previous receipts wait independently.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use futures::future::{BoxFuture, pending};
use futures::stream::{FuturesUnordered, StreamExt as _};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::session::peer::send::PeerReceiptRequest;
use sidekicks_contracts::session::peer::{SessionPeerReceipt, SessionPeerSend};
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_session::messaging::paused_queue::held_for;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::super::paused::Progress;
use super::{
    Delivery, Endpoint, MessageSource, PeerReceipt, QueueItemId, ReadLength, RemoteGrant,
    SendContext, SessionMessageService, SessionSendError, State, failed, peers,
};

impl SessionMessageService {
    async fn pending_routes(&self) -> Result<Vec<QueueItemId>, SessionSendError> {
        self.directory
            .pool
            .read(ReadLength::Short, |reader| {
                peers::pending(reader).map_err(SessionSendError::from)
            })
            .await
    }

    /// Retire grants at sign-out or an explicit off. A previous attempt may
    /// already have taken effect; losing the connection does not undo it.
    pub(crate) async fn end_machine_deliveries(&self) {
        if let Some(peers) = self.peers.get() {
            peers.forget_destinations();
            peers.outbox.send_replace(());
            self.states.clear_remote();
            lock(&peers.terminal).clear();
            peers.files.clear().await;
        }
        self.end_machine_waits().await;
        if let Err(error) = self.reconcile(None, &HashMap::new(), &mut Vec::new()).await {
            tracing::warn!(
                error = &RedactedError::new(&error) as &(dyn Error + 'static),
                "could not retire pending session message routes"
            );
        }
    }

    async fn reconcile(
        &self,
        grant: Option<&RemoteGrant>,
        active: &HashMap<QueueItemId, Arc<AtomicBool>>,
        changes: &mut Vec<BoxFuture<'static, ()>>,
    ) -> Result<(Vec<(Delivery, Endpoint)>, bool), SessionSendError> {
        let mut next = Vec::new();
        let mut awaiting_terminal = false;
        let mut sending = HashSet::new();
        if grant.is_some_and(|owner| owner.active_machines().is_none()) {
            return Ok((next, false));
        }
        let mut targets = HashSet::new();
        for id in self.pending_routes().await? {
            let Some(row) = self.delivery(id).await? else {
                continue;
            };
            if row.finished {
                continue;
            }
            let endpoint = grant
                .and_then(|grant| Endpoint::of(grant, &row.binding.machine))
                .filter(|point| point.matches(&row.binding));
            if !row.binding.outgoing {
                if endpoint.is_none() {
                    self.withdraw_peer(&row).await?;
                } else if row.binding.terminal {
                    if self.states.context(&id.to_string()).is_none() {
                        awaiting_terminal |= self.resume_terminal_receipt(&row, changes).await?;
                    }
                } else if targets.insert(row.local) {
                    self.schedule_delivery(row.local);
                }
                continue;
            }
            let Some(endpoint) = endpoint else {
                let reason = if row.attempted {
                    "Access ended before delivery could be confirmed."
                } else {
                    "Access to the receiving computer ended."
                };
                self.apply_remote(&row, failed(reason)).await?;
                continue;
            };
            // A durable attempt predates the write. Keep later submissions behind
            // that write until its first receipt or a new machine connection.
            if let Some(accepted) = active.get(&id) {
                if !accepted.load(Ordering::Acquire) {
                    sending.insert(endpoint.machine);
                }
                continue;
            }
            if endpoint.reachable
                && active.len() + next.len() < MAX_CALLS_IN_FLIGHT
                && (row.attempted || sending.insert(endpoint.machine.clone()))
            {
                next.push((row, endpoint));
            }
        }
        Ok((next, awaiting_terminal))
    }

    /// The device-list follower owns all work here. Leaving that scope drops
    /// receipt reads and connection handles without detaching a retry task.
    pub(crate) async fn follow_outbox(&self, grant: &RemoteGrant) {
        let Some(peers) = self.peers.get() else {
            return;
        };
        let mut changed = peers.outbox.subscribe();
        let mut reads = FuturesUnordered::new();
        let mut active = HashMap::new();
        let mut scan = true;
        let mut availability: BoxFuture<'static, ()> = Box::pin(pending());
        loop {
            if scan {
                peers.files.reconcile(grant);
                let mut changes = self.terminal_changes();
                match self.reconcile(Some(grant), &active, &mut changes).await {
                    Ok((rows, awaiting_terminal)) => {
                        availability = if awaiting_terminal {
                            Box::pin(async move {
                                drop(futures::future::select_all(changes).await);
                            })
                        } else {
                            Box::pin(pending())
                        };
                        for (row, endpoint) in rows {
                            let accepted = Arc::new(AtomicBool::new(row.attempted));
                            active.insert(row.binding.route.message_id, Arc::clone(&accepted));
                            reads.push(self.follow_route(grant, endpoint, row, accepted));
                        }
                    }
                    Err(error) => tracing::warn!(
                        error = &RedactedError::new(&error) as &(dyn Error + 'static),
                        "could not read pending session message routes"
                    ),
                }
                scan = false;
            }
            tokio::select! {
                () = grant.stop.cancelled() => return,
                () = peers.files.expire(grant) => {},
                _ = changed.changed() => scan = true,
                () = &mut availability => {
                    availability = Box::pin(pending());
                    scan = true;
                }
                Some((id, result)) = reads.next(), if !reads.is_empty() => {
                    active.remove(&id);
                    let settled = match result {
                        Ok(()) => self.delivery(id).await,
                        Err(error) => Err(error),
                    };
                    match settled {
                        Ok(slot) => scan = slot.is_none_or(|entry| entry.finished),
                        Err(error) => tracing::warn!(
                            message_id = %id,
                            error = &RedactedError::new(&error) as &(dyn Error + 'static),
                            "could not settle a session message receipt"
                        ),
                    }
                }
            }
        }
    }

    async fn follow_route(
        &self,
        grant: &RemoteGrant,
        endpoint: Endpoint,
        row: Delivery,
        accepted: Arc<AtomicBool>,
    ) -> (QueueItemId, Result<(), SessionSendError>) {
        let cancel = grant.stop.child_token();
        let _guard = cancel.clone().drop_guard();
        let id = row.binding.route.message_id;
        let result = self
            .contact(grant, &endpoint, &row, &cancel, &accepted)
            .await;
        (id, result)
    }

    async fn contact(
        &self,
        grant: &RemoteGrant,
        endpoint: &Endpoint,
        row: &Delivery,
        cancel: &CancellationToken,
        accepted: &AtomicBool,
    ) -> Result<(), SessionSendError> {
        let peers = self.peers.get().ok_or(SessionSendError::Denied)?;
        let Some(control) = peers.control.upgrade() else {
            return Ok(());
        };
        let Ok(client) = control
            .machine_client(grant, &endpoint.machine, cancel)
            .await
        else {
            return Ok(());
        };
        drop(control);
        let mut status = client.status.clone();
        let route = row.binding.route;
        let mut submitted = row.attempted;
        let mut after = None;
        let mut failed_generation = None;
        while let Ok(Some(generation)) = endpoint
            .connected_generation(grant, &mut status, failed_generation.take())
            .await
        {
            let reading_receipt = submitted;
            let reply = if submitted {
                let query = PeerReceiptRequest { route, after };
                client
                    .rpc
                    .call_current_cancel_on_drop::<SessionPeerReceipt>(&query, cancel)
                    .await
            } else {
                let Some(message) = self.envelope(row).await? else {
                    return self
                        .apply_remote(row, failed("The original message is no longer available."))
                        .await;
                };
                if let Err(error) = self
                    .post_outbound_files(grant, endpoint, row, &client, cancel)
                    .await
                {
                    if matches!(error, ClientError::Unavailable { .. }) {
                        failed_generation = Some(generation);
                        continue;
                    }
                    return self
                        .apply_remote(row, failed("The files could not be delivered."))
                        .await;
                }
                {
                    let _hold = self.deliveries.acquire(row.owner).await;
                    if !endpoint.current(grant)
                        || self
                            .delivery(route.message_id)
                            .await?
                            .is_none_or(|record| record.finished || record.attempted)
                    {
                        break;
                    }
                    self.write_private(vec![peers::attempt(route.message_id)])
                        .await?;
                }
                if !endpoint.current(grant) {
                    break;
                }
                submitted = true;
                client
                    .rpc
                    .call_current::<SessionPeerSend>(&message, cancel)
                    .await
            };
            if !endpoint.current(grant) {
                break;
            }
            let receipt = match reply {
                // No receipt after a transport break is ambiguous. Keep the
                // attempted route for the next verified reading. Never post again.
                Ok(PeerReceipt::Missing) => break,
                Ok(value) => value,
                Err(ClientError::Unavailable { .. }) => {
                    failed_generation = Some(generation);
                    after = None;
                    continue;
                }
                Err(_) if reading_receipt => break,
                Err(_) => failed("The receiving computer could not confirm delivery."),
            };
            let PeerReceipt::Recorded {
                state, finished, ..
            } = &receipt
            else {
                unreachable!()
            };
            let done = *finished;
            if !accepted.swap(true, Ordering::AcqRel) {
                peers.outbox.send_replace(());
            }
            if after.is_none() && !done {
                self.retire_outbound_files(row).await;
            }
            after = Some(*state);
            self.apply_remote(row, receipt).await?;
            if done {
                break;
            }
        }
        Ok(())
    }

    async fn withdraw_peer(&self, row: &Delivery) -> Result<(), SessionSendError> {
        if row.binding.terminal {
            return Ok(());
        }
        let local = row.local;
        let source = MessageSource::Remote(row.binding.peer);
        let _hold = self.deliveries.acquire(local).await;
        let queue = self
            .directory
            .pool
            .read(ReadLength::Short, move |reader| {
                held_for(reader, local, Some(source)).map_err(SessionSendError::from)
            })
            .await?;
        let Some(held) = queue.into_iter().find(|item| {
            item.send.message_id == row.binding.route.message_id.to_string()
                && !item.handed_over
                && item.attempts == 0
        }) else {
            return Ok(());
        };
        let mut send = held.send.clone();
        let context = SendContext::restored(source, &send);
        send.state = State::NotDelivered;
        send.reason = Some("Access to the sending computer ended.".into());
        self.write_move(send, &context, None, Progress::Continued(&held))
            .await?;
        Ok(())
    }
}
