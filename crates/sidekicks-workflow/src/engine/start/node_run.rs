//! A node run's start on its plan, and the node run as its start hands it to the tick: the places
//! it covers, by place, and the earlier steps its walk replays, each with its outputs read back
//! and the session it lives in.

use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::events::{WorkflowNodeRun, WorkflowStartedReusedStep};
use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::check::fill_start_items;
use super::stored_payloads::StartPayloads;
use super::{
    WorkflowRunStart, WorkflowRunStartError, WorkflowRunStarter, WorkflowStartOutcome,
    read_session_project,
};
use crate::definitions::versions::history::WorkflowVersions;
use crate::engine::partial_run::{
    PartialRunPlan, ReplayTarget, ReplayedStep, plan_partial_run, read_settled_steps,
};
use crate::engine::payload_reservations::ReservedPayloadError;
use crate::engine::ports::StepPayloadArtifacts;
use crate::engine::tick::{ReusedSeedStep, ReusedStepRecord, RunGraph};
use crate::runs::step_payload::{
    StepPayloadReadError, mint_payload_artifact_id, read_run_variables, read_step_payload,
    split_step_outputs,
};

/// A node run's start: how it ended, and the nodes its run executes and reuses, as the node run's
/// reply lists them.
pub(crate) struct NodeRunStartOutcome {
    /// How the start ended.
    pub(crate) outcome: WorkflowStartOutcome,
    /// The nodes the run executes, in execution order.
    pub(crate) executed_node_ids: Vec<WorkflowNodeId>,
    /// The nodes whose earlier steps it reuses, or reads as its target's prior input.
    pub(crate) reused_node_ids: Vec<WorkflowNodeId>,
}

/// What a node run covers and the earlier steps it replays, which its walk is seeded with.
pub(crate) struct StartedNodeRun {
    /// Whether each place of the run's graph, by place, is one the run covers.
    pub(crate) covered: Arc<[bool]>,
    /// A node run's target's place, whose outputs feed nothing; `None` for a retry.
    pub(crate) sealed: Option<usize>,
    /// The earlier steps the walk replays, each node's in its earlier run's execution order.
    pub(crate) reused: Vec<StartedReusedStep>,
}

/// One earlier step a node run replays: the seed its walk takes, carrying its outputs, and the
/// session its payloads live in.
pub(crate) struct StartedReusedStep {
    /// The step as the walk replays it.
    pub(crate) seed: ReusedSeedStep,
    /// The session its payloads live in, whose purge erases only that session's payloads.
    pub(crate) session_id: SessionId,
}

impl WorkflowRunStarter {
    /// Starts `start`'s run as `node_run`, on its plan: the start's checks, with
    /// `workflow.node.notFound` for a target outside the main flow, the plan on one pooled read, the
    /// trigger reused where input was omitted or the given items equal its earlier input, and
    /// every covered node executed where they differ; each reused output read back and split;
    /// then the start's one write naming the node run, holding the trigger's row and input only
    /// where the trigger runs. A trigger with omitted input starts on its earlier items or, with
    /// no earlier step, the same defaults as a whole run. Reuses only steps of runs that
    /// worked in this run's repository: the named project's, else the session's. Fails as
    /// [`WorkflowRunStarter::start`] does, and with [`WorkflowRunStartError::Plan`],
    /// [`WorkflowRunStartError::ReusedOutput`] or [`WorkflowRunStartError::ReusedOutputStore`]
    /// when the plan or a reused payload cannot be read, or this run cannot store its own
    /// reference to a reused artifact.
    pub(crate) async fn start_node_run(
        &self,
        mut start: WorkflowRunStart,
        node_run: WorkflowNodeRun,
        session: Option<crate::engine::WorkflowSession<'_>>,
    ) -> Result<NodeRunStartOutcome, WorkflowRunStartError> {
        let prospective = session
            .as_ref()
            .and_then(crate::engine::WorkflowSession::prospective);
        let mut checked = self
            .check(&start, Some(&node_run.node_id), start.mode, prospective)
            .await?;
        let trigger_id = checked.trigger_node.node_id.clone();
        let pins = std::mem::take(&mut checked.pins);
        let graph = Arc::clone(&checked.graph);
        let (workflow_version_id, session_id, named_project, target, scope) = (
            start.workflow_version_id,
            start.session_id,
            start.project_id,
            node_run.node_id.clone(),
            node_run.scope,
        );
        let plan_trigger_id = trigger_id.clone();
        let in_chat = checked.session.shape == SessionShape::Chat;
        let (mut plan, pins, trigger_steps) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let version =
                    WorkflowVersions::new(connection).read_version(workflow_version_id)?;
                // Step data is reused only from runs that worked in this run's repository.
                let project = match named_project {
                    Some(project) => Some(project),
                    None if in_chat => None,
                    None => read_session_project(connection, &session_id)?,
                };
                let project = project.as_ref();
                let plan =
                    plan_partial_run(connection, &version, &graph, &target, scope, &pins, project)?;
                // A trigger the plan runs has its earlier steps read for the input it may reuse.
                let trigger_steps = if plan.executed.contains(&plan_trigger_id) {
                    let definition_id = version.definition_id;
                    read_settled_steps(connection, definition_id, project, [&plan_trigger_id])?
                        .remove(&plan_trigger_id)
                } else {
                    None
                };
                Ok::<_, WorkflowRunStartError>((plan, pins, trigger_steps))
            })
            .await?;
        checked.pins = pins;
        let reused_trigger = plan
            .reused
            .iter()
            .chain(&plan.inputs)
            .find(|(node_id, _)| *node_id == trigger_id)
            .map(|(_, steps)| steps);
        let is_trigger_reused = reused_trigger.is_some();
        let earlier_input = reused_trigger
            .or(trigger_steps.as_ref())
            .and_then(|steps| steps.last())
            .map(|step| step.input_ref.clone());
        let read_earlier = async |earlier: &WorkflowPayloadRef| {
            read_step_payload(&*self.payloads, earlier)
                .await
                .map_err(WorkflowRunStartError::ReusedOutput)
        };
        checked.start_items = match (checked.start_items.take(), earlier_input) {
            (Some(items), Some(earlier)) if is_trigger_reused => {
                if read_earlier(&earlier).await? == items {
                    None
                } else {
                    plan.execute_covered(&checked.graph, &node_run.node_id);
                    Some(items)
                }
            }
            (None, Some(_)) if is_trigger_reused => None,
            // A trigger that runs, as one that changed does, takes its earlier items through its
            // declared inputs as they are now.
            (None, Some(earlier)) => Some(fill_start_items(
                &checked.declared_inputs,
                Some(&read_earlier(&earlier).await?),
            )?),
            (None, None) => Some(fill_start_items(&checked.declared_inputs, None)?),
            (Some(items), _) => Some(items),
        };
        let executed_node_ids = plan.executed.clone();
        let reused_node_ids: Vec<_> = plan
            .reused
            .iter()
            .chain(&plan.inputs)
            .map(|(node_id, _)| node_id.clone())
            .collect();
        if let Some(receipt) = &mut start.receipt {
            receipt.node_plan = Some((executed_node_ids.clone(), reused_node_ids.clone()));
        }
        let mut replayed = StartedNodeRun::from_plan(&checked.graph, plan, &*self.payloads)
            .await
            .map_err(WorkflowRunStartError::ReusedOutput)?;
        replayed.sealed = Some(checked.graph.place(&node_run.node_id));
        let outcome = self
            .start_checked(
                start,
                checked,
                None,
                (Some(node_run), Some(replayed)),
                session,
            )
            .await?;
        Ok(NodeRunStartOutcome {
            outcome,
            executed_node_ids,
            reused_node_ids,
        })
    }
}

impl StartedNodeRun {
    /// The node run of `plan` over `graph`, the graph the plan was made on, sealing nothing:
    /// covering every node the plan names, and replaying each settled step of the nodes it reuses
    /// or reads as the target's prior input, including the recorded assignments and split outputs.
    /// Leaves out skips the walk handles itself. Fails with [`StepPayloadReadError`] if a payload
    /// cannot be read.
    pub(crate) async fn from_plan(
        graph: &RunGraph,
        plan: PartialRunPlan,
        payloads: &dyn StepPayloadArtifacts,
    ) -> Result<Self, StepPayloadReadError> {
        let (covered, replayed) = plan.replayed(graph, ReplayTarget::NewRun);
        let mut reused = Vec::with_capacity(replayed.len());
        for ReplayedStep {
            node_id,
            settled,
            output_lengths,
        } in replayed
        {
            let items = read_step_payload(payloads, &settled.output_ref).await?;
            let outputs = split_step_outputs(items, &output_lengths)?;
            let run_variables =
                read_run_variables(payloads, settled.run_variables_ref.as_ref()).await?;
            let from = settled.origin();
            reused.push(StartedReusedStep {
                seed: ReusedSeedStep {
                    node_id,
                    output_lengths,
                    record: ReusedStepRecord {
                        from,
                        input_ref: settled.input_ref,
                        output_ref: settled.output_ref,
                        run_variables_ref: settled.run_variables_ref,
                        run_variables,
                        pin_hash: settled.pin_hash,
                        outputs,
                    },
                },
                session_id: settled.session_id,
            });
        }
        Ok(Self {
            covered,
            sealed: None,
            reused,
        })
    }

    /// The earlier steps the walk replays as the run's started event stores them.
    pub(crate) fn started_reused_steps(&self) -> Vec<WorkflowStartedReusedStep> {
        self.reused
            .iter()
            .map(|reused| {
                let record = &reused.seed.record;
                WorkflowStartedReusedStep {
                    node_id: reused.seed.node_id.clone(),
                    reused_from: record.from.clone(),
                    input_ref: record.input_ref.clone(),
                    output_ref: record.output_ref.clone(),
                    run_variables_ref: record.run_variables_ref.clone(),
                    output_item_counts: reused
                        .seed
                        .output_lengths
                        .iter()
                        .copied()
                        .map(SafeInt::from_usize)
                        .collect(),
                    pin_hash: record.pin_hash.clone(),
                }
            })
            .collect()
    }

    /// Reserves a manifest per replayed artifact, even in the same session, so deleting
    /// the source run leaves this run readable. A failed copy leaves its reservation for
    /// the start's cleanup.
    pub(crate) async fn store_in_session(
        &mut self,
        session_id: SessionId,
        stored: &mut StartPayloads<'_>,
    ) -> Result<(), WorkflowRunStartError> {
        let mut copies = Vec::new();
        for step in &mut self.reused {
            let record = &mut step.seed.record;
            for reference in [&mut record.output_ref, &mut record.input_ref]
                .into_iter()
                .chain(record.run_variables_ref.iter_mut())
            {
                if let WorkflowPayloadRef::Artifact {
                    artifact_id,
                    item_count,
                    ..
                } = reference
                {
                    copies.push((
                        step.session_id,
                        &record.from.step,
                        artifact_id,
                        item_count.get(),
                        mint_payload_artifact_id(),
                    ));
                }
            }
            step.session_id = session_id;
        }
        stored
            .reserve(copies.iter().map(|copy| copy.4))
            .await
            .map_err(start_payload_error)?;
        for (source, step, original, count, copy) in copies {
            stored
                .reuse(source, step, *original, copy, count)
                .await
                .map_err(WorkflowRunStartError::ReusedOutputStore)?;
            *original = copy;
        }
        Ok(())
    }
}

// The start's error for a copy that could not be reserved or stored.
fn start_payload_error(error: ReservedPayloadError) -> WorkflowRunStartError {
    match error {
        ReservedPayloadError::Write(error) => WorkflowRunStartError::ReusedOutputStore(error),
        ReservedPayloadError::Reservation(error) => {
            WorkflowRunStartError::PayloadReservation(error)
        }
    }
}
