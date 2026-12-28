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
use sidekicks_std::keyed_lock::read_write::KeyReadHold;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::stored_column::text_column;

use super::store::{Operation, statement};
use super::{
    Endpoint, RemoteGrant, SessionTransfers, blocks, changed, denied, digest, internal, refuse,
    transfer_error,
};

#[derive(Clone, Copy)]
enum Action {
    Verify,
    Activate,
    Discard,
}

impl SessionTransfers {
    pub(super) async fn prepare(
        self: Arc<Self>,
        request: SessionTransferPrepareRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        let (grant, endpoint) = self.peer(&context).await?;
        let id = request.plan.transfer_id;
        let lock = self.operations.clone();
        lock.run_held(
            id,
            async move {
                let _drain = self.staging.write(id).await;
                let plan = &request.plan;
                if plan.source_machine_id != endpoint.machine
                    || plan.machine_id != grant.identity.machine_id
                    || plan.project_id.is_some() != plan.repo_mount_id.is_some()
                    || (plan.mode == Mode::Move)
                        != (request.destination_session_id == plan.session_id)
                    || (plan.mode == Mode::Copy && request.ownership_revision.get() != 1)
                    || (plan.project_id.is_none() && plan.files.is_some())
                    || !endpoint.current(&grant)
                {
                    return Err(denied());
                }
                let key = digest(&request)?;
                let mut op = if let Some(known) = self.operation(id).await? {
                    check(&grant, &endpoint, &known)?;
                    if key != known.request {
                        return Err(denied());
                    }
                    known
                } else {
                    self.validate_target(plan).await?;
                    let op = Operation {
                        plan: request.plan,
                        destination: request.destination_session_id,
                        incoming: true,
                        revision: request.ownership_revision,
                        phase: Phase::Sending,
                        pin: endpoint.pin.clone(),
                        request: key,
                        inventory: Some(request.inventory_digest),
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
                    if !endpoint.current(&grant) {
                        return Err(denied());
                    }
                    self.hosted
                        .with_grant(
                            &grant,
                            self.write(op.destination, vec![guard, op.insert()?]),
                        )
                        .await?;
                    op
                };
                if op.phase == Phase::Sending {
                    self.allocate(&mut op).await?;
                }
                check(&grant, &endpoint, &op)?;
                Ok(receipt(op.phase))
            },
            |_| {},
        )
        .await
        .map_err(internal)?
    }

    pub(super) async fn receive_blocks(
        &self,
        id: &SessionTransferId,
        context: &HandlerContext,
    ) -> Result<(StoredTree, KeyReadHold<'_, SessionTransferId>), HandlerError> {
        let id = *id;
        let hold = self.staging.read(id).await;
        let (grant, endpoint) = self.peer(context).await?;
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
        if !endpoint.current(&grant) {
            return Err(denied());
        }
        Ok((selected, hold))
    }

    pub(super) async fn receipt(
        &self,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        let (grant, endpoint) = self.peer(&context).await?;
        let Some(op) = self.operation(request.transfer_id).await? else {
            return Ok(Receipt { phase: None });
        };
        check(&grant, &endpoint, &op)?;
        Ok(receipt(op.phase))
    }

    pub(super) async fn verify(
        self: Arc<Self>,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        self.apply(request, context, Action::Verify).await
    }

    pub(super) async fn activate(
        self: Arc<Self>,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        self.apply(request, context, Action::Activate).await
    }

    pub(super) async fn discard(
        self: Arc<Self>,
        request: SessionTransferRequest,
        context: HandlerContext,
    ) -> Result<Receipt, HandlerError> {
        self.apply(request, context, Action::Discard).await
    }

    async fn apply(
        self: Arc<Self>,
        request: SessionTransferRequest,
        context: HandlerContext,
        action: Action,
    ) -> Result<Receipt, HandlerError> {
        let (grant, endpoint) = self.peer(&context).await?;
        let id = request.transfer_id;
        let lock = self.operations.clone();
        lock.run_held(
            id,
            async move {
                let _drain = self.staging.write(id).await;
                let Some(op) = self.operation(id).await? else {
                    return Ok(Receipt { phase: None });
                };
                check(&grant, &endpoint, &op)?;
                if matches!(op.phase, Phase::Complete | Phase::Canceled | Phase::Failed) {
                    return Ok(receipt(op.phase));
                }
                if matches!(action, Action::Discard) {
                    if !matches!(op.phase, Phase::Sending | Phase::Checking) {
                        return Err(denied());
                    }
                    if op.storage.is_some() {
                        let root = self.storage(&op).await?;
                        self.forks
                            .abort_transfer(root.path(), &op.plan, op.destination)
                            .await
                            .map_err(transfer_error)?;
                    }
                    self.write(op.destination, vec![op.cancel(None)]).await?;
                    self.wake();
                    return Ok(receipt(Phase::Canceled));
                }
                let root = self.storage(&op).await?;
                if !matches!(op.phase, Phase::Sending | Phase::Checking) {
                    return Err(changed());
                }
                if matches!(action, Action::Activate) && op.phase != Phase::Checking {
                    return Err(refuse(
                        "Check the received files before opening the session",
                    ));
                }
                if let Err(error) = blocks::verify(&self, &id, &root).await {
                    if op.phase == Phase::Checking {
                        self.write(op.destination, vec![op.advance(Phase::Sending)])
                            .await?;
                    }
                    return Err(error);
                }
                self.validate_target(&op.plan).await?;
                check(&grant, &endpoint, &op)?;
                if matches!(action, Action::Verify) {
                    self.forks
                        .prepare_transfer(
                            root.path(),
                            &op.plan,
                            op.destination,
                            self.payloads.as_ref(),
                        )
                        .await
                        .map_err(transfer_error)?;
                    check(&grant, &endpoint, &op)?;
                    self.write(op.destination, vec![op.advance(Phase::Checking)])
                        .await?;
                    return Ok(receipt(Phase::Checking));
                }
                // A lost reply cannot split the receipt from publication. A second call
                // waits behind this operation and reads Complete without installing again.
                let _session = self.transition_lock.acquire(op.destination).await;
                check(&grant, &endpoint, &op)?;
                self.hosted
                    .with_grant(&grant, async {
                        self.forks
                            .activate_transfer(
                                root.path(),
                                &op.plan,
                                op.destination,
                                self.payloads.as_ref(),
                                op.activate(),
                            )
                            .await
                            .map_err(transfer_error)
                    })
                    .await?;
                self.notify(op.destination);
                self.watch_wake.notify_one();
                self.wake();
                Ok(receipt(Phase::Complete))
            },
            |_| {},
        )
        .await
        .map_err(internal)?
    }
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
