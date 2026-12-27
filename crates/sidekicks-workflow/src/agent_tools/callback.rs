//! A tool call uses the workflow service behind the desktop. A mutation authorizes the concrete
//! workflow or run after resolution, so a start cannot be redirected by renaming a workflow.

use std::fmt::Write as _;
use std::sync::Arc;

use futures::future::BoxFuture;
use rusqlite::Connection;
use sidekicks_contracts::agent::definition::{AgentId, ToolName};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::project::{ProjectId, ProjectName, ProjectState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{WorkflowDocument, WorkflowVersionId};
use sidekicks_contracts::workflow::definition::methods::{
    WorkflowDefinitionReadRequest, WorkflowDefinitionReadResponse,
};
use sidekicks_contracts::workflow::definition::versions::WorkflowVersionSavedBy;
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunCancelRequest, WorkflowRunResumeRequest, WorkflowRunResumeStatus,
    WorkflowRunResumeVersionRepin,
};
use sidekicks_contracts::workflow::run::events::WorkflowNodeRun;
use sidekicks_contracts::workflow::run::tool::WorkflowRunToolInput;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowRunMode, WorkflowStartedBy,
};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_policy::workflow_start::WorkflowAction;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::log_service::admission::AppendCancellation;

use super::inputs::{
    WorkflowCancelToolInput, WorkflowNodeExecuteToolInput, WorkflowResumeToolInput,
    WorkflowRunIdToolInput,
};
use crate::definitions::library::WorkflowLibrary;
use crate::definitions::store::WorkflowSaveAuthor;
use crate::engine::ports::PortError;
use crate::engine::start::{WorkflowRunStart, WorkflowStartArrival};
use crate::engine::{DefaultProvider, WorkflowEngine, submit};
use crate::triggers::WorkflowTriggers;

/// The services shared by workflow tools for the life of the daemon.
#[derive(Clone)]
pub struct WorkflowTools {
    /// The same engine that answers the socket's requests.
    pub engine: Arc<WorkflowEngine>,
    /// The scheduler that owns arming and disarming.
    pub triggers: WorkflowTriggers,
    /// The default provider for a first save.
    pub default_provider: DefaultProvider,
}

/// A policy check over the calling turn and its resolved target. A denial names the reason.
pub type WorkflowPermissionCheck = Box<
    dyn Fn(WorkflowAction) -> BoxFuture<'static, Result<Option<&'static str>, PortError>>
        + Send
        + Sync,
>;

/// A tool invocation's caller, established by the daemon independently of the model's arguments.
pub struct WorkflowCaller {
    /// The asking session.
    pub session_id: SessionId,
    /// The live agent whose turn invoked the tool.
    pub agent_id: AgentId,
    /// The live name saved with any version this invocation writes.
    pub agent_name: ToolName,
    /// The local device, for the authorship of a saved version.
    pub device_id: DeviceId,
    /// The original acting grant through each independent write. Reads have none.
    pub cancel_before_queue: Option<AppendCancellation>,
    /// Applies the permission service's policy under the invoking run's posture.
    pub authorize: WorkflowPermissionCheck,
}

impl WorkflowCaller {
    pub(super) async fn require(
        &self,
        action: WorkflowAction,
    ) -> Result<&AppendCancellation, WorkflowToolError> {
        let cancel = self
            .cancel_before_queue
            .as_ref()
            .ok_or_else(|| HandlerError::from(super::expired()))?;
        let start = matches!(&action, WorkflowAction::Start(_));
        let decision = cancel
            .prepare((self.authorize)(action))
            .await
            .ok_or_else(|| HandlerError::from(super::expired()))?
            .map_err(WorkflowToolError::Fault)?;
        super::admit(Some(cancel)).map_err(HandlerError::from)?;
        if let Some(reason) = decision {
            let message = if start {
                format!("Workflow start denied: {reason}")
            } else {
                reason.to_owned()
            };
            return Err(WorkflowToolError::Denied(message));
        }
        Ok(cancel)
    }

    pub(super) fn author(&self) -> WorkflowSaveAuthor {
        WorkflowSaveAuthor {
            device_id: self.device_id.clone(),
            saved_by: WorkflowVersionSavedBy::Agent {
                agent_id: self.agent_id,
                name: self.agent_name.clone(),
            },
            cancel_before_queue: self.cancel_before_queue.clone(),
        }
    }
}

/// How the host records an unsuccessful workflow call and what the model can read.
#[derive(Debug, thiserror::Error)]
pub enum WorkflowToolError {
    /// The action's policy denied this target.
    #[error("{0}")]
    Denied(String),
    /// A domain refusal or incorrect arguments.
    #[error("{0}")]
    Refused(String),
    /// Internal failures are recorded with their causes, never sent to the model.
    #[error(transparent)]
    Fault(PortError),
}

impl From<HandlerError> for WorkflowToolError {
    fn from(error: HandlerError) -> Self {
        match error {
            HandlerError::Internal(error) => Self::Fault(error),
            HandlerError::Canceled => Self::Refused("Canceled.".to_owned()),
            HandlerError::Refused(error) if error.code == RefusalCode::AuthCallerRefused => {
                Self::Denied(error.message.clone())
            }
            HandlerError::Refused(error) => {
                let mut message = error.message.clone();
                if let Some(detail) = error.detail {
                    if let Some(findings) =
                        detail.get("findings").and_then(serde_json::Value::as_array)
                    {
                        message = super::library::describe_findings(findings);
                    } else if let Some(ids) =
                        detail.get("nodeIds").and_then(serde_json::Value::as_array)
                    {
                        let ids = ids
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ");
                        if error.code == RefusalCode::WorkflowRunRepositoryRequired {
                            message = format!(
                                "Not run: nodes {ids} need a repository. Name a project from session_options."
                            );
                        } else {
                            write!(message, " Nodes: {ids}.").expect("writing to a string");
                        }
                    } else if error.code == RefusalCode::WorkflowDefinitionNotFound
                        && let Some(id) = detail.get("definitionId")
                    {
                        message =
                            format!("No workflow with id {id}. Call workflow_list to see them.");
                    } else if error.code == RefusalCode::WorkflowRunNotFound
                        && let Some(id) = detail.get("workflowRunId")
                    {
                        message = format!("No run with id {id}. Call workflow_runs to see them.");
                    }
                }
                Self::Refused(message)
            }
        }
    }
}

impl From<DatabaseReadError> for WorkflowToolError {
    fn from(error: DatabaseReadError) -> Self {
        Self::Fault(Box::new(error))
    }
}

impl From<rusqlite::Error> for WorkflowToolError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Fault(Box::new(error))
    }
}

pub(super) struct Version {
    pub(super) id: WorkflowVersionId,
    pub(super) number: SafeInt<1>,
    pub(super) document: WorkflowDocument,
}

pub(super) fn read_version(
    connection: &Connection,
    request: &WorkflowDefinitionReadRequest,
) -> Result<Version, WorkflowToolError> {
    Ok(
        match WorkflowLibrary::new(connection)
            .read(request)
            .map_err(HandlerError::from)?
        {
            WorkflowDefinitionReadResponse::WithWebhookToken(response) => Version {
                id: response.workflow_version_id,
                number: response.version_number,
                document: response.document,
            },
            WorkflowDefinitionReadResponse::WithoutWebhookToken(response) => Version {
                id: response.workflow_version_id,
                number: response.version_number,
                document: response.document,
            },
        },
    )
}

fn named_project(
    connection: &Connection,
    project: &ProjectName,
) -> Result<ProjectId, WorkflowToolError> {
    let mut statement =
        connection.prepare("SELECT id FROM projects WHERE name = ?1 AND state = ?2 LIMIT 2")?;
    let mut rows = statement.query((project.as_str(), <&str>::from(ProjectState::Active)))?;
    let Some(row) = rows.next()? else {
        return Err(WorkflowToolError::Refused(
            "Not run: no project with that name. Call session_options to see them.".into(),
        ));
    };
    let id = text_column(row, 0, |text| ProjectId::new(&text))?;
    if rows.next()?.is_some() {
        return Err(WorkflowToolError::Refused(
            "Not run: more than one project has that name.".into(),
        ));
    }
    Ok(id)
}

impl WorkflowTools {
    async fn start(
        &self,
        caller: &WorkflowCaller,
        name: &str,
        version: Option<SafeInt<1>>,
        project: Option<ProjectName>,
        node: Option<WorkflowNodeRun>,
    ) -> Result<String, WorkflowToolError> {
        let requested_name = name.to_owned();
        let (definition_id, selected, project_id) = self
            .engine
            .reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                let definition_id = WorkflowLibrary::new(connection)
                    .name_holder(&requested_name, None)?
                    .ok_or_else(|| {
                        WorkflowToolError::Refused(
                            "No workflow with that name. Call workflow_list to see them.".into(),
                        )
                    })?;
                let selected = read_version(
                    connection,
                    &WorkflowDefinitionReadRequest {
                        definition_id,
                        version,
                    },
                )?;
                let project_id = project
                    .as_ref()
                    .map(|project| named_project(connection, project))
                    .transpose()?;
                Ok::<_, WorkflowToolError>((definition_id, selected, project_id))
            })
            .await?;
        let target = self.engine.reloader.kinds.workflow_target(
            definition_id,
            &selected.document.trigger,
            &selected.document.nodes,
        );
        let cancel = caller.require(WorkflowAction::Start(target)).await?;
        let trigger_kind = closed_word(selected.document.trigger.kind.0.as_str().to_owned())
            .map_err(|_unknown_trigger| {
                WorkflowToolError::Refused("Not run: the saved trigger is unavailable.".into())
            })?;
        let start = WorkflowRunStart {
            receipt: None,
            parent_step: None,
            workflow_version_id: selected.id,
            session_id: caller.session_id,
            project_id,
            trigger_kind,
            mode: WorkflowRunMode::Agent,
            arrival: WorkflowStartArrival::Agent(cancel.clone()),
            started_by: WorkflowStartedBy::Agent {
                agent_id: caller.agent_id,
            },
            chain: WorkflowRunChainPlace::Starts {},
            input: None,
        };
        // Leaving the paused-start line withdraws only this position. Once
        // preparation starts the starter must finish it or clean up.
        let (_turn, permit) = cancel
            .prepare(async {
                let turn = self
                    .engine
                    .starts
                    .enter()
                    .await
                    .map_err(HandlerError::from)?;
                let permit = self.engine.reserve().await?;
                Ok::<_, HandlerError>((turn, permit))
            })
            .await
            .ok_or_else(|| HandlerError::from(super::expired()))??;
        if let Some(node) = node {
            let started = self
                .engine
                .starter
                .start_node_run(start, node, None)
                .await
                .map_err(HandlerError::from)?;
            let run = submit(permit, started.outcome)?;
            let executed = started
                .executed_node_ids
                .iter()
                .map(sidekicks_contracts::workflow::definition::document::WorkflowNodeId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let reused = started
                .reused_node_ids
                .iter()
                .map(sidekicks_contracts::workflow::definition::document::WorkflowNodeId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let suffix = if reused.is_empty() {
                String::new()
            } else {
                format!(" · reused {reused}")
            };
            Ok(format!(
                "Run {} · ran {executed}{suffix}.",
                run.workflow_run_id
            ))
        } else {
            let started = self
                .engine
                .starter
                .start(start, None)
                .await
                .map_err(HandlerError::from)?;
            let run = submit(permit, started)?;
            Ok(format!("Started {name} · run {}.", run.workflow_run_id))
        }
    }

    /// Starts the latest version by name, in the invoking session.
    pub async fn run(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowRunToolInput,
    ) -> Result<String, WorkflowToolError> {
        self.start(
            caller,
            input.definition_name.as_str(),
            None,
            input.project,
            None,
        )
        .await
    }

    /// Starts a partial run using the engine's own plan of executed and reused nodes.
    pub async fn execute_node(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowNodeExecuteToolInput,
    ) -> Result<String, WorkflowToolError> {
        let node = WorkflowNodeRun {
            node_id: input.node_id,
            scope: input.scope,
        };
        self.start(
            caller,
            input.definition_name.as_str(),
            input.version,
            input.project,
            Some(node),
        )
        .await
    }

    /// Cancels the selected run, preserving the engine's already-canceled answer.
    pub async fn cancel(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowCancelToolInput,
    ) -> Result<String, WorkflowToolError> {
        let workflow_run_id = input.workflow_run_id;
        caller
            .require(WorkflowAction::Cancel(workflow_run_id))
            .await?;
        let answer = self
            .engine
            .cancel(
                WorkflowRunCancelRequest {
                    workflow_run_id,
                    reason: input.reason,
                },
                caller.cancel_before_queue.as_ref(),
            )
            .await
            .map_err(|error| match error {
                HandlerError::Refused(error)
                    if error.code == RefusalCode::WorkflowRunNotCancelable =>
                {
                    WorkflowToolError::Refused(format!(
                        "Not canceled: {workflow_run_id} has already ended."
                    ))
                }
                other @ (HandlerError::Refused(_)
                | HandlerError::Internal(_)
                | HandlerError::Canceled) => other.into(),
            })?;
        Ok(if answer.already_canceled {
            format!("{workflow_run_id} was already canceled.")
        } else {
            format!("Canceled {workflow_run_id}.")
        })
    }

    /// Resumes a parked run, optionally re-pinning its version.
    pub async fn resume(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowResumeToolInput,
    ) -> Result<String, WorkflowToolError> {
        let workflow_run_id = input.workflow_run_id;
        caller
            .require(WorkflowAction::Resume(workflow_run_id))
            .await?;
        let version_repin = input
            .version_repin
            .map(|target| WorkflowRunResumeVersionRepin {
                target_workflow_version_id: target.target_workflow_version_id,
            });
        let resumed = self
            .engine
            .resume(
                WorkflowRunResumeRequest {
                    workflow_run_id,
                    version_repin,
                },
                caller.cancel_before_queue.as_ref(),
            )
            .await
            .map_err(|error| match error {
                HandlerError::Refused(error)
                    if error.code == RefusalCode::WorkflowRunResumeNotParked =>
                {
                    WorkflowToolError::Refused(format!(
                        "Not resumed: {workflow_run_id} is not waiting."
                    ))
                }
                HandlerError::Refused(error)
                    if !matches!(
                        error.code,
                        RefusalCode::WorkflowRunNotFound | RefusalCode::AuthCallerRefused
                    ) =>
                {
                    WorkflowToolError::Refused(format!("Not resumed: {}", error.message))
                }
                other @ (HandlerError::Refused(_)
                | HandlerError::Internal(_)
                | HandlerError::Canceled) => other.into(),
            })?;
        Ok(match resumed.status {
            WorkflowRunResumeStatus::Running => format!("Resumed {workflow_run_id}."),
            WorkflowRunResumeStatus::Waiting => format!("{workflow_run_id} is waiting again."),
        })
    }

    /// Posts a finished run's summary into the invoking session alone.
    pub async fn post(
        &self,
        caller: &WorkflowCaller,
        input: WorkflowRunIdToolInput,
    ) -> Result<String, WorkflowToolError> {
        let run = input.workflow_run_id;
        let results = self
            .engine
            .poster
            .finished(run)
            .await
            .map_err(|error| match error {
                HandlerError::Refused(error)
                    if error.code == RefusalCode::WorkflowInvalidTransition =>
                {
                    WorkflowToolError::Refused(format!("Not posted: {run} has not finished."))
                }
                other @ (HandlerError::Refused(_)
                | HandlerError::Internal(_)
                | HandlerError::Canceled) => other.into(),
            })?;
        let target = self.engine.version_target(results.version_id).await?;
        caller.require(WorkflowAction::Author(target)).await?;
        self.engine
            .poster
            .post(
                results,
                caller.session_id,
                caller.cancel_before_queue.clone(),
            )
            .await
            .map_err(HandlerError::from)?;
        Ok(format!("Posted {run}'s results into this session."))
    }
}
