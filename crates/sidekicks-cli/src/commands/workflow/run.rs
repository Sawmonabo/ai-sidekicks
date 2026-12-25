//! Start and control runs without retrying a refused operation. A normal
//! resume never asks for a new version, even if the definition changed.

use std::fmt::Write as _;

use anyhow::ensure;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowTriggerNode, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kind::WorkflowKindList;
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunCancel, WorkflowRunCancelRequest, WorkflowRunResume, WorkflowRunResumeRequest,
    WorkflowRunResumeStatus, WorkflowRunResumeVersionRepin, WorkflowRunStart,
    WorkflowRunStartRequest, WorkflowRunStartStatus,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::records::{
    WorkflowRunRead, WorkflowRunReadRequest, WorkflowRunReadResponse,
};
use sidekicks_contracts::workflow::run::step::record::{WorkflowStep, WorkflowWaitingStep};

use super::{Repository, WorkflowClient, one_line};
use crate::local::LocalClock;

impl WorkflowClient<'_> {
    async fn repository(&self, trigger: &WorkflowTriggerNode) -> anyhow::Result<Option<ProjectId>> {
        let catalog = self.call::<WorkflowKindList>(&EmptyPayload {}).await?;
        let Some(kind) = catalog
            .kinds
            .iter()
            .find(|spec| spec.kind == trigger.kind && spec.version == trigger.kind_version)
        else {
            // The start request owns the typed refusal for an unavailable kind.
            return Ok(None);
        };
        Ok(kind.trigger_repository(&trigger.params, None)?)
    }

    pub(super) async fn start(
        &self,
        definition: WorkflowDefinitionId,
        repository: Option<Repository>,
        input: Option<&JsonRecord>,
    ) -> anyhow::Result<String> {
        let saved = self.latest(definition).await?;
        let project_id = match repository {
            None => self.repository(&saved.trigger).await?,
            Some(Repository::Project(project)) => Some(project),
            Some(Repository::None) => None,
        };
        let input = match input {
            None => None,
            Some(values) => Some(vec![WorkflowItem {
                json: AnyValue(serde_json::to_value(values)?),
                binary: None,
                paired_item: None,
                error: None,
            }]),
        };
        let request = WorkflowRunStartRequest {
            client_idempotency_key: ClientUuid::new(mint_uuid_v7().to_string())?,
            workflow_version_id: saved.id,
            session_id: None,
            project_id,
            input,
            mode: None,
        };
        let started = self.call::<WorkflowRunStart>(&request).await?;
        self.render(&started, |run| {
            let status = match run.status {
                WorkflowRunStartStatus::New => "Queued",
                WorkflowRunStartStatus::Running => "Running",
            };
            Ok(format!(
                "{status} · {} · Session {}",
                run.workflow_run_id, run.session_id
            ))
        })
    }

    pub(super) async fn cancel_run(
        &self,
        workflow_run_id: WorkflowRunId,
    ) -> anyhow::Result<String> {
        let request = WorkflowRunCancelRequest {
            workflow_run_id,
            reason: None,
        };
        let canceled = self.call::<WorkflowRunCancel>(&request).await?;
        self.render(&canceled, |run| {
            let status = if run.already_canceled {
                "Already canceled"
            } else {
                "Canceled"
            };
            Ok(format!("{status} · {}", run.workflow_run_id))
        })
    }

    pub(super) async fn resume(
        &self,
        workflow_run_id: WorkflowRunId,
        repin_to_current: bool,
    ) -> anyhow::Result<String> {
        let version_repin = if repin_to_current {
            let run = self.read_run(workflow_run_id).await?;
            let saved = self.latest(run.definition).await?;
            Some(WorkflowRunResumeVersionRepin {
                target_workflow_version_id: saved.id,
            })
        } else {
            None
        };
        let request = WorkflowRunResumeRequest {
            workflow_run_id,
            version_repin,
        };
        let resumed = self.call::<WorkflowRunResume>(&request).await?;
        self.render(&resumed, |run| {
            let status = match run.status {
                WorkflowRunResumeStatus::Running => "Running",
                WorkflowRunResumeStatus::Waiting => "Waiting",
            };
            let mut text = format!("{status} · {}", run.workflow_run_id);
            if let Some(version) = run.repinned_to_workflow_version_id {
                write!(text, " · Pinned to {version}")?;
            }
            Ok(text)
        })
    }

    async fn read_run(&self, workflow_run_id: WorkflowRunId) -> anyhow::Result<Run> {
        let request = WorkflowRunReadRequest { workflow_run_id };
        let response = self.call::<WorkflowRunRead>(&request).await?;
        let (id, definition, version, status) = match &response {
            WorkflowRunReadResponse::New(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Queued",
            ),
            WorkflowRunReadResponse::Running(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Running",
            ),
            WorkflowRunReadResponse::Waiting(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Waiting",
            ),
            WorkflowRunReadResponse::Succeeded(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Succeeded",
            ),
            WorkflowRunReadResponse::Failed(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Failed",
            ),
            WorkflowRunReadResponse::Stopped(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Stopped",
            ),
            WorkflowRunReadResponse::Canceled(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Canceled",
            ),
            WorkflowRunReadResponse::Crashed(row) => (
                row.workflow_run_id,
                row.definition_id,
                row.workflow_version_id,
                "Crashed",
            ),
        };
        ensure!(id == workflow_run_id, "The service returned another run");
        Ok(Run {
            response,
            definition,
            version,
            status,
        })
    }

    pub(super) async fn status(&self, id: WorkflowRunId) -> anyhow::Result<String> {
        let run = self.read_run(id).await?;
        self.render(&run.response, |response| {
            let mut text = format!("{} · {id} · Version {}", run.status, run.version);
            if let WorkflowRunReadResponse::Running(row) | WorkflowRunReadResponse::Waiting(row) =
                response
            {
                write_waits(&mut text, &row.steps)?;
            }
            Ok(text)
        })
    }
}

struct Run {
    response: WorkflowRunReadResponse,
    definition: WorkflowDefinitionId,
    version: WorkflowVersionId,
    status: &'static str,
}

fn write_waits(text: &mut String, steps: &[WorkflowStep]) -> anyhow::Result<()> {
    let mut clock = None;
    for step in steps {
        let WorkflowStep::Waiting(waiting) = step else {
            continue;
        };
        let (node, cause, timing) = match waiting {
            WorkflowWaitingStep::Account(row) => (
                &row.node_id,
                "Waiting for account quota",
                row.resume_at.as_ref().map(|at| ("Resumes", at)),
            ),
            WorkflowWaitingStep::Reply(row) => (
                &row.node_id,
                "Waiting for a reply",
                row.wait_deadline_at.as_ref().map(|at| ("Deadline", at)),
            ),
            WorkflowWaitingStep::Approval(row) => (
                &row.node_id,
                "Waiting for approval",
                row.wait_deadline_at.as_ref().map(|at| ("Deadline", at)),
            ),
            WorkflowWaitingStep::Form(row) => (
                &row.node_id,
                "Waiting for a form",
                row.wait_deadline_at.as_ref().map(|at| ("Deadline", at)),
            ),
            WorkflowWaitingStep::Chain(row) => (&row.node_id, "Waiting for a chain answer", None),
            WorkflowWaitingStep::Timer(row) => (
                &row.node_id,
                "Waiting for a timer",
                Some(("Resumes", &row.resume_at)),
            ),
        };
        write!(text, "\n{} · {cause}", one_line(node.as_str()))?;
        if let Some((label, at)) = timing {
            let local = match &mut clock {
                Some(clock) => clock,
                None => clock.insert(LocalClock::read()?),
            };
            write!(text, " · {label} {}", local.date_and_time(at))?;
        }
    }
    Ok(())
}
