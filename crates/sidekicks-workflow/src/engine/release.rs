//! A run keeps its workspace and its package versions until its ending commits.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_workspace::run_setup_gates::execution_root::context::SessionRunBinder;

use super::event_record::{EngineFault, RunEngineRecord};
use crate::packages::CodePackages;

/// The two resources a run's ending may release, including a cancel outside the live set.
#[derive(Clone)]
pub(crate) struct RunRelease {
    /// Tells sessions when a released execution context no longer holds a tree.
    pub(super) binder: Arc<dyn SessionRunBinder>,
    /// Records guest installations released after the last pinned run ends.
    pub(super) writer: Arc<DatabaseWriter>,
    /// Keeps the package versions still in use by this definition or any of its other runs.
    pub(super) packages: Arc<CodePackages>,
}

impl RunRelease {
    /// Signals the release immediately. Its sweep can run off the turn's path.
    pub(super) fn sweep(
        &self,
        pool: Arc<DatabaseReadPool>,
        session_id: SessionId,
        definition_id: WorkflowDefinitionId,
        is_bound: bool,
        record: RunEngineRecord,
    ) -> impl Future<Output = ()> + Send + use<> {
        self.binder.note_context_changed(session_id);
        let Self {
            binder,
            packages,
            writer,
        } = self.clone();
        async move {
            if is_bound && let Err(error) = binder.sweep_released_run(session_id).await {
                record
                    .fault(None, EngineFault::RemovedTreeSweepFailed, &error)
                    .await;
            }
            if let Err(error) = packages.prune(&pool, &writer, definition_id).await {
                record
                    .fault(None, EngineFault::PackagePruneFailed, &*error)
                    .await;
            }
        }
    }
}
