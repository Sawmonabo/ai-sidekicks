//! A single read selects the prompt, the exact caller and the run whose checkout
//! the provider uses. A later steer cannot redirect any part of the request.

use std::error::Error;
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::state::RunState;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_provider::port::edit_checkpoint::{EditCaller, EditCheckpointRequest};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::working_folder::WorkingFolderReadError;
use sidekicks_workspace::wsl::distribution_place;
use tokio::sync::OnceCell;

use super::{EditCheckpointReadError, EditCheckpoints};
use crate::checkpoints::store::newest_checkpoint;
use crate::run::checkout::{RunCheckout, checkout_owner, read_command_checkout};
use crate::run::read::{RunStateReader, read_session_live_runs};

pub(super) struct Selection {
    pub(super) request: EditCheckpointRequest,
    pub(super) point: SnapshotId,
    pub(super) caller: Option<RunId>,
    original: Option<RunCheckout>,
    verified: OnceCell<Option<RunCheckout>>,
    // A timeout can interrupt the original target between workflow attribution
    // and enqueueing its version. The remainder must not repeat either effect.
    pub(super) root_noted: OnceLock<()>,
    pub(super) root_submitted: OnceLock<()>,
}

impl EditCheckpoints {
    pub(super) async fn select(
        &self,
        request: EditCheckpointRequest,
    ) -> Result<Option<Selection>, EditCheckpointReadError> {
        let damaged = Arc::clone(&self.read_damaged_from_sequence);
        let session_id = request.session_id;
        let identity = request.caller;
        let found = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let Some(newest) = newest_checkpoint(reader, session_id)? else {
                    return Ok::<_, EditCheckpointReadError>(None);
                };
                let bound = session_read_bound(&*damaged, &session_id, None);
                let caller = live_caller(reader, session_id, identity, bound)?;
                let checkout = caller.and_then(|run| {
                    execution_checkout(reader, session_id, run)
                        .inspect_err(|error| {
                            tracing::warn!(
                                %session_id,
                                error = error as &(dyn Error + 'static),
                                "the edit's checkout could not be read"
                            )
                        })
                        .ok()
                        .flatten()
                });
                snapshot.commit()?;
                Ok(Some((newest.checkpoint.checkpoint_id, caller, checkout)))
            })
            .await?;
        let Some((point, caller, checkout)) = found else {
            tracing::warn!(%session_id, "the edit has no checkpoint");
            return Ok(None);
        };
        let original = checkout.filter(|checkout| {
            distribution_place(checkout.place.as_ref()) == request.distribution.as_ref()
        });
        Ok(Some(Selection {
            request,
            point,
            caller,
            original,
            verified: OnceCell::new(),
            root_noted: OnceLock::new(),
            root_submitted: OnceLock::new(),
        }))
    }
}

impl Selection {
    // A tree walk and every individual capture share the same verified identity.
    // An uncovered report needs only the original selection, never this disk work.
    pub(super) async fn checkout(&self, service: &EditCheckpoints) -> Option<&RunCheckout> {
        self.verified
            .get_or_init(|| async {
                let mut checkout = self.original.clone()?;
                let place = checkout.place.as_ref();
                let bind = async {
                    if checkout.source.is_unbound_git() {
                        checkout.source = CheckoutSource::bind_git(
                            &service.git,
                            place,
                            &checkout.source.execution_root,
                        )
                        .await?;
                    }
                    checkout.source.verify_bound(&service.git, place).await
                };
                bind.await
                    .inspect_err(|error| {
                        tracing::warn!(
                            session_id = %self.request.session_id,
                            error = error as &(dyn Error + 'static),
                            "the edit's checkout could not be verified"
                        )
                    })
                    .ok()?;
                Some(checkout)
            })
            .await
            .as_ref()
    }
}

fn live_caller(
    reader: &rusqlite::Connection,
    session: SessionId,
    identity: EditCaller,
    bound: i64,
) -> rusqlite::Result<Option<RunId>> {
    match identity {
        EditCaller::Unidentified => Ok(None),
        EditCaller::Run(id) => Ok(RunStateReader::new(reader)
            .read_run_parentage(&id)?
            .filter(|run| {
                run.session_id == session
                    && !run.state.is_terminal()
                    && run.state != RunState::Queued
            })
            .map(|_| id)),
        EditCaller::Agent(_) | EditCaller::Session => {
            let mut live = read_session_live_runs(reader, &session, bound)?
                .into_iter()
                .filter(|run| run.state != RunState::Queued)
                .filter(|run| match identity {
                    EditCaller::Agent(agent) => run.agent_id == Some(agent),
                    _ => run.parent_run_id.is_none(),
                });
            Ok(live
                .next()
                .filter(|_| live.next().is_none())
                .map(|run| run.run_id))
        }
    }
}

fn execution_checkout(
    reader: &rusqlite::Connection,
    session: SessionId,
    run: RunId,
) -> Result<Option<RunCheckout>, WorkingFolderReadError> {
    let Some((owner, checkout)) = checkout_owner(reader, run, None)? else {
        return Ok(None);
    };
    if RunStateReader::new(reader)
        .read_run_parentage(&owner)?
        .is_none_or(|row| row.session_id != session || row.state == RunState::Queued)
    {
        return Ok(None);
    }
    match checkout {
        Some(checkout) => Ok(Some(checkout)),
        None => read_command_checkout(reader, session, owner.into()),
    }
}
