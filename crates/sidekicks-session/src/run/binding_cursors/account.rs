//! A session's lead and independent agents can change payer on separate queues. Read only the
//! immutable session identity before taking the hold that orders their overlapping writes.

use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::runtime_binding::store::{
    RuntimeBindingStoreError, read_binding, read_bindings_of_runs,
};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;

use super::{RunBindingCursorError, RunBindingCursors};
use crate::agent_tree::sweep::{DescendantStop, SweepRoot, read_descendants};
use crate::run::read::{RunStateReader, session_run_of_row};

const SELECT_BINDING_SESSION_SQL: &str = "
    SELECT runs.run_id, runs.session_id
      FROM runtime_bindings JOIN runs ON runs.run_id = runtime_bindings.run_id
     WHERE runtime_bindings.id = ?";

impl RunBindingCursors {
    /// Hold moves of this session until the write and cursor updates finish. A missing
    /// binding cannot supply a session to lock.
    pub(super) async fn hold_account_move(
        &self,
        binding_id: RuntimeBindingId,
    ) -> Result<KeyHold<'_, SessionId>, RuntimeBindingStoreError> {
        let owner = self
            .pool
            .read(ReadLength::Short, move |reader| {
                reader
                    .prepare_cached(SELECT_BINDING_SESSION_SQL)?
                    .query_row([binding_id.as_str()], session_run_of_row)
                    .optional()?
                    .ok_or(RuntimeBindingStoreError::NoRowToWrite { binding_id })
            })
            .await?;
        Ok(self.account_moves.acquire(owner.session_id).await)
    }

    /// A lead carries earlier lead runs with active helpers or copies. A child carries its own
    /// run and descendants only, including older bindings of those runs. Pinned riders and those
    /// on a different payer stay put.
    pub(super) async fn read_riders(
        &self,
        session_id: SessionId,
        binding_id: RuntimeBindingId,
    ) -> Result<Vec<RuntimeBindingId>, RunBindingCursorError> {
        let read_damaged_from_sequence = Arc::clone(&self.read_damaged_from_sequence);
        let copies: Vec<_> = lock(&self.copies)
            .keys()
            .filter(|(session, _)| *session == session_id)
            .map(|(_, id)| id.clone())
            .collect();
        self.pool
            .read(ReadLength::Long, move |reader| {
                let moved = read_binding(reader, &binding_id)?.ok_or_else(|| {
                    RuntimeBindingStoreError::NoRowToWrite {
                        binding_id: binding_id.clone(),
                    }
                })?;
                let runs = RunStateReader::new(reader);
                let run = runs.read_run_parentage(&moved.run_id)?.ok_or(
                    RunBindingCursorError::RunNotHeld {
                        run_id: moved.run_id,
                    },
                )?;
                if run.session_id != session_id {
                    return Err(RunBindingCursorError::BindingOutsideSession {
                        binding_id,
                        session_id,
                    });
                }
                let root = if run.parent_run_id.is_none() && run.reached_by.is_none() {
                    SweepRoot::Session
                } else {
                    SweepRoot::Run(moved.run_id)
                };
                let read_bound =
                    session_read_bound(&*read_damaged_from_sequence, &session_id, None);
                // Seeding the moved run also stops a nested helper's parent walk at this root.
                let mut ridden = HashSet::from([moved.run_id]);
                for descendant in read_descendants(reader, &session_id, &root, None, read_bound)? {
                    // A bridged or workflow run rides its own binding; a helper the one its
                    // nearest bound ancestor holds, found by the walk up.
                    let mut walked = match descendant.stop {
                        DescendantStop::Run { run_id } => {
                            ridden.insert(run_id);
                            None
                        }
                        DescendantStop::Helper {
                            carrying_run_id, ..
                        } => Some(carrying_run_id),
                    };
                    while let Some(run_id) = walked
                        && ridden.insert(run_id)
                    {
                        walked = runs
                            .read_run_parentage(&run_id)?
                            .and_then(|parentage| parentage.parent_run_id);
                    }
                }
                let ridden: Vec<RunId> = ridden.into_iter().collect();
                let mut riders = read_bindings_of_runs(reader, &ridden)?;
                if root == SweepRoot::Session {
                    for copy_binding_id in copies {
                        if !riders.iter().any(|rider| rider.id == copy_binding_id)
                            && let Some(copy_binding) = read_binding(reader, &copy_binding_id)?
                        {
                            riders.push(copy_binding);
                        }
                    }
                }
                let left = &moved.spawn_config.provider_account_id;
                Ok(riders
                    .into_iter()
                    .filter(|rider| {
                        rider.id != binding_id
                            && rider.provider_name == moved.provider_name
                            && rider.spawn_config.provider_account_id == *left
                            && !rider.spawn_config.is_account_pinned
                    })
                    .map(|rider| rider.id)
                    .collect())
            })
            .await
    }
}
