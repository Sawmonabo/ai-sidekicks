//! The workflow methods served through the daemon's engine, sessions and stored run records.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::workflow::kind::WorkflowKindList;
use sidekicks_contracts::workflow::run::control::{WorkflowRunCancel, WorkflowRunResume};
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_session::create::SessionCreation;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workflow::engine::{SessionForWorkflow, WorkflowEngine};
use sidekicks_workflow::runs::deletion::WorkflowRunDeletion;
use sidekicks_workflow::runs::store::register_run_reads;
use sidekicks_workflow::triggers::WorkflowTriggers;

/// Shared services the workflow methods use on this daemon.
pub(crate) struct WorkflowMethodSources {
    /// The running engine.
    pub(crate) engine: Arc<WorkflowEngine>,
    /// The daemon's enabled triggers.
    pub(crate) triggers: WorkflowTriggers,
    /// Readers for run history and waits.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Reuses or creates the session of a workflow started outside a chat.
    pub(crate) creation: Arc<SessionCreation>,
    /// Removes runs with their workspaces and snapshots.
    pub(crate) deletion: Arc<WorkflowRunDeletion>,
    /// Names the provider and plans of a spent account.
    pub(crate) find_descriptor: ProviderDescriptorLookup,
}

/// Registers workflow calls, failing if another handler has already claimed one.
pub(crate) fn register_workflow_methods(
    builder: &mut MethodRegistryBuilder,
    sources: WorkflowMethodSources,
) -> Result<(), RegistrationError> {
    let WorkflowMethodSources {
        engine,
        triggers,
        pool,
        creation,
        deletion,
        find_descriptor,
    } = sources;
    deletion.register(builder)?;
    engine.register_wait_methods(builder)?;
    register_run_reads(
        builder,
        pool,
        Arc::new(move |provider| {
            find_descriptor(provider).map(|descriptor| (descriptor.name, descriptor.plan_words()))
        }),
    )?;
    let sessions: SessionForWorkflow = Arc::new(move |definition_id, name| {
        let creation = Arc::clone(&creation);
        async move { Ok(creation.for_workflow(definition_id, name).await?) }.boxed()
    });
    triggers.register(builder, Arc::clone(&sessions))?;
    engine.register_starts(builder, sessions)?;
    let kinds = Arc::clone(&engine);
    builder.register::<WorkflowKindList, _>(move |_, _| {
        let response = kinds.kinds();
        async move { Ok(response) }.boxed()
    })?;
    let cancel = Arc::clone(&engine);
    builder.register::<WorkflowRunCancel, _>(move |request, _| {
        let engine = Arc::clone(&cancel);
        async move { engine.cancel(request).await }.boxed()
    })?;
    builder.register::<WorkflowRunResume, _>(move |request, _| {
        let engine = Arc::clone(&engine);
        async move { engine.resume(request).await }.boxed()
    })
}
