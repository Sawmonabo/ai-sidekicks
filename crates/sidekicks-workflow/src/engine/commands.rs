//! Starts from the socket and agent tools. A command holds its key through the receipt, the run's
//! transaction and delivery to the tick, even when the connection closes during the transaction.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::workflow::definition::content_hash::hash_canonical_json;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowContentHash, WorkflowDefinitionId, WorkflowName, WorkflowNode, WorkflowNodeId,
    WorkflowTriggerNode, WorkflowVersionId,
};
use sidekicks_contracts::workflow::run::control::{
    WorkflowNodeExecute, WorkflowNodeExecuteRequest, WorkflowNodeExecuteResponse,
    WorkflowRequestableRunMode, WorkflowRunIdempotencyConflictDetails, WorkflowRunRerun,
    WorkflowRunRetry as Retry, WorkflowRunRetryResponse, WorkflowRunStart as Start,
    WorkflowRunStartRequest, WorkflowRunStartResponse, WorkflowRunStartStatus,
};
use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::records::WorkflowNewRunHoldUpdate;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowStartedBy, WorkflowTriggerKind,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};
use tokio::sync::mpsc;

use super::WorkflowEngine;
use super::controls::WorkflowRunControlError;
use super::start::{
    StartedRun, WorkflowRunRetry, WorkflowRunStart, WorkflowRunStartError, WorkflowRunStarter,
    WorkflowStartArrival, WorkflowStartOutcome,
};
use super::tick::turns::EngineTickInput;
use crate::not_found::{WorkflowNotFound, WorkflowVersionAddress};

const ROUTE_SQL: &str = "SELECT definition.id, definition.name,
    json_extract(version.definition_body, '$.trigger')
  FROM workflow_versions AS version
  JOIN workflow_definitions AS definition ON definition.id = version.definition_id
  WHERE version.id = ?1";

const RECEIPT_SQL: &str =
    "SELECT request_hash, workflow_run_id, source_workflow_run_id, response_json
  FROM workflow_run_receipts WHERE client_idempotency_key = ?1";

/// The place chosen for an unattended run, including its exact named mount if any.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowPlacement {
    /// The provider setting is outside the saved version.
    pub provider: Option<ProviderId>,
    /// The project mount at selection, absent for a run in its own folder.
    pub mount: Option<RepoMountId>,
    /// The owning installation or attached project location.
    pub place: Option<Place>,
}

/// An existing session or a first-run reservation. Dropping it never creates a session.
pub struct WorkflowSession<'a> {
    /// The id used in this run's checks and events.
    pub id: SessionId,
    /// The newest version when the reservation was read.
    pub version: WorkflowVersionId,
    /// Where this run will execute.
    pub placement: WorkflowPlacement,
    /// The first run holds the workflow's claim until it is accepted or dropped.
    pub create: Option<Box<WorkflowReservation<'a>>>,
}

/// A session in preparation for its first run. The reservation holds the
/// definition lock through admission and any cleanup of an unused session.
pub struct WorkflowReservation<'a> {
    /// The provisioning row needed to bind a workspace or publish payloads.
    pub created: SessionEventDraft,
    /// The claim, name and activation to publish with the first run.
    pub activation: SessionEventLinkage,
    /// Closes only this unused reservation on refusal or a chain hold.
    pub retire: BoxFuture<'a, Result<(), HandlerError>>,
}

/// Resolves the session holding runs a chat did not request.
pub trait SessionForWorkflow: Send + Sync {
    /// Fails if the workflow or its named project cannot be resolved.
    fn for_workflow(
        &self,
        definition_id: WorkflowDefinitionId,
        name: WorkflowName,
        project: Option<ProjectId>,
    ) -> BoxFuture<'_, Result<WorkflowSession<'_>, HandlerError>>;
}

/// Holds one place on the tick while the caller completes authorization and starts the run.
pub(crate) struct StartPermit<'a> {
    starter: &'a WorkflowRunStarter,
    pub(super) slot: mpsc::Permit<'a, EngineTickInput>,
}

struct RunCommands {
    engine: Arc<WorkflowEngine>,
    sessions: Arc<dyn SessionForWorkflow>,
}

struct Route {
    definition_id: WorkflowDefinitionId,
    name: WorkflowName,
    trigger: WorkflowTriggerNode,
}

/// The answer written with a run. The hash covers the method as well as the request.
#[derive(Clone, Debug)]
pub(crate) struct RunReceipt {
    /// Socket cancellation stays with the pending command, outside the stored response.
    pub(super) cancellation: Option<AppendCancellation>,
    /// The stable operation whose start and replay share a place in the queue.
    pub(crate) key: ClientUuid,
    hash: WorkflowContentHash,
    source: Option<WorkflowRunId>,
    retry: bool,
    /// Whether the run works in a folder of its own, independent of its session's checkout.
    pub(super) own_folder: bool,
    /// The exact nodes the engine selected, so a resend never has to plan the node run again.
    pub(super) node_plan: Option<(Vec<WorkflowNodeId>, Vec<WorkflowNodeId>)>,
}

impl WorkflowEngine {
    /// Reserves a place before the run's write. Fails when the engine has closed.
    pub(crate) async fn reserve(&self) -> Result<StartPermit<'_>, HandlerError> {
        let slot = self
            .inbox
            .reserve()
            .await
            .map_err(|_closed| WorkflowRunControlError::EngineGone)?;
        Ok(StartPermit {
            starter: &self.starter,
            slot,
        })
    }

    /// Registers the scheduler switch and keyed starts. A start outside chat gets the
    /// workflow's own session. Fails when a method is already registered.
    pub fn register_starts(
        self: &Arc<Self>,
        builder: &mut MethodRegistryBuilder,
        sessions: Arc<dyn SessionForWorkflow>,
    ) -> Result<(), RegistrationError> {
        let queue = Arc::clone(&self.starts);
        builder.register_ordered::<WorkflowNewRunHoldUpdate, _, _, _>(
            move |_, request| Ok(queue.set(request.held)),
            |state| futures::future::ready(Ok(state)).boxed(),
        )?;
        let commands = Arc::new(RunCommands {
            engine: Arc::clone(self),
            sessions,
        });
        commands.register::<Start, _>(
            builder,
            |request| (&request.client_idempotency_key, None),
            |commands, request, device, receipt| async move {
                let (start, session, permit) =
                    commands.admit(request, device, receipt, false).await?;
                permit.start(start, session).await
            },
        )?;
        commands.register::<WorkflowNodeExecute, _>(
            builder,
            |request| (&request.client_idempotency_key, None),
            |commands, request, device, receipt| async move {
                commands.execute(request, device, receipt).await
            },
        )?;
        commands.register::<Retry, _>(
            builder,
            |request| {
                (
                    &request.client_idempotency_key,
                    Some(request.workflow_run_id),
                )
            },
            |commands, request, device_id, receipt| async move {
                let permit = commands.reserve(receipt.socket()).await?;
                let source_run_id = request.workflow_run_id;
                let run = permit
                    .starter
                    .retry(WorkflowRunRetry {
                        receipt: Some(receipt),
                        source_run_id,
                        from_node_id: request.from_node_id,
                        started_by: WorkflowStartedBy::User { device_id },
                    })
                    .await?;
                let response = run.dispatch(permit.slot);
                Ok(retry_response(response.workflow_run_id, source_run_id))
            },
        )?;
        commands.register::<WorkflowRunRerun, _>(
            builder,
            |request| {
                (
                    &request.client_idempotency_key,
                    Some(request.workflow_run_id),
                )
            },
            |commands, request, device_id, receipt| async move {
                let permit = commands.reserve(receipt.socket()).await?;
                let run = permit
                    .starter
                    .rerun(
                        request.workflow_run_id,
                        WorkflowStartedBy::User { device_id },
                        receipt,
                    )
                    .await?;
                permit.submit(run)
            },
        )
    }
}

impl StartPermit<'_> {
    /// Writes a whole run and submits it, or returns its start refusal.
    pub(crate) async fn start(
        self,
        start: WorkflowRunStart,
        session: Option<WorkflowSession<'_>>,
    ) -> Result<WorkflowRunStartResponse, HandlerError> {
        let outcome = self.starter.start(start, session).await?;
        self.submit(outcome)
    }

    /// Executes the starter's node plan or returns the same refusal as a whole run.
    pub(crate) async fn execute(
        self,
        start: WorkflowRunStart,
        node: WorkflowNodeRun,
        session: Option<WorkflowSession<'_>>,
    ) -> Result<WorkflowNodeExecuteResponse, HandlerError> {
        let started = self.starter.start_node_run(start, node, session).await?;
        let run = self.submit(started.outcome)?;
        Ok(node_response(
            run.workflow_run_id,
            started.executed_node_ids,
            started.reused_node_ids,
        ))
    }

    fn submit(
        self,
        outcome: WorkflowStartOutcome,
    ) -> Result<WorkflowRunStartResponse, HandlerError> {
        match outcome {
            WorkflowStartOutcome::Started(run) => Ok(run.dispatch(self.slot)),
            WorkflowStartOutcome::HeldOnChain { chain_root_run_id } => Err(DomainError::new(
                format!("The chain starting at {chain_root_run_id} needs approval to keep going."),
                RefusalCode::WorkflowRunStartDenied,
            )
            .into()),
        }
    }
}

impl StartedRun {
    /// Hands a committed run to the tick without an intervening cancellation point.
    pub(super) fn dispatch(
        self,
        permit: mpsc::Permit<'_, EngineTickInput>,
    ) -> WorkflowRunStartResponse {
        let response = start_response(self.scope.run_id, self.scope.session_id);
        permit.send(EngineTickInput::Started(self));
        response
    }
}

impl RunCommands {
    fn register<M, Work>(
        self: &Arc<Self>,
        builder: &mut MethodRegistryBuilder,
        identify: fn(&M::Params) -> (&ClientUuid, Option<WorkflowRunId>),
        start: fn(Arc<Self>, M::Params, DeviceId, RunReceipt) -> Work,
    ) -> Result<(), RegistrationError>
    where
        M: Method + 'static,
        M::Params: Clone + Send + 'static,
        M::Result: Send + 'static,
        Work: Future<Output = Result<M::Result, HandlerError>> + Send + 'static,
    {
        let method = M::DESCRIPTOR.method;
        let queue = Arc::clone(&self.engine.starts);
        let commands = Arc::clone(self);
        builder.register_ordered::<M, _, _, _>(
            move |context, request| {
                // Take a position before receipt reads or task scheduling can reorder calls.
                let device = context.calling_device(method)?;
                let pending = queue.pending(Some(identify(request).0));
                Ok((
                    pending,
                    request.clone(),
                    device,
                    context.cancellation.clone(),
                ))
            },
            move |(pending, request, device, cancellation)| {
                let commands = Arc::clone(&commands);
                let keys = Arc::clone(&commands.engine.starts.keys);
                async move {
                    let (key, source) = identify(&request);
                    let mut receipt = RunReceipt::new(key.clone(), method, &request, source)?;
                    let cancel = AppendCancellation::from(cancellation.clone());
                    receipt.cancellation = Some(cancel.clone());
                    // Answer a replay even while paused. A resend can race the original, so
                    // recheck under the key after release, never holding a key in the queue.
                    let turn = if let Some(pending) = pending {
                        if let Some(answer) = receipt.prior::<M>(&commands.engine).await? {
                            return Ok(answer);
                        }
                        Some(tokio::select! {
                            biased;
                            () = cancellation.cancelled() => return Err(HandlerError::Canceled),
                            turn = pending.wait() => turn?,
                        })
                    } else {
                        None
                    };
                    keys.run_held(
                        receipt.key.clone(),
                        async move {
                            let _turn = turn;
                            match cancel
                                .prepare(receipt.prior::<M>(&commands.engine))
                                .await
                                .ok_or(HandlerError::Canceled)??
                            {
                                Some(response) => Ok(response),
                                None => start(commands, request, device, receipt).await,
                            }
                        },
                        move |answer| {
                            if let Err(error) = answer {
                                tracing::error!(
                                    method,
                                    error = error as &(dyn Error + 'static),
                                    "a workflow start failed after its caller disconnected"
                                );
                            }
                        },
                    )
                    .await
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?
                }
                .boxed()
            },
        )
    }

    async fn execute(
        &self,
        request: WorkflowNodeExecuteRequest,
        device_id: DeviceId,
        receipt: RunReceipt,
    ) -> Result<WorkflowNodeExecuteResponse, HandlerError> {
        let (start, session, permit) = self
            .admit(
                WorkflowRunStartRequest {
                    client_idempotency_key: request.client_idempotency_key,
                    workflow_version_id: request.workflow_version_id,
                    session_id: request.session_id,
                    project_id: request.project_id,
                    input: request.input,
                    mode: Some(WorkflowRequestableRunMode::Manual),
                },
                device_id,
                receipt,
                true,
            )
            .await?;
        let node_run = WorkflowNodeRun {
            node_id: request.node_id,
            scope: request.scope,
        };
        permit.execute(start, node_run, session).await
    }

    async fn reserve(&self, cancel: &AppendCancellation) -> Result<StartPermit<'_>, HandlerError> {
        cancel
            .prepare(self.engine.reserve())
            .await
            .ok_or(HandlerError::Canceled)?
    }

    // Reserve after routing. An armed trigger can hold the workflow's session
    // lock while waiting for a tick permit, so no caller can reverse that order.
    async fn admit(
        &self,
        request: WorkflowRunStartRequest,
        device_id: DeviceId,
        receipt: RunReceipt,
        is_node_run: bool,
    ) -> Result<
        (
            WorkflowRunStart,
            Option<WorkflowSession<'_>>,
            StartPermit<'_>,
        ),
        HandlerError,
    > {
        let cancel = receipt.socket().clone();
        let (start, session) = cancel
            .prepare(self.route(request, device_id, receipt, is_node_run))
            .await
            .ok_or(HandlerError::Canceled)??;
        let permit = self.reserve(&cancel).await?;
        Ok((start, session, permit))
    }

    async fn route(
        &self,
        request: WorkflowRunStartRequest,
        device_id: DeviceId,
        mut receipt: RunReceipt,
        is_node_run: bool,
    ) -> Result<(WorkflowRunStart, Option<WorkflowSession<'_>>), HandlerError> {
        let workflow_version_id = request.workflow_version_id;
        let route = self
            .engine
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                read_route(connection, workflow_version_id)
            })
            .await?;
        let trigger_kind: WorkflowTriggerKind =
            closed_word(route.trigger.kind.0.as_str().to_owned()).map_err(|_unknown_trigger| {
                DomainError::new(
                    "The saved trigger is unavailable.",
                    RefusalCode::WorkflowRunNodeKindUnavailable,
                )
                .with_detail(serde_json::json!({"nodeIds": [&route.trigger.id]}))
            })?;
        let mut project_id = request.project_id;
        if is_node_run
            && request.session_id.is_none()
            && let Some(kind) = self
                .engine
                .reloader
                .kinds
                .kind_of(&WorkflowNode::from(&route.trigger))
        {
            project_id = kind
                .spec
                .trigger_repository(&route.trigger.params, project_id)
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        }
        receipt.own_folder = request.session_id.is_none() && project_id.is_none();
        let (session_id, reservation) = match request.session_id {
            Some(session) => (session, None),
            None => {
                let session = self
                    .sessions
                    .for_workflow(route.definition_id, route.name, project_id)
                    .await?;
                (session.id, Some(session))
            }
        };
        let mode = request.mode.unwrap_or(WorkflowRequestableRunMode::Manual);
        let started_by = match mode {
            WorkflowRequestableRunMode::Chat => WorkflowStartedBy::Chat {
                session_id,
                message_anchor_cursor: None,
            },
            WorkflowRequestableRunMode::Webhook => WorkflowStartedBy::Webhook {},
            WorkflowRequestableRunMode::Trigger
                if trigger_kind == WorkflowTriggerKind::Schedule =>
            {
                WorkflowStartedBy::Schedule {}
            }
            WorkflowRequestableRunMode::Trigger
                if trigger_kind == WorkflowTriggerKind::FileWatch =>
            {
                WorkflowStartedBy::FileEvent {}
            }
            WorkflowRequestableRunMode::Manual
            | WorkflowRequestableRunMode::Trigger
            | WorkflowRequestableRunMode::Agent => WorkflowStartedBy::User { device_id },
        };
        // An agent tool has passed its own check. A socket request has no such proof.
        let arrival = match mode {
            WorkflowRequestableRunMode::Manual | WorkflowRequestableRunMode::Chat => {
                WorkflowStartArrival::Person
            }
            WorkflowRequestableRunMode::Trigger
            | WorkflowRequestableRunMode::Webhook
            | WorkflowRequestableRunMode::Agent => WorkflowStartArrival::Trigger,
        };
        Ok((
            WorkflowRunStart {
                receipt: Some(receipt),
                parent_step: None,
                workflow_version_id,
                session_id,
                project_id,
                mode: mode.into(),
                trigger_kind,
                arrival,
                started_by,
                chain: WorkflowRunChainPlace::Starts {},
                input: request.input,
            },
            reservation,
        ))
    }
}

fn read_route(
    connection: &Connection,
    workflow_version_id: WorkflowVersionId,
) -> Result<Route, WorkflowRunStartError> {
    let route = connection
        .prepare_cached(ROUTE_SQL)?
        .query_row([workflow_version_id.text().as_str()], |row| {
            Ok(Route {
                definition_id: text_column(row, 0, |id| WorkflowDefinitionId::new(&id))?,
                name: text_column(row, 1, closed_word)?,
                trigger: text_column(row, 2, |json| serde_json::from_str(&json))?,
            })
        })
        .optional()?;
    route.ok_or_else(|| {
        DomainError::from(WorkflowNotFound::Version(WorkflowVersionAddress::Id {
            workflow_version_id,
        }))
        .into()
    })
}

impl RunReceipt {
    fn socket(&self) -> &AppendCancellation {
        self.cancellation
            .as_ref()
            .expect("every socket command carries cancellation")
    }

    /// Bind a native tool call or socket key to its original typed request.
    /// Refuse values that cannot be hashed in canonical form.
    pub(crate) fn new(
        key: ClientUuid,
        method: &str,
        request: &impl Serialize,
        source: Option<WorkflowRunId>,
    ) -> Result<Self, HandlerError> {
        let hash = hash_canonical_json(&serde_json::json!([method, request]))
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        Ok(Self {
            key,
            hash,
            source,
            cancellation: None,
            retry: method == Retry::DESCRIPTOR.method,
            own_folder: false,
            node_plan: None,
        })
    }

    /// Return the original response. A different request on a spent key is refused
    /// even when the version or project it used has since disappeared.
    pub(crate) async fn prior<M: Method>(
        &self,
        engine: &WorkflowEngine,
    ) -> Result<Option<M::Result>, HandlerError>
    where
        M::Result: Send + 'static,
    {
        let receipt = self.clone();
        engine
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                receipt.read::<M>(connection)
            })
            .await
            .map_err(HandlerError::from)
    }

    fn read<M: Method>(
        &self,
        connection: &Connection,
    ) -> Result<Option<M::Result>, WorkflowRunStartError> {
        let mut query = connection.prepare_cached(RECEIPT_SQL)?;
        let mut rows = query.query([self.key.as_str()])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        if row.get::<_, String>(0)? != self.hash.0.as_str() {
            return Err(DomainError::new(
                "This key already started another workflow run.",
                RefusalCode::WorkflowRunIdempotencyConflict,
            )
            .with_detail(WorkflowRunIdempotencyConflictDetails {
                workflow_run_id: text_column(row, 1, |id| WorkflowRunId::new(&id))?,
                source_workflow_run_id: optional_text_column(row, 2, |id| WorkflowRunId::new(&id))?,
            })
            .into());
        }
        Ok(Some(text_column(row, 3, |json| {
            serde_json::from_str(&json)
        })?))
    }

    /// Writes this command's answer alongside the run and its starting event.
    pub(super) fn statement(
        self,
        workflow_run_id: WorkflowRunId,
        session_id: SessionId,
    ) -> WriteStatement {
        let response = if let Some((executed_node_ids, reused_node_ids)) = self.node_plan {
            serde_json::to_string(&node_response(
                workflow_run_id,
                executed_node_ids,
                reused_node_ids,
            ))
        } else if self.retry {
            serde_json::to_string(&retry_response(
                workflow_run_id,
                self.source.expect("a retry names its source"),
            ))
        } else {
            serde_json::to_string(&start_response(workflow_run_id, session_id))
        }
        .expect("the run's answer holds only ids and its status");
        let source = self.source.map(|id| id.text());
        WriteStatement {
            sql: "INSERT INTO workflow_run_receipts (
                client_idempotency_key, request_hash, workflow_run_id, session_id,
                source_workflow_run_id, own_folder, response_json)
                VALUES (@key, @hash, @run, @session, @source, @own, @response)"
                .into(),
            bindings: StatementBindings::Named(vec![
                text_binding("@key", self.key.as_str()),
                text_binding("@hash", self.hash.0.as_str()),
                text_binding("@run", workflow_run_id.text().as_str()),
                text_binding("@session", session_id.text().as_str()),
                nullable_text_binding(
                    "@source",
                    source
                        .as_ref()
                        .map(sidekicks_contracts::wire::id::UuidText::as_str),
                ),
                ("@own".into(), i64::from(self.own_folder).into()),
                text_binding("@response", &response),
            ]),
            expected_row_count: Some(1),
        }
    }
}

fn start_response(
    workflow_run_id: WorkflowRunId,
    session_id: SessionId,
) -> WorkflowRunStartResponse {
    WorkflowRunStartResponse {
        workflow_run_id,
        session_id,
        status: WorkflowRunStartStatus::New,
    }
}

fn node_response(
    workflow_run_id: WorkflowRunId,
    executed_node_ids: Vec<WorkflowNodeId>,
    reused_node_ids: Vec<WorkflowNodeId>,
) -> WorkflowNodeExecuteResponse {
    WorkflowNodeExecuteResponse {
        workflow_run_id,
        executed_node_ids,
        reused_node_ids,
    }
}

fn retry_response(
    workflow_run_id: WorkflowRunId,
    source_workflow_run_id: WorkflowRunId,
) -> WorkflowRunRetryResponse {
    WorkflowRunRetryResponse {
        workflow_run_id,
        source_workflow_run_id,
        status: WorkflowRunStartStatus::New,
    }
}
