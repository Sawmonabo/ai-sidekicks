//! The workflow methods served through the daemon's engine, sessions and stored run records.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::run::queue::AgentQueueItemCreateRequest;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowCommandExecute, WorkflowCommandExecuteRequest,
};
use sidekicks_contracts::workflow::kind::WorkflowKindList;
use sidekicks_contracts::workflow::run::control::{WorkflowRunCancel, WorkflowRunResume};
use sidekicks_contracts::workflow::run::step::methods::{
    WorkflowFixSessionCreate, WorkflowFixSessionCreateResponse, WorkflowStepTabArtifactCreate,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{HandlerContext, HandlerError};
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_provider::driver::ProviderDescriptorLookup;
use sidekicks_queue::service::RunQueue;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_workflow::agent_tools::callback::{WorkflowToolError, WorkflowTools};
use sidekicks_workflow::engine::{SessionForWorkflow, WorkflowEngine};
use sidekicks_workflow::runs::deletion::WorkflowRunDeletion;
use sidekicks_workflow::runs::store::WorkflowFixSession;
use sidekicks_workflow::runs::store::register_run_reads;
use sidekicks_workflow::triggers::WorkflowTriggers;

/// Shared services the workflow methods use on this daemon.
pub(crate) struct WorkflowMethodSources {
    /// The command handlers shared with agent tools.
    pub(crate) tools: WorkflowTools,
    /// Records the result in the invoking session.
    pub(crate) appender: Arc<SessionEventAppender>,
    /// The running engine.
    pub(crate) engine: Arc<WorkflowEngine>,
    /// The daemon's enabled triggers.
    pub(crate) triggers: WorkflowTriggers,
    /// Readers for run history and waits.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Reuses or creates the session of a workflow started outside a chat.
    pub(crate) creation: Arc<SessionCreation>,
    /// Sends a failed step to the new session through ordinary first-send admission.
    pub(crate) queue: Arc<RunQueue>,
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
        tools,
        appender,
        engine,
        triggers,
        pool,
        creation,
        queue,
        deletion,
        find_descriptor,
    } = sources;
    let commands = Arc::new(tools);
    let tabs = Arc::clone(&engine);
    builder.register::<WorkflowStepTabArtifactCreate, _>(move |request, _| {
        let engine = Arc::clone(&tabs);
        async move { engine.create_tab_artifact(request).await }.boxed()
    })?;
    let repairs = Arc::new(KeyedLock::new());
    let repair_tools = Arc::clone(&commands);
    let repair_sessions = Arc::clone(&creation);
    builder.register::<WorkflowFixSessionCreate, _>(
        move |step: WorkflowStepKey, context: HandlerContext| {
            let repairs = Arc::clone(&repairs);
            let tools = Arc::clone(&repair_tools);
            let sessions = Arc::clone(&repair_sessions);
            let queue = Arc::clone(&queue);
            async move {
                let device = context.calling_device(WorkflowFixSessionCreate::DESCRIPTOR.method)?;
                let run = step.workflow_run_id;
                repairs
                    .run_held(
                        run,
                        async move {
                            open_fix_session(&tools, &sessions, &queue, &step, device).await
                        },
                        move |answer| {
                            if let Err(error) = answer {
                                tracing::error!(
                                    %run, %error,
                                    "opening a fix session failed after its caller disconnected"
                                );
                            }
                        },
                    )
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?
            }
            .boxed()
        },
    )?;
    let reads = Arc::clone(&pool);
    builder.register::<WorkflowCommandExecute, _>(
        move |request: WorkflowCommandExecuteRequest, context: HandlerContext| {
            let commands = Arc::clone(&commands);
            let appender = Arc::clone(&appender);
            let reads = Arc::clone(&reads);
            async move {
                let device = context.calling_device(WorkflowCommandExecute::DESCRIPTOR.method)?;
                let session_id = request.session_id;
                let present = reads
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(session_exists(
                            reader,
                            &session_id,
                        )?)
                    })
                    .await
                    .map_err(HandlerError::Internal)?;
                if !present {
                    return Err(session_not_found(&session_id).into());
                }
                let result = match commands.session_command(device, request.command).await {
                    Ok(message)
                    | Err(
                        WorkflowToolError::Refused(message) | WorkflowToolError::Denied(message),
                    ) => message,
                    Err(WorkflowToolError::Fault(error)) => {
                        return Err(HandlerError::Internal(error));
                    }
                };
                let notice = SessionNotice::WorkflowCommand {
                    session_id,
                    message: NonEmptyText::new(result)
                        .expect("each command has a result or a reason"),
                };
                let draft = SessionEventDraft::of_session(
                    session_id,
                    &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
                )
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                appender
                    .append(draft, SessionEventLinkage::default())
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                Ok(EmptyPayload {})
            }
            .boxed()
        },
    )?;
    deletion.register(builder)?;
    engine.register_wait_methods(builder)?;
    register_run_reads(
        builder,
        pool,
        Arc::new(move |provider| {
            find_descriptor(provider).map(|descriptor| (descriptor.name, descriptor.plan_words()))
        }),
        &engine,
        &triggers,
        sidekicks_session::directory::lookups::session_exists,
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
        async move { engine.cancel(request, None).await }.boxed()
    })?;
    builder.register::<WorkflowRunResume, _>(move |request, _| {
        let engine = Arc::clone(&engine);
        async move { engine.resume(request, None).await }.boxed()
    })
}

async fn open_fix_session(
    tools: &WorkflowTools,
    sessions: &SessionCreation,
    queue: &RunQueue,
    step: &WorkflowStepKey,
    device: DeviceId,
) -> Result<WorkflowFixSessionCreateResponse, HandlerError> {
    let session_id = match tools.engine.fix_session(step).await? {
        WorkflowFixSession::Open(id) => id,
        WorkflowFixSession::Send(fix) => {
            let default_provider = if fix.pending.is_none() && fix.provider.is_none() {
                (tools.default_provider)().await?
            } else {
                None
            };
            let (session_id, key) = sessions.start_repair(&fix, default_provider).await?;
            queue
                .create(
                    AgentQueueItemCreateRequest {
                        session_id,
                        retry_turn: None,
                        first_send: None,
                        to: None,
                        mentions: Vec::new(),
                        file_mentions: Vec::new(),
                        workspace_id: None,
                        client_idempotency_key: key,
                        content: fix.message,
                        attachments: None,
                        skills: None,
                        replaces_queue_item_id: None,
                        answers_question_id: None,
                        output_speed_for_turn: None,
                    },
                    device,
                )
                .await?;
            session_id
        }
    };
    Ok(WorkflowFixSessionCreateResponse { session_id })
}
