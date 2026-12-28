//! The source keeps the capture until it has a durable activation receipt. Connection
//! loss resumes from the receiver's own inventory, including after a service restart.

use std::sync::Arc;

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use sidekicks_client::daemon_connection::LINK_REOPEN_WINDOW;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_contracts::session::transfer::{
    SessionTransferActivate, SessionTransferDiscard, SessionTransferId,
    SessionTransferMode as Mode, SessionTransferPhase as Phase, SessionTransferPrepare,
    SessionTransferPrepareRequest, SessionTransferReceipt, SessionTransferRequest,
    SessionTransferStatus, SessionTransferVerify,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_session::create::transfer::frozen_head;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::transfer::MoveChange;
use sidekicks_store::events::session::ownership::SESSION_WRITES;
use tokio_util::sync::CancellationToken;

use super::preview::{Busy, DELIVERIES_DRAINED};
use super::storage::Allocation;
use super::store::{Operation, phase, statement};
use super::{
    Endpoint, RemoteGrant, SessionTransfers, blocks, changed, denied, internal, refuse,
    remote_error, transfer_error,
};
use crate::remote::relay::client::{RemoteClient, State};

struct Running<'scope> {
    service: &'scope SessionTransfers,
    id: SessionTransferId,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Some(token) = lock(&self.service.running).remove(&self.id) {
            token.cancel();
        }
    }
}

impl SessionTransfers {
    async fn owned(
        &self,
        request: SessionTransferRequest,
        context: &HandlerContext,
    ) -> Result<Operation, HandlerError> {
        let op = self
            .operation(request.transfer_id)
            .await?
            .ok_or_else(changed)?;
        if op.incoming || !super::store::controls(&context.origin, op.plan.device_id.as_str()) {
            return Err(denied());
        }
        Ok(op)
    }

    pub(super) async fn cancel(
        self: Arc<Self>,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<SessionTransferStatus, HandlerError> {
        let id = request.transfer_id;
        let acceptance = Arc::clone(&self.acceptance);
        // Keep the wake and cancellation paired with the commit, even when the
        // requesting window closes before receiving the result. This hold only
        // serializes user decisions, never delivery.
        acceptance
            .run_held(
                id,
                async move {
                    let op = self.owned(request, &context).await?;
                    let session = op.plan.session_id;
                    if op.phase != Phase::Canceled {
                        self.write_releasing(session, vec![op.cancel(None)], true)
                            .await?;
                        if let Some(token) = lock(&self.running).get(&id) {
                            token.cancel();
                        }
                    }
                    self.status(session, Some(request.transfer_id), context.origin)
                        .await
                },
                |_| {},
            )
            .await
            .map_err(internal)?
    }

    pub(super) async fn retry(
        &self,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<SessionTransferStatus, HandlerError> {
        let op = self.owned(request, &context).await?;
        let grant = self.hosted.remote_grant().await.ok_or_else(denied)?;
        original_endpoint(&grant, &op)?;
        let session = op.plan.session_id;
        if op.retry {
            let resume = statement(
                "UPDATE session_transfers SET retry=0,reason=NULL
                 WHERE id=? AND retry=1 AND incoming=0",
                vec![request.transfer_id.to_string().into()],
            );
            self.hosted
                .with_grant(&grant, self.write(session, vec![resume]))
                .await?;
        }
        self.status(session, Some(request.transfer_id), context.origin)
            .await
    }

    /// The enabled registration owns this future. Dropping it cancels the network
    /// waits. A local disk or database effect keeps its operation hold until settled.
    pub(crate) async fn follow(self: &Arc<Self>, grant: &RemoteGrant) {
        tokio::select! {
            () = self.follow_outgoing(grant) => {},
            () = self.follow_discards(grant) => {},
        }
    }

    async fn follow_outgoing(self: &Arc<Self>, grant: &RemoteGrant) {
        let mut active = FuturesUnordered::new();
        let mut changes = self.wake.subscribe();
        changes.mark_changed();
        loop {
            tokio::select! {
                biased;
                () = grant.stop.cancelled() => return,
                () = self.stop.cancelled() => return,
                Some(rescan) = active.next(), if !active.is_empty() => {
                    if rescan { changes.mark_changed(); }
                    continue;
                },
                _ = changes.changed() => {}
            }
            if grant.active_machines().is_none() {
                continue;
            }
            let ids = match self.pending().await {
                Ok(ids) => ids,
                Err(error) => {
                    log_error(&error);
                    continue;
                }
            };
            for id in ids {
                let cancel = grant.stop.child_token();
                {
                    let mut running = lock(&self.running);
                    if running.contains_key(&id) {
                        continue;
                    }
                    running.insert(id, cancel.clone());
                }
                let service = Arc::clone(self);
                let grant = grant.clone();
                let running = Running { service: self, id };
                active.push(async move {
                    let _running = running;
                    let work = Arc::clone(&service.operations);
                    let stop = cancel.clone();
                    let task = async move {
                        let _resource = grant.hold().ok_or(HandlerError::Canceled)?;
                        service.execute(id, &grant, &stop).await
                    };
                    match work.run_held(id, task, |_| {}).await {
                        Ok(Ok(rescan)) => rescan || cancel.is_cancelled(),
                        Ok(Err(error)) => {
                            log_error(&error);
                            cancel.is_cancelled()
                        }
                        Err(error) => {
                            log_error(&internal(error));
                            false
                        }
                    }
                });
            }
        }
    }

    async fn execute(
        &self,
        id: SessionTransferId,
        grant: &RemoteGrant,
        cancel: &CancellationToken,
    ) -> Result<bool, HandlerError> {
        let Some(mut op) = self.operation(id).await? else {
            return Ok(false);
        };
        if op.incoming
            || op.retry
            || matches!(op.phase, Phase::Complete | Phase::Canceled | Phase::Failed)
        {
            return Ok(false);
        }
        let Err(error) = self.run(&mut op, grant, cancel).await else {
            return Ok(true);
        };
        if cancel.is_cancelled() || grant.stop.is_cancelled() {
            return Ok(false);
        }
        log_error(&error);
        let Some(current) = self.operation(id).await? else {
            return Ok(false);
        };
        if matches!(
            current.phase,
            Phase::Complete | Phase::Canceled | Phase::Failed
        ) {
            return Ok(true);
        }
        let reason = match &error {
            HandlerError::Refused(problem) if problem.message.chars().count() <= 1024 => {
                problem.message.as_str()
            }
            _ if disconnected(&error) => "Connect the receiving computer and try again",
            HandlerError::Refused(_) | HandlerError::Internal(_) | HandlerError::Canceled => {
                "Couldn’t finish the transfer · Try again"
            }
        };
        // A stale selection cannot be repaired by retransmitting the same bytes.
        // After cutover the only permitted repair is finishing this same activation.
        let failed = current.phase != Phase::Opening
            && matches!(&error,
            HandlerError::Refused(problem)
                if problem.code == RefusalCode::SessionChangeRefused);
        let save = if failed {
            current.cancel(Some(reason))
        } else {
            statement(
                "UPDATE session_transfers SET retry=1,reason=? WHERE id=? AND phase=? AND retry=0",
                vec![
                    reason.to_owned().into(),
                    id.to_string().into(),
                    phase(current.phase),
                ],
            )
        };
        self.write_releasing(current.plan.session_id, vec![save], failed)
            .await?;
        // A retry can commit before this task leaves the running set. Rescan
        // after releasing the slot even if that earlier wake was consumed.
        Ok(true)
    }

    async fn run(
        &self,
        op: &mut Operation,
        grant: &RemoteGrant,
        cancel: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let endpoint = original_endpoint(grant, op)?;
        check_live(grant, &endpoint, cancel)?;
        let client = self
            .control
            .machine_client(grant, &endpoint.machine, cancel)
            .await?;
        let mut status = client.status.clone();
        let mut failed = None;
        loop {
            let waiting = endpoint.connected_generation(grant, &mut status, failed);
            let generation = tokio::select! {
                () = cancel.cancelled() => return Err(HandlerError::Canceled),
                ready = tokio::time::timeout(LINK_REOPEN_WINDOW, waiting) => {
                    ready.map_err(internal)?.map_err(internal)?.ok_or_else(denied)?
                }
            };
            let result = async {
                require_writable(&client)?;
                if op.phase == Phase::Waiting {
                    self.wait_for_idle(op, grant, &endpoint, &client, cancel)
                        .await?;
                }
                check_live(grant, &endpoint, cancel)?;
                if op.phase == Phase::Preparing {
                    Box::pin(self.capture(op, cancel)).await?;
                }
                check_live(grant, &endpoint, cancel)?;
                require_writable(&client)?;
                self.deliver(op, grant, &endpoint, &client, cancel).await
            }
            .await;
            match result {
                Err(error) if disconnected(&error) => failed = Some(generation),
                outcome => return outcome,
            }
        }
    }

    async fn wait_for_idle(
        &self,
        op: &mut Operation,
        grant: &RemoteGrant,
        endpoint: &Endpoint,
        client: &RemoteClient,
        cancel: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let session = op.plan.session_id;
        // Hosted receipts commit with session events. A peer purge can retire a
        // delivered message's outstanding reply without another event here.
        let mut events = self.followers.change_count(&session);
        let mut refreshes = self.list_feed.refreshes();
        let mut terminals = self.shells.activity();
        // Receipt retirement and seed admission in the other session need no event here.
        let mut commits = self.writer.follow_commits();
        loop {
            check_live(grant, endpoint, cancel)?;
            drop(events.borrow_and_update());
            drop(refreshes.borrow_and_update());
            drop(terminals.borrow_and_update());
            drop(commits.borrow_and_update());
            let hold = self.transition_lock.acquire(session).await;
            let (source, admission) = self.before_freeze(session).await?;
            if !source.accepts(&op.plan.provider, op.plan.follow_current)
                || (op.plan.mode == Mode::Move && source.ownership != op.revision)
            {
                return Err(changed());
            }
            if matches!(source.waiting, Some(Busy::Reconciling)) {
                return Err(refuse("Wait for terminal history to load and try again"));
            }
            let Some(mut busy) = source.waiting else {
                let Some(_admission) = admission else {
                    drop(hold);
                    // A waiting writer would refuse a continuation that still needs
                    // shared admission to finish work already accepted by the queue.
                    tokio::select! {
                        () = cancel.cancelled() => return Err(HandlerError::Canceled),
                        () = SESSION_WRITES.wait_for_idle(&session) => {}
                    }
                    continue;
                };
                self.provider_sessions
                    .require_writer(session, WriterRead::Current)
                    .await?;
                op.plan.revision = source.revision;
                let mut writes = op.admission();
                writes.push(statement(
                    &DELIVERIES_DRAINED,
                    vec![session.to_string().into()],
                ));
                writes.push(statement(
                    "UPDATE session_transfers SET phase='preparing',reason=NULL,plan=?
                     WHERE id=? AND phase='waiting' AND retry=0",
                    vec![
                        serde_json::to_string(&op.plan).map_err(internal)?.into(),
                        op.plan.transfer_id.to_string().into(),
                    ],
                ));
                check_live(grant, endpoint, cancel)?;
                require_writable(client)?;
                self.hosted
                    .with_grant(grant, self.write(session, writes))
                    .await?;
                op.phase = Phase::Preparing;
                return Ok(());
            };
            drop(hold);
            if op.reason.as_ref().map(FreeFormText::as_str) != Some(busy.reason()) {
                let update = statement(
                    "UPDATE session_transfers SET reason=? WHERE id=? AND phase='waiting'",
                    vec![
                        busy.reason().to_owned().into(),
                        op.plan.transfer_id.to_string().into(),
                    ],
                );
                self.write(session, vec![update]).await?;
                op.reason = Some(super::preview::words(busy.reason()));
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(HandlerError::Canceled),
                () = busy.process_released() => {}
                result = events.changed() => result.map_err(internal)?,
                result = refreshes.changed(), if matches!(busy, Busy::Delivery) =>
                    result.map_err(internal)?,
                result = terminals.changed(), if matches!(busy, Busy::Terminal) =>
                    result.map_err(internal)?,
                result = commits.changed(), if matches!(busy, Busy::Limit | Busy::Delivery) =>
                    result.map_err(internal)?,
                result = self.provider_sessions.conversation_writer(session,WriterRead::AfterExit),
                    if matches!(busy, Busy::External) => {
                        if result.map_err(internal)? != ConversationWriter::Available {
                            return Err(refuse("Check the conversation history before moving it"));
                        }
                    }
            }
        }
    }

    async fn frozen(&self, op: &Operation) -> Result<(), HandlerError> {
        let session = op.plan.session_id;
        let source = self.source(session, false).await?;
        let revision = i64::from(op.plan.revision);
        let damaged = Arc::clone(&self.forks.read_damaged_from_sequence);
        if !source.accepts(&op.plan.provider, op.plan.follow_current)
            || (op.plan.mode == Mode::Move && source.ownership != op.revision)
            || self
                .read(move |db| Ok(frozen_head(db, &*damaged, session, revision)?))
                .await?
                .is_none()
        {
            return Err(changed());
        }
        if let Some(busy) = source.waiting {
            return Err(refuse(busy.reason()));
        }
        Ok(())
    }

    async fn capture(
        &self,
        op: &mut Operation,
        cancel: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let id = op.plan.transfer_id;
        let session = op.plan.session_id;
        let transition = self.transition_lock.acquire(session).await;
        if cancel.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        self.frozen(op).await?;
        if !self
            .provider_sessions
            .release_for_transfer(&transition, &op.plan.provider)
            .await?
        {
            return Err(refuse("Finish current work before moving the session"));
        }
        drop(transition);
        if op.storage.is_some() {
            // A crash before committing the inventory never exposed these bytes.
            self.clear(op).await?;
            op.storage = None;
        }
        if cancel.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let root = self
            .allocate(op, Allocation::Capture, || {
                if cancel.is_cancelled() {
                    return Err(HandlerError::Canceled);
                }
                Ok(())
            })
            .await?;
        let files = self
            .forks
            .capture_transfer(&root, &op.plan, op.destination, cancel)
            .await
            .map_err(transfer_error)?;
        let (total, inventory) = blocks::capture(self, &id, &root, files, cancel).await?;
        op.total = SafeInt::new(total).ok_or_else(changed)?;
        self.frozen(op).await?;
        self.write_releasing(
            session,
            vec![statement(
                "UPDATE session_transfers SET phase='sending',total=?,inventory_digest=?
             WHERE id=? AND phase='preparing' AND retry=0",
                vec![
                    i64::from(op.total).into(),
                    inventory.as_str().to_owned().into(),
                    id.to_string().into(),
                ],
            )],
            op.plan.mode == Mode::Copy,
        )
        .await?;
        op.phase = Phase::Sending;
        Ok(())
    }

    pub(super) async fn authorize_send(&self, id: &SessionTransferId) -> Result<(), HandlerError> {
        let id = *id;
        let grant = self.hosted.remote_grant().await.ok_or_else(denied)?;
        let (machine, pin): (String, String) = self
            .read(move |db| {
                Ok(db
                    .prepare_cached(
                        "SELECT machine_id,pin FROM session_transfers WHERE id=? AND incoming=0
                   AND retry=0 AND phase IN ('sending','checking','opening')",
                    )?
                    .query_row([id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?)
            })
            .await?;
        let machine =
            sidekicks_contracts::machine::id::MachineId::new(machine).ok_or_else(denied)?;
        Endpoint::of(&grant, &machine)
            .filter(|endpoint| endpoint.pin == pin)
            .ok_or_else(denied)?;
        Ok(())
    }

    async fn deliver(
        &self,
        op: &mut Operation,
        grant: &RemoteGrant,
        endpoint: &Endpoint,
        client: &RemoteClient,
        cancel: &CancellationToken,
    ) -> Result<(), HandlerError> {
        let id = op.plan.transfer_id;
        let request = SessionTransferRequest { transfer_id: id };
        let session = op.plan.session_id;
        check_live(grant, endpoint, cancel)?;
        let remote = if op.phase == Phase::Opening {
            client
                .rpc
                .call_current::<SessionTransferReceipt>(&request, cancel)
                .await
                .map_err(remote_error)?
        } else {
            self.authorize_send(&id).await?;
            client
                .rpc
                .call_current::<SessionTransferPrepare>(
                    &SessionTransferPrepareRequest {
                        plan: op.plan.clone(),
                        destination_session_id: op.destination,
                        ownership_revision: op.revision,
                        final_page: blocks::final_page(self, id).await?,
                        total_bytes: op.total,
                    },
                    cancel,
                )
                .await
                .map_err(remote_error)?
        };
        let mut received = remote.phase;
        // A verified receiver can lose an unflushed directory before activation. Allow
        // one repair without waiting for a fresh link. A second loss remains retryable.
        let mut repaired = false;
        loop {
            if received == Some(Phase::Sending) {
                let root = self
                    .selected(id, op.storage.clone().ok_or_else(changed)?)
                    .await?;
                if !root.is_present() {
                    if op.phase != Phase::Opening {
                        return Err(changed());
                    }
                    // Neither endpoint can replay this capture. Only an authenticated
                    // terminal nonactivation receipt can permit handback after cutover.
                    check_live(grant, endpoint, cancel)?;
                    received = client
                        .rpc
                        .call_current::<SessionTransferDiscard>(&request, cancel)
                        .await
                        .map_err(remote_error)?
                        .phase;
                    break;
                }
                blocks::send(self, &id, &root, client, cancel).await?;
            }
            if op.phase == Phase::Sending {
                self.write(session, vec![op.advance(Phase::Checking)])
                    .await?;
                op.phase = Phase::Checking;
            }
            if received == Some(Phase::Sending)
                || (received == Some(Phase::Checking) && op.phase != Phase::Opening)
            {
                check_live(grant, endpoint, cancel)?;
                received = client
                    .rpc
                    .call_current::<SessionTransferVerify>(&request, cancel)
                    .await
                    .map_err(remote_error)?
                    .phase;
            }
            if op.phase == Phase::Checking && received != Some(Phase::Sending) {
                if received != Some(Phase::Checking) {
                    return Err(changed());
                }
                let _transition = self.transition_lock.acquire(session).await;
                let _native = if op.plan.mode == Mode::Move {
                    self.frozen(op).await?;
                    let root = self.storage(op).await?;
                    self.forks
                        .verify_transfer(&root, &op.plan, cancel)
                        .await
                        .map_err(transfer_error)?
                } else {
                    None
                };
                check_live(grant, endpoint, cancel)?;
                require_writable(client)?;
                self.hosted
                    .with_grant(grant, async {
                        self.move_marker
                            .publish(&self.reads, &op.plan, MoveChange::Relinquish, async {
                                check_live(grant, endpoint, cancel)?;
                                require_writable(client)?;
                                self.write(session, op.relinquish()).await
                            })
                            .await
                            .map_err(internal)?
                    })
                    .await?;
                op.phase = Phase::Opening;
            }
            if received == Some(Phase::Checking) {
                check_live(grant, endpoint, cancel)?;
                received = client
                    .rpc
                    .call_current::<SessionTransferActivate>(&request, cancel)
                    .await
                    .map_err(remote_error)?
                    .phase;
            }
            if received != Some(Phase::Sending) {
                break;
            }
            if repaired {
                return Err(internal(std::io::Error::from(std::io::ErrorKind::NotFound)));
            }
            repaired = true;
        }
        if op.phase != Phase::Opening {
            return Err(changed());
        }
        // A terminal answer on the pinned channel is evidence of a committed
        // outcome. Revocation stops further calls, but cannot undo that outcome.
        // Settle only this opening, even if the grant ends while we wait locally.
        match received {
            Some(Phase::Canceled) => {
                let _transition = self.transition_lock.acquire(session).await;
                self.move_marker
                    .publish(
                        &self.reads,
                        &op.plan,
                        MoveChange::HandBack,
                        self.write_releasing(session, op.hand_back(), op.plan.mode == Mode::Move),
                    )
                    .await
                    .map_err(internal)?
            }
            Some(Phase::Complete) => self.complete(op).await,
            _ => Err(changed()),
        }
    }
}

pub(super) fn require_writable(client: &RemoteClient) -> Result<(), HandlerError> {
    match &client.status.borrow().state {
        State::Connected(connection) if connection.compatible => Ok(()),
        State::Connected(_) => Err(refuse("Update the receiving computer before transferring")),
        State::Connecting(_) => Err(internal(ClientError::not_connected(
            sidekicks_client::error::LinkFault::Closed,
        ))),
        State::Refused(_) => Err(denied()),
    }
}

pub(super) fn original_endpoint(
    grant: &RemoteGrant,
    op: &Operation,
) -> Result<Endpoint, HandlerError> {
    if op.incoming || grant.identity.machine_id != op.plan.source_machine_id {
        return Err(denied());
    }
    Endpoint::of(grant, &op.plan.machine_id)
        .filter(|endpoint| endpoint.pin == op.pin)
        .ok_or_else(denied)
}

fn check_live(
    grant: &RemoteGrant,
    endpoint: &Endpoint,
    cancel: &CancellationToken,
) -> Result<(), HandlerError> {
    if cancel.is_cancelled() || grant.stop.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    if !endpoint.current(grant) {
        return Err(denied());
    }
    Ok(())
}

fn disconnected(error: &HandlerError) -> bool {
    matches!(error,HandlerError::Internal(source) if matches!(
        source.downcast_ref::<ClientError>(),Some(ClientError::Unavailable{..})))
}

pub(super) fn log_error(error: &HandlerError) {
    tracing::warn!(
        error = &RedactedError::new(error) as &(dyn std::error::Error + 'static),
        "could not finish a session transfer"
    );
}
