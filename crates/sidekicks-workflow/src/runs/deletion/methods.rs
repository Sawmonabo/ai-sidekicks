//! Run deletion, its preview and the Keep mark use the same eligibility checks and folder holds.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::wire::True;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::run::records::{
    WorkflowRunDelete, WorkflowRunKeepUpdate, WorkflowRunPurge, WorkflowRunPurgePreview,
};
use sidekicks_contracts::workflow::run::retention::{
    WorkflowRunDeleteResponse, WorkflowRunPurgeResponse,
};
use sidekicks_ipc::registry::{HandlerContext, MethodRegistryBuilder, RegistrationError};

use super::WorkflowRunDeletion;

impl WorkflowRunDeletion {
    /// Registers the run retention methods. Fails when a method is already registered.
    pub fn register(
        self: Arc<Self>,
        registry: &mut MethodRegistryBuilder,
    ) -> Result<(), RegistrationError> {
        let deletion = Arc::clone(&self);
        registry.register::<WorkflowRunDelete, _>(move |request, _: HandlerContext| {
            let deletion = Arc::clone(&deletion);
            async move {
                let deleted = deletion.delete(request.workflow_run_id).await?;
                Ok(WorkflowRunDeleteResponse {
                    workflow_run_id: deleted,
                    deleted: True::default(),
                })
            }
            .boxed()
        })?;
        let deletion = Arc::clone(&self);
        registry.register::<WorkflowRunPurgePreview, _>(move |request, _: HandlerContext| {
            let deletion = Arc::clone(&deletion);
            async move {
                Ok(deletion
                    .preview_delete_older_than(&request.older_than)
                    .await?)
            }
            .boxed()
        })?;
        let deletion = Arc::clone(&self);
        registry.register::<WorkflowRunPurge, _>(move |request, _: HandlerContext| {
            let deletion = Arc::clone(&deletion);
            async move {
                let deleted = deletion.delete_older_than(&request.older_than).await?;
                Ok(WorkflowRunPurgeResponse {
                    deleted_count: SafeInt::from_usize(deleted.len()),
                })
            }
            .boxed()
        })?;
        registry.register::<WorkflowRunKeepUpdate, _>(move |request, _: HandlerContext| {
            let deletion = Arc::clone(&self);
            async move { Ok(deletion.set_keep(request).await?) }.boxed()
        })
    }
}
