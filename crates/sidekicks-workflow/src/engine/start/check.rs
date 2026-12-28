//! The checks a start passes before anything is made, and the reads only they need.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::Connection;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::list::{BoundedVec, UniqueList};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::builder::WorkflowBackgroundBrowser;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowDocumentHashedBody, WorkflowEdge, WorkflowNode, WorkflowNodeId,
    WorkflowTriggerInput, WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::handle::WorkflowHandleMode;
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::definition::refusals::{
    WorkflowNodeHandles, enabled_nodes_needing,
};
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunHandleUndeclaredDetails, WorkflowRunNodeKindUnavailableDetails,
    WorkflowRunProviderRequiredDetails, WorkflowRunRepositoryRequiredDetails,
    fill_workflow_trigger_inputs,
};
use sidekicks_contracts::workflow::run::trigger::{WorkflowRunMode, WorkflowRunTrigger};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_policy::authorizer::PolicyDecision;
use sidekicks_policy::workflow_start::{WorkflowAction, WorkflowTarget};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};
use sidekicks_store::events::session::appender::SessionEventLinkage;
use sidekicks_workspace::project::records::read_project_root_on;
use sidekicks_workspace::repo::errors::RepoRefusal;
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::{
    CheckedStart, WorkflowRunStart, WorkflowRunStartError, WorkflowRunStarter,
    WorkflowStartArrival, hash_run_pins,
};
use crate::definitions::stored_document::parse_stored_workflow_body;
use crate::definitions::versions::history::{WorkflowVersions, WorkflowVersionsError};
use crate::engine::tick::{RunGraph, RunGraphError};
use crate::engine::{WorkflowEngine, WorkflowSession};
use crate::kinds::NodeKindTable;
use crate::kinds::code::Program;

// Read the definition's choices together so a subsequent edit affects only later runs.
const DEFINITION_SCOPE_SQL: &str =
    "SELECT pin_data_json, provider, background_browser FROM workflow_definitions WHERE id = ?1";

pub(super) fn placement_changed() -> DomainError {
    DomainError::new(
        "The workflow or its working folder changed before the run started.",
        RefusalCode::WorkflowRunStartDenied,
    )
}

impl WorkflowSession<'_> {
    pub(super) fn prospective(&self) -> Option<SessionWorkingFolder> {
        self.create.as_ref().map(|_| SessionWorkingFolder {
            shape: SessionShape::Chat,
            working_folder: None,
            place: self.placement.place.clone(),
            repository: None,
        })
    }

    pub(super) fn verify(
        &self,
        start: &WorkflowRunStart,
        checked: &CheckedStart,
    ) -> Result<(), DomainError> {
        let root = checked.project_root.as_ref();
        if self.id != start.session_id
            || checked.provider != self.placement.provider
            || root.map(|root| root.repo_mount_id) != self.placement.mount
            || root.map_or(&checked.session.place, |root| &root.place) != &self.placement.place
        {
            return Err(placement_changed());
        }
        Ok(())
    }
}

impl WorkflowEngine {
    /// Arming and posting results both select a saved version by id. Fail the action if
    /// that version cannot be read, without substituting a newer definition.
    pub(crate) async fn version_target(
        &self,
        version: WorkflowVersionId,
    ) -> Result<WorkflowTarget, HandlerError> {
        let kinds = Arc::clone(&self.reloader.kinds);
        self.reloader
            .pool
            .read(ReadLength::Short, move |connection| {
                let row = WorkflowVersions::new(connection).read_version(version)?;
                let body = parse_stored_workflow_body(&row.definition_body)?;
                Ok::<_, WorkflowVersionsError>(kinds.workflow_target(
                    row.definition_id,
                    &body.trigger,
                    &body.nodes,
                ))
            })
            .await
            .map_err(HandlerError::from)
    }
}

impl WorkflowRunStarter {
    // The checks, in order, before anything is made: the version, a trigger's fire under the
    // start rule, the session, a project named beside a project session, a named project
    // with no attached folder, the trigger inputs (reused on retry), the repository and provider
    // the steps need, the run's graph, a node run's target on its main flow, then the pins.
    pub(super) async fn check(
        &self,
        start: &WorkflowRunStart,
        target: Option<&WorkflowNodeId>,
        pins_mode: WorkflowRunMode,
        prospective: Option<SessionWorkingFolder>,
    ) -> Result<CheckedStart, WorkflowRunStartError> {
        // A tool already checked the pinned version under the calling run's
        // posture. Never replace a lost grant with the machine owner's authority.
        let judged_owner = match &start.arrival {
            WorkflowStartArrival::Trigger => Some(self.machines.read_owner().await?),
            WorkflowStartArrival::Person => None,
            WorkflowStartArrival::Agent(cancel) => {
                crate::agent_tools::admit(Some(cancel))?;
                None
            }
        };
        let workflow_version_id = start.workflow_version_id;
        let session_id = start.session_id;
        let project_id = start.project_id;
        let prospective = start
            .parent_step
            .as_ref()
            .map(|call| call.folder.clone())
            .or(prospective);
        // The workflow's row is read once its version names it.
        let (version, session, project_root) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let version = WorkflowVersions::new(connection)
                    .read_version(workflow_version_id)
                    .map(|version| {
                        let definition = read_definition_scope(connection, version.definition_id);
                        (version, definition)
                    });
                let project_root = project_id
                    .map(|project_id| read_project_root_on(connection, &project_id))
                    .transpose();
                Ok::<_, WorkflowRunStartError>((
                    version,
                    match prospective {
                        Some(folder) => Ok(folder),
                        None => read_working_folder(connection, &session_id),
                    },
                    project_root,
                ))
            })
            .await?;
        let (version, definition) = version?;
        let (pin_data_json, provider, browser) = definition?;
        let sandbox_background_browser = match browser {
            WorkflowBackgroundBrowser::SettingsDefault => self.browser.sandboxed_by_default(),
            WorkflowBackgroundBrowser::Sandboxed => true,
            WorkflowBackgroundBrowser::NotSandboxed => false,
        };
        let body = parse_stored_workflow_body(&version.definition_body)?;
        if let Some(owner) = judged_owner {
            let target =
                self.kinds
                    .workflow_target(version.definition_id, &body.trigger, &body.nodes);
            let decision =
                WorkflowAction::Start(target).check(&self.authorizer, owner.as_ref(), None);
            if let PolicyDecision::Deny { errors } = decision {
                return Err(start_denied(&errors).into());
            }
        }
        let mut session = session?;
        if (matches!(start.arrival, WorkflowStartArrival::Trigger)
            && start.receipt.is_none()
            && start.parent_step.is_none())
            || start
                .receipt
                .as_ref()
                .is_some_and(|receipt| receipt.own_folder)
        {
            // An unattended run has a session for its history, but no chat checkout.
            session.shape = SessionShape::Chat;
            session.working_folder = None;
            session.repository = None;
        }
        // A project session's run works in that session's repository, so it names no other.
        if start.project_id.is_some() && session.shape == SessionShape::Project {
            return Err(DomainError::new(
                "This session works in its project's repository, so its run names no other \
                 project.",
                RefusalCode::WorkflowRunProjectOnProjectSession,
            )
            .into());
        }
        // A named project's run works in that project's folder, which it needs attached.
        let project_root = match (project_id, project_root?.flatten()) {
            (Some(project_id), None) => {
                return Err(DomainError::from(RepoRefusal::ProjectNotFound { project_id }).into());
            }
            (_, project_root) => project_root,
        };
        let declared_inputs = body
            .trigger
            .inputs
            .as_ref()
            .map_or(&[][..], UniqueList::as_slice)
            .to_vec();
        let start_items = match (&start.input, target) {
            // A node run with omitted input looks for earlier trigger data before filling defaults.
            (None, Some(_)) => None,
            // A retry's trigger, where it runs again, starts on the items its source run's did,
            // so nothing is filled anew.
            (input, _) if start.mode == WorkflowRunMode::Retry => input.clone(),
            (input, _) => Some(fill_start_items(&declared_inputs, input.as_deref())?),
        };
        let works_in_repository = session.shape == SessionShape::Project || project_root.is_some();
        let (nodes, graph) =
            check_run_graph(&self.kinds, &body, works_in_repository, provider.is_some())?;
        if let Some(target) = target
            && !graph.is_on_main_flow(target)
        {
            return Err(DomainError::new(
                format!(
                    "Workflow version {workflow_version_id} has no main step with id {}.",
                    target.as_str()
                ),
                RefusalCode::WorkflowNodeNotFound,
            )
            .with_detail(serde_json::json!({
                "workflowVersionId": workflow_version_id, "nodeId": target,
            }))
            .into());
        }
        if let Some(refusal) = package_refusal(&self.pool, workflow_version_id, &body.nodes).await?
        {
            return Err(refusal.into());
        }
        let pins = hash_run_pins(pin_data_json.as_deref(), pins_mode, &graph)?;
        Ok(CheckedStart {
            sandbox_background_browser,
            fire: None,
            activation: SessionEventLinkage::default(),
            definition_id: version.definition_id,
            workflow_name: body.name,
            trigger_node: WorkflowRunTrigger {
                missed_fire: None,
                kind: start.trigger_kind,
                node_id: body.trigger.id,
            },
            nodes,
            graph: Arc::new(graph),
            declared_inputs,
            start_items,
            session,
            project_root,
            pins,
            provider,
        })
    }
}

/// A start and a repair must both refuse unresolved Code steps before running any node.
pub(crate) async fn package_refusal(
    pool: &DatabaseReadPool,
    version: WorkflowVersionId,
    nodes: &[WorkflowNode],
) -> Result<Option<DomainError>, WorkflowVersionsError> {
    if !nodes.iter().any(|node| Program::of(node).is_some()) {
        return Ok(None);
    }
    let locks = pool
        .read(ReadLength::Short, move |connection| {
            Ok::<_, WorkflowVersionsError>(WorkflowVersions::new(connection).locks(version)?)
        })
        .await?;
    Ok(locks.check(nodes).err())
}

/// The nodes of `body`, its trigger's among them, by id, and its run graph over `kinds`, for a run
/// that works in a project's repository where `works_in_repository` holds and has a provider where
/// `has_provider` does. Refuses `workflow.run.repositoryRequired` or
/// `workflow.run.providerRequired` for an enabled step that needs what the run lacks, then
/// `workflow.run.nodeKindUnavailable` for each node whose kind the table does not list at its
/// version, then `workflow.run.handleUndeclared` for each edge end its node's kind does not
/// declare.
pub(crate) fn check_run_graph(
    kinds: &NodeKindTable,
    body: &WorkflowDocumentHashedBody,
    works_in_repository: bool,
    has_provider: bool,
) -> Result<(HashMap<WorkflowNodeId, WorkflowNode>, RunGraph), DomainError> {
    let trigger_node = WorkflowNode::from(&body.trigger);
    // A step that needs a repository runs only in a project's: a project session's, whose
    // workspace the start binds even while it is still preparing, or a named project's; a chat's
    // own folder is none.
    if !works_in_repository {
        let needing = enabled_nodes_needing(Some(&trigger_node), &body.nodes, |node| {
            kinds
                .kind_of(node)
                .is_some_and(|kind| kind.spec.needs_repository())
        });
        if let Some(node_ids) = BoundedVec::new(needing) {
            return Err(DomainError::new(
                "The workflow holds a step that needs a project's repository, and this start \
                     works in none.",
                RefusalCode::WorkflowRunRepositoryRequired,
            )
            .with_detail(WorkflowRunRepositoryRequiredDetails { node_ids }));
        }
    }
    // A step that runs in a sandbox runs in the workflow's provider's; with none it cannot.
    if !has_provider {
        let needing = enabled_nodes_needing(Some(&trigger_node), &body.nodes, |node| {
            kinds
                .kind_of(node)
                .is_some_and(|kind| kind.spec.runs_in_sandbox(&node.params))
        });
        if let Some(node_ids) = BoundedVec::new(needing) {
            return Err(DomainError::new(
                "The workflow holds a step that runs in a provider's sandbox, and it names no \
                     provider.",
                RefusalCode::WorkflowRunProviderRequired,
            )
            .with_detail(WorkflowRunProviderRequiredDetails { node_ids }));
        }
    }
    // The graph holds every node, disabled ones too, so each node's kind must be listed at its
    // version; every node that is not is named at once, in document order.
    let unavailable: Vec<WorkflowNodeId> = std::iter::once(&trigger_node)
        .chain(&body.nodes)
        .filter(|node| kinds.kind_of(node).is_none())
        .map(|node| node.id.clone())
        .collect();
    if !unavailable.is_empty() {
        return Err(node_kind_unavailable(unavailable));
    }
    // The run's nodes are its trigger's and its version's.
    let nodes: HashMap<WorkflowNodeId, WorkflowNode> = std::iter::once(trigger_node)
        .chain(body.nodes.iter().cloned())
        .map(|node| (node.id.clone(), node))
        .collect();
    let undeclared = undeclared_handles(&nodes, &body.edges, kinds);
    if !undeclared.is_empty() {
        return Err(handle_undeclared(undeclared));
    }
    let graph =
        RunGraph::new(&nodes, &body.trigger.id, &body.edges, kinds).map_err(
            |error| match error {
                RunGraphError::UnknownKind { node_id } => node_kind_unavailable(vec![node_id]),
                RunGraphError::UndeclaredHandle { node_id, handle } => {
                    handle_undeclared(vec![(node_id, handle)])
                }
            },
        )?;
    Ok((nodes, graph))
}

/// A start without a payload emits one item holding the defaults, or `{}` with no declarations.
/// A trigger with no declarations passes supplied items through, including an explicit empty list.
/// Refuses `workflow.run.inputRequired` for an input left unfilled or a value that does not fit.
pub(super) fn fill_start_items(
    declared: &[WorkflowTriggerInput],
    input: Option<&[WorkflowItem]>,
) -> Result<Vec<WorkflowItem>, DomainError> {
    if declared.is_empty()
        && let Some(items) = input
    {
        return Ok(items.to_vec());
    }
    let supplied = input.unwrap_or_default();
    let filled = fill_workflow_trigger_inputs(declared, supplied).map_err(|details| {
        DomainError::new(
            "The start leaves an input unfilled, or gives one a value that does not fit it.",
            RefusalCode::WorkflowRunInputRequired,
        )
        .with_detail(details)
    })?;
    Ok(vec![WorkflowItem {
        json: AnyValue(serde_json::to_value(&filled).expect("input values write as a JSON object")),
        binary: None,
        paired_item: None,
        error: None,
    }])
}

// The workflow's stored pins and its provider.
fn read_definition_scope(
    connection: &Connection,
    definition_id: WorkflowDefinitionId,
) -> rusqlite::Result<(
    Option<String>,
    Option<ProviderId>,
    WorkflowBackgroundBrowser,
)> {
    connection.prepare_cached(DEFINITION_SCOPE_SQL)?.query_row(
        [definition_id.text().as_str()],
        |row| {
            Ok((
                row.get(0)?,
                optional_text_column(row, 1, closed_word)?,
                text_column(row, 2, closed_word)?,
            ))
        },
    )
}

/// The refusal of a start the workflow start rule denied, with the rule's errors when it gave
/// any.
fn start_denied(errors: &[String]) -> DomainError {
    let refusal = DomainError::new(
        "This workflow may not start: a rule stops it.",
        RefusalCode::WorkflowRunStartDenied,
    );
    if errors.is_empty() {
        refusal
    } else {
        refusal.with_detail(serde_json::json!({ "errors": errors }))
    }
}

// The refusal naming `node_ids`, whose kinds the table does not list at their versions; at least
// one.
fn node_kind_unavailable(node_ids: Vec<WorkflowNodeId>) -> DomainError {
    DomainError::new(
        "The workflow holds a step whose kind this daemon no longer offers at its version.",
        RefusalCode::WorkflowRunNodeKindUnavailable,
    )
    .with_detail(WorkflowRunNodeKindUnavailableDetails {
        node_ids: BoundedVec::new(node_ids).expect("a refused kind names a node"),
    })
}

// The refusal naming each edge end in `ends` whose handle its node's kind does not declare; at
// least one.
fn handle_undeclared(ends: Vec<(WorkflowNodeId, NonEmptyText)>) -> DomainError {
    let (node_ids, handles) = ends.into_iter().unzip();
    DomainError::new(
        "The workflow joins a step at a connection its kind no longer has.",
        RefusalCode::WorkflowRunHandleUndeclared,
    )
    .with_detail(WorkflowRunHandleUndeclaredDetails {
        node_ids: BoundedVec::new(node_ids).expect("a refused handle names its node"),
        handles: BoundedVec::new(handles).expect("a refused handle is named"),
    })
}

// Each undeclared main or tool handle once, in edge order.
fn undeclared_handles(
    nodes: &HashMap<WorkflowNodeId, WorkflowNode>,
    edges: &[WorkflowEdge],
    kinds: &NodeKindTable,
) -> Vec<(WorkflowNodeId, NonEmptyText)> {
    let handles: HashMap<&WorkflowNodeId, WorkflowNodeHandles> = nodes
        .iter()
        .filter_map(|(node_id, node)| Some((node_id, kinds.kind_rules(node)?.handles)))
        .collect();
    let mut undeclared = Vec::new();
    for edge in edges {
        for (node_id, handle, mode) in [
            (
                &edge.source,
                &edge.source_handle,
                WorkflowHandleMode::Outputs,
            ),
            (
                &edge.target,
                &edge.target_handle,
                WorkflowHandleMode::Inputs,
            ),
        ] {
            let is_declared = handles.get(node_id).is_some_and(|declared| {
                declared.declared_position(handle.as_str(), mode).is_some()
            });
            let end = (node_id.clone(), handle.clone());
            if !is_declared && !undeclared.contains(&end) {
                undeclared.push(end);
            }
        }
    }
    undeclared
}
