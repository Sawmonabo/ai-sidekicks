//! Peer-only requests. Installation receives only a held operation folder. The authenticated
//! peer and both keys must match the reservation on every request, including after restart.

use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::session::transfer::{
    SessionTransferId, SessionTransferMode as Mode, SessionTransferPhase as Phase,
    SessionTransferPrepareRequest, SessionTransferReceiptResponse as Receipt,
    SessionTransferRequest,
};
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_session::create::transfer::TransferError;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_workspace::git::transfer::TransferError as WorkspaceError;

use super::recovery::Retirement;
use super::storage::Allocation;
use super::store::{Operation, statement};
use super::{
    Endpoint, RemoteGrant, SessionTransfers, blocks, changed, denied, digest, internal, refuse,
    transfer_error,
};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Verify,
    Activate,
    Discard,
}

impl SessionTransfers {
    pub(super) async fn prepare(
        &self,
        request: SessionTransferPrepareRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        let (grant, endpoint) = Endpoint::authenticate(&self.hosted, &context).await?;
        let id = request.plan.transfer_id;
        let plan = &request.plan;
        if plan.source_machine_id != endpoint.machine
            || plan.machine_id != grant.identity.machine_id
            || !plan.matches_destination(request.destination_session_id)
            || (plan.mode == Mode::Copy && request.ownership_revision.get() != 1)
            || !endpoint.current(&grant)
        {
            return Err(denied());
        }
        let key = digest(&request)?;
        let ready = || check_ready(&grant, &endpoint, &context);
        ready()?;
        if let Some(mut known) = self.operation(id).await? {
            check(&grant, &endpoint, &known)?;
            if key != known.request {
                return Err(denied());
            }
            if matches!(known.phase, Phase::Sending | Phase::Checking) {
                self.receiving_root(&mut known, &grant, ready).await?;
            }
            return Ok(receipt(known.phase));
        }
        let reservation = blocks::reserve(id, request.final_page, request.total_bytes)?;

        if !self.target_matches(plan).await? {
            return Err(changed());
        }
        let mut op = Operation {
            plan: request.plan,
            destination: request.destination_session_id,
            incoming: true,
            revision: request.ownership_revision,
            phase: Phase::Sending,
            pin: endpoint.pin.clone(),
            request: key,
            inventory: Some(reservation.digest),
            total: request.total_bytes,
            retry: false,
            reason: None,
            storage: None,
            discard_pending: false,
        };
        // A prior local conversation may only be replaced by a later move in the
        // same chain. Never overwrite an unrelated session, even for a Copy.
        let guard = statement(
            "SELECT 1 WHERE
                     (NOT EXISTS (SELECT 1 FROM session_owners WHERE session_id=?1)
                        AND NOT EXISTS (SELECT 1 FROM sessions WHERE id=?1)
                      OR (?2=1 AND EXISTS(SELECT 1 FROM session_owners WHERE session_id=?1
                           AND machine_id IS NOT NULL AND revision<?3
                           AND (revision+1<?3 OR machine_id=?4))))
                     AND NOT EXISTS(SELECT 1 FROM session_transfers
                       WHERE incoming=1 AND destination_session_id=?1
                       AND phase NOT IN ('complete','canceled','failed'))
                     AND (SELECT count(*) FROM session_transfers WHERE incoming=1
                       AND phase NOT IN ('complete','canceled','failed'))<16",
            vec![
                op.destination.to_string().into(),
                i64::from(op.plan.mode == Mode::Move).into(),
                i64::from(op.revision).into(),
                endpoint.machine.as_str().to_owned().into(),
            ],
        );
        let allocation = Allocation::Receive {
            pages: reservation.pages,
            guard,
            final_page: reservation.insert,
        };
        self.hosted
            .with_grant(&grant, self.allocate(&mut op, allocation, ready))
            .await?;
        check(&grant, &endpoint, &op)?;
        Ok(receipt(op.phase))
    }

    // A filesystem can lose a directory entry even after its contents were flushed.
    // Under the operation lock, recover only a proven absence.
    async fn receiving_root(
        &self,
        op: &mut Operation,
        grant: &RemoteGrant,
        ready: impl FnOnce() -> Result<(), HandlerError>,
    ) -> Result<StoredTree, HandlerError> {
        let storage = op.storage.clone().ok_or_else(changed)?;
        let root = self.selected(op.plan.transfer_id, storage).await?;
        if root.is_present() {
            ready()?;
            return Ok(root);
        }
        self.hosted
            .with_grant(grant, self.allocate(op, Allocation::Recover(root), ready))
            .await
    }

    pub(super) async fn receive_blocks(
        &self,
        id: SessionTransferId,
        context: &HandlerContext,
    ) -> Result<StoredTree, HandlerError> {
        let (grant, endpoint) = Endpoint::authenticate(&self.hosted, context).await?;
        let pin = endpoint.pin.clone();
        let peer = endpoint.machine.as_str().to_owned();
        let local = grant.identity.machine_id.as_str().to_owned();
        let storage = self
            .read(move |db| {
                Ok(db
                    .prepare_cached(
                        "SELECT storage FROM session_transfers
                 WHERE id=? AND incoming=1 AND pin=? AND phase='sending' AND storage IS NOT NULL
                   AND machine_id=? AND json_extract(plan,'$.machineId')=?",
                    )?
                    .query_row([id.to_string(), pin, peer, local], |row| {
                        text_column(row, 0, |s| serde_json::from_str(&s))
                    })
                    .optional()?)
            })
            .await?
            .ok_or_else(denied)?;
        let selected = self.selected(id, storage).await?;
        if !selected.is_present() {
            let mut op = self.operation(id).await?.ok_or_else(denied)?;
            check(&grant, &endpoint, &op)?;
            if op.phase != Phase::Sending {
                return Err(changed());
            }
            return self
                .receiving_root(&mut op, &grant, || check_ready(&grant, &endpoint, context))
                .await;
        }
        check_ready(&grant, &endpoint, context)?;
        Ok(selected)
    }

    pub(super) async fn receipt(
        &self,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        let (grant, endpoint) = Endpoint::authenticate(&self.hosted, &context).await?;
        let Some(op) = self.operation(request.transfer_id).await? else {
            return Ok(Receipt { phase: None });
        };
        check(&grant, &endpoint, &op)?;
        Ok(receipt(op.phase))
    }

    pub(super) async fn apply(
        self: Arc<Self>,
        request: SessionTransferRequest,
        context: HandlerContext,
        action: Action,
    ) -> Result<Receipt, HandlerError> {
        let (grant, endpoint) = Endpoint::authenticate(&self.hosted, &context).await?;
        let id = request.transfer_id;
        let lock = self.operations.clone();
        lock.run_held(
            id,
            async move {
                let Some(mut op) = self.operation(id).await? else {
                    return Ok(Receipt { phase: None });
                };
                check(&grant, &endpoint, &op)?;
                if matches!(op.phase, Phase::Complete | Phase::Canceled | Phase::Failed) {
                    return Ok(receipt(op.phase));
                }
                let retirement = if matches!(action, Action::Discard) {
                    Some(Retirement::Discard)
                } else if !self.target_matches(&op.plan).await? {
                    Some(Retirement::TargetMismatch)
                } else {
                    None
                };
                if let Some(reason) = retirement {
                    check(&grant, &endpoint, &op)?;
                    self.retire_preparation(&op, reason).await?;
                    return Ok(receipt(Phase::Canceled));
                }
                if !matches!(op.phase, Phase::Sending | Phase::Checking) {
                    return Err(changed());
                }
                if matches!(action, Action::Activate) && op.phase != Phase::Checking {
                    return Err(refuse(
                        "Check the received files before opening the session",
                    ));
                }
                let before = op.phase;
                let root = self
                    .receiving_root(&mut op, &grant, || check_ready(&grant, &endpoint, &context))
                    .await?;
                if before == Phase::Checking && op.phase == Phase::Sending {
                    return Ok(receipt(Phase::Sending));
                }
                if let Err(error) = blocks::verify(&self, &id, &root, &context.cancellation).await {
                    // Retransmission can repair only the original verified inventory.
                    // The local activation receipt survives the phase change.
                    if op.phase == Phase::Checking {
                        self.write(op.destination, vec![op.advance(Phase::Sending)])
                            .await?;
                    }
                    return Err(error);
                }

                check(&grant, &endpoint, &op)?;
                if matches!(action, Action::Verify) {
                    // Budget the exact publication receipt for the checked phase.
                    // A prior intent has its own durable checkpoint. Verify the
                    // original inventory but never select another native installation.
                    let checked = op.advance(Phase::Checking);
                    let phase = op.phase;
                    op.phase = Phase::Checking;
                    let publication = op.activate();
                    op.phase = phase;
                    if !self
                        .forks
                        .activation_started(id)
                        .await
                        .map_err(transfer_error)?
                        && let Err(error) = self
                            .forks
                            .prepare_transfer(
                                &root,
                                &op.plan,
                                op.destination,
                                publication,
                                &context.cancellation,
                            )
                            .await
                    {
                        check(&grant, &endpoint, &op)?;
                        return self.installation_error(&op, error).await;
                    }
                    check(&grant, &endpoint, &op)?;
                    self.write(op.destination, vec![checked]).await?;
                    return Ok(receipt(Phase::Checking));
                }
                // A lost reply cannot split the receipt from publication. A second call
                // waits behind this operation and reads Complete without installing again.
                // Match the start path's lock order. A concurrent switch either sees the
                // published session, or finishes choosing the payer before activation.
                let provider = self
                    .released
                    .account_switch
                    .hold_transfer_activation(&op.plan)
                    .await;
                let session = self.transition_lock.acquire(op.destination).await;
                check(&grant, &endpoint, &op)?;
                let outcome = self
                    .hosted
                    .with_grant(&grant, async {
                        Ok(self
                            .forks
                            .activate_transfer(
                                &root,
                                &op.plan,
                                op.destination,
                                op.activate(),
                                &self.move_marker,
                            )
                            .await)
                    })
                    .await?;
                drop(session);
                drop(provider);
                // A lost reply can follow a committed activation. If even the receipt
                // read fails, let the followers check durable ownership independently.
                let released = outcome.is_ok()
                    || match self.operation(id).await {
                        Ok(current) => current.is_some_and(|op| op.phase == Phase::Complete),
                        Err(error) => {
                            super::outgoing::log_error(&error);
                            true
                        }
                    };
                if released {
                    tokio::spawn(self.released.clone().follow(op.destination, true));
                    self.notify(op.destination);
                    self.watch_wake.notify_one();
                    self.wake();
                }
                if let Err(error) = outcome {
                    check(&grant, &endpoint, &op)?;
                    return self.installation_error(&op, error).await;
                }
                Ok(receipt(Phase::Complete))
            },
            |_| {},
        )
        .await
        .map_err(internal)?
    }

    async fn installation_error(
        &self,
        op: &Operation,
        error: TransferError,
    ) -> Result<Receipt, HandlerError> {
        // Only a positive comparison against the prepared workspace can justify
        // handback here. A disk, Git or connection error leaves the operation retryable.
        if matches!(
            error,
            TransferError::Workspace(WorkspaceError::Conflict | WorkspaceError::Changed)
        ) {
            self.retire_preparation(op, Retirement::WorkspaceConflict)
                .await?;
            return Ok(receipt(Phase::Canceled));
        }
        Err(transfer_error(error))
    }
}

fn check_ready(
    grant: &RemoteGrant,
    endpoint: &Endpoint,
    context: &HandlerContext,
) -> Result<(), HandlerError> {
    if context.cancellation.is_cancelled() {
        return Err(HandlerError::Canceled);
    }
    if !endpoint.current(grant) {
        return Err(denied());
    }
    Ok(())
}

fn check(grant: &RemoteGrant, endpoint: &Endpoint, op: &Operation) -> Result<(), HandlerError> {
    if !op.incoming
        || op.pin != endpoint.pin
        || op.plan.source_machine_id != endpoint.machine
        || op.plan.machine_id != grant.identity.machine_id
        || !endpoint.current(grant)
    {
        return Err(denied());
    }
    Ok(())
}

fn receipt(phase: Phase) -> Receipt {
    Receipt { phase: Some(phase) }
}
