//! Local retirement and remote discard have independent lifetimes. A disabled
//! connection never prevents removal of settled private staging on this host.

use std::sync::Arc;

use sidekicks_client::daemon_connection::LINK_REOPEN_WINDOW;
use sidekicks_contracts::session::transfer::{
    SessionTransferDiscard, SessionTransferId, SessionTransferPhase as Phase,
    SessionTransferRequest,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_session::create::fork::SessionForks;
use sidekicks_store::database::stored_column::text_column;

use super::outgoing::{log_error, original_endpoint, require_writable};
use super::store::{Operation, statement};
use super::{
    Endpoint, RemoteGrant, SessionTransfers, changed, internal, remote_error, transfer_error,
};

#[derive(Clone, Copy)]
enum Sweep {
    Local,
    Retire,
    Discard,
}

impl SessionTransfers {
    pub(super) fn start_cleanup(self: &Arc<Self>) {
        let mut changes = self.wake.subscribe();
        changes.mark_changed();
        let service = Arc::downgrade(self);
        let stop = self.stop.clone();
        tokio::spawn(async move {
            while let Some(Ok(())) = stop.run_until_cancelled(changes.changed()).await {
                let Some(service) = service.upgrade() else {
                    return;
                };
                service.sweep(Sweep::Local, None).await;
            }
        });
    }

    /// Explicit retirement of this registration ends only inert reservations.
    /// Neither a lost connection nor a timeout can return a relinquished source.
    pub(crate) async fn retire_incoming(self: &Arc<Self>) {
        self.sweep(Sweep::Retire, None).await;
    }

    pub(super) async fn follow_discards(self: &Arc<Self>, grant: &RemoteGrant) {
        let mut changes = self.wake.subscribe();
        changes.mark_changed();
        while let Some(Ok(())) = grant.stop.run_until_cancelled(changes.changed()).await {
            if grant.active_machines().is_some() {
                self.sweep(Sweep::Discard, Some(grant)).await;
            }
        }
    }

    // Walk by the durable sequence, so a page of disconnected machines or
    // failures cannot permanently conceal later cleanup.
    async fn sweep(self: &Arc<Self>, sweep: Sweep, grant: Option<&RemoteGrant>) {
        let mut cursor = 0;
        while !self.stop.is_cancelled() {
            let rows = self
                .read(move |db| {
                    let sql = match sweep {
                        Sweep::Local => {
                            "SELECT accepted,id FROM session_transfers WHERE accepted>? AND
                       ((storage IS NOT NULL AND phase IN ('complete','canceled','failed'))
                       OR (incoming=1 AND phase IN ('sending','checking')))
                       ORDER BY accepted LIMIT 32"
                        }
                        Sweep::Retire => {
                            "SELECT accepted,id FROM session_transfers WHERE accepted>?
                       AND incoming=1 AND phase IN ('sending','checking')
                       ORDER BY accepted LIMIT 32"
                        }
                        Sweep::Discard => {
                            "SELECT accepted,id FROM session_transfers WHERE accepted>?
                       AND discard_pending=1 ORDER BY accepted LIMIT 32"
                        }
                    };
                    Ok(db
                        .prepare(sql)?
                        .query_map([cursor], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                text_column(row, 1, |s| SessionTransferId::new(&s))?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?)
                })
                .await;
            let rows = match rows {
                Ok(rows) if rows.is_empty() => break,
                Ok(rows) => rows,
                Err(error) => {
                    log_error(&error);
                    break;
                }
            };
            for (sequence, id) in rows {
                cursor = sequence;
                let result = match grant {
                    Some(grant) => self.discard(id, grant).await,
                    None => {
                        let service = Arc::clone(self);
                        self.operations
                            .run_held(id, async move { service.cleanup(id, sweep).await }, |_| {})
                            .await
                            .unwrap_or_else(|error| Err(internal(error)))
                    }
                };
                if let Err(error) = result {
                    log_error(&error);
                }
            }
        }
    }

    async fn cleanup(&self, id: SessionTransferId, sweep: Sweep) -> Result<(), HandlerError> {
        let Some(op) = self.operation(id).await? else {
            return Ok(());
        };
        if op.incoming && matches!(op.phase, Phase::Sending | Phase::Checking) {
            if matches!(sweep, Sweep::Retire) || self.retired(&op).await {
                self.retire_preparation(&op).await?;
            }
            return Ok(());
        }
        if op.storage.is_some()
            && matches!(op.phase, Phase::Complete | Phase::Canceled | Phase::Failed)
        {
            if op.incoming && op.phase != Phase::Complete {
                match self.storage(&op).await {
                    Ok(root) => self
                        .forks
                        .abort_transfer(&root, &op.plan, op.destination)
                        .await
                        .map_err(transfer_error)?,
                    // Deletion may have landed just before the receipt write was interrupted.
                    Err(HandlerError::Internal(error))
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) => {}
                    Err(error) => return Err(error),
                }
            }
            self.clear(&op).await?;
        }
        Ok(())
    }

    async fn retired(&self, op: &Operation) -> bool {
        let Some(grant) = self.hosted.remote_grant().await else {
            return false;
        };
        // A not-yet-loaded device list proves nothing about either key.
        if grant.active_machines().is_none() || grant.peers().borrow().is_empty() {
            return false;
        }
        Endpoint::of(&grant, &op.plan.source_machine_id).is_none_or(|peer| peer.pin != op.pin)
    }

    // Called only under operations.run_held. A durable canceled row fences every
    // future activate attempt, including an old message already queued on the link.
    pub(super) async fn retire_preparation(&self, op: &Operation) -> Result<(), HandlerError> {
        if !op.incoming || !matches!(op.phase, Phase::Sending | Phase::Checking) {
            return Err(changed());
        }
        if op.storage.is_some() {
            let root = self.storage(op).await?;
            if SessionForks::activation_started(&root)
                .await
                .map_err(transfer_error)?
            {
                return Err(changed());
            }
        }
        self.write(op.destination, vec![op.cancel(None)]).await
    }

    async fn discard(
        &self,
        id: SessionTransferId,
        grant: &RemoteGrant,
    ) -> Result<(), HandlerError> {
        // Drain any prepare already authorized by the outgoing worker. A
        // canceled operation cannot authorize another send after this point.
        drop(self.operations.acquire(id).await);
        let Some(op) = self.operation(id).await? else {
            return Ok(());
        };
        if !op.discard_pending {
            return Ok(());
        }
        let Ok(endpoint) = original_endpoint(grant, &op) else {
            return Ok(());
        };
        if !endpoint.reachable {
            return Ok(());
        }
        let cancel = &grant.stop;
        let client = self
            .control
            .machine_client(grant, &endpoint.machine, cancel)
            .await?;
        let mut status = client.status.clone();
        let answer = tokio::time::timeout(LINK_REOPEN_WINDOW, async {
            endpoint
                .connected_generation(grant, &mut status, None)
                .await
                .map_err(internal)?
                .ok_or_else(super::denied)?;
            require_writable(&client)?;
            client
                .rpc
                .call_current_cancel_on_drop::<SessionTransferDiscard>(
                    &SessionTransferRequest { transfer_id: id },
                    cancel,
                )
                .await
                .map_err(remote_error)
        })
        .await
        .map_err(internal)??;
        if !matches!(answer.phase, None | Some(Phase::Canceled)) {
            return Err(changed());
        }
        self.writer
            .write(vec![statement(
                "UPDATE session_transfers SET discard_pending=0 WHERE id=? AND discard_pending=1",
                vec![id.to_string().into()],
            )])
            .await
            .map_err(internal)?;
        Ok(())
    }
}
