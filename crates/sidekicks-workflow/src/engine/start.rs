//! Starting a run: the checks a start passes before anything is written (a trigger's fire under
//! the workflow start rule, the pinned version, the session, a project named beside a project
//! session, a named project's folder, the trigger's declared inputs, a project's repository for
//! the steps that need one and the workflow's provider for the steps that run in its sandbox), the
//! folder the run works in, a project session's run bound to that session's workspace and a named
//! project's run bound in a workspace of its own, the scope its steps share and the input its
//! trigger step starts on, and the one write of the run's row with its execution context and its
//! `workflow.run.started`, which holds a run joining a chain at its limit and appends a joining
//! run's `workflow.chain.runJoined` in its chain's first run's session.
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock};

use jiff::tz::TimeZone;
use rusqlite::Connection;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::{
    WorkflowDefinitionId, WorkflowName, WorkflowNode, WorkflowNodeId, WorkflowTriggerInput,
    WorkflowVersionId,
};
use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_contracts::workflow::kept_values::WorkflowKeptValue;
use sidekicks_contracts::workflow::run::events::{
    WorkflowChainRunJoinedPayload, WorkflowNodeRun, WorkflowRunStartedPayload,
};
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::WorkflowPayloadRef;
use sidekicks_contracts::workflow::run::trigger::{
    WorkflowRunChainPlace, WorkflowRunMode, WorkflowRunTrigger, WorkflowStartedBy,
    WorkflowTriggerKind,
};
use sidekicks_policy::authorizer::Authorizer;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::optional_text_column;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_store::machine::registry::MachineRegistry;
use sidekicks_workspace::project::records::{AttachedProjectRoot, session_project_sql};
use sidekicks_workspace::run_setup_gates::execution_root::context::{
    RunContextBinding, SessionRunBinder, context_statement, context_write_refusal,
};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_mount_environment_rows};
use tokio_util::sync::CancellationToken;

use crate::definitions::kept_values::WorkflowKeptValueStore;
use crate::definitions::versions::history::current_version_guard;
use crate::engine::chain::read_chain_question;
use crate::engine::event_record::{EndedRunFaults, EngineFault, EngineRecorder};
use crate::engine::partial_run::PARTIAL_RUN_PLAN_STATEMENT_CAPACITY;
use crate::engine::ports::{StepPayloadArtifacts, WorkflowRunLimits};
use crate::engine::tick::{RunGraph, RunPin, RunScope};
use crate::engine::under_way::{RunUnderWay, RunsUnderWay};
use crate::kinds::NodeKindTable;
use crate::runs::creation::{
    CHAIN_COUNT_STATEMENT_INDEX, CHAIN_ROOT_CHECK_STATEMENT_INDEX, WorkflowRunCreation,
    execution_context_statement_index, is_chain_full, trigger_step_key,
    workflow_run_creation_statements,
};
use crate::secrets::redaction::RunRedaction;

use self::folder::{PreparedStart, RunFolder};
use self::pins::started_pins;
use self::retry::RetriedRun;
pub(super) use self::retry::WorkflowRunRetry;
use super::commands::RunReceipt;

mod admission;
mod check;
mod errors;
mod folder;
pub(crate) mod hold;
mod node_run;
mod pins;
pub(crate) mod reload;
mod retry;
mod stored_payloads;

pub(crate) use self::check::{check_run_graph, package_refusal};
pub(crate) use self::errors::WorkflowRunStartError;
pub(crate) use self::node_run::{StartedNodeRun, StartedReusedStep};
#[cfg(test)]
pub(crate) use self::pins::started_pin_data;
pub(crate) use self::pins::{hash_pin_data, hash_run_pins};
pub(crate) use self::reload::{
    ReloadedRepin, ReloadedRun, ReloadedScope, ReloadedStep, ReplayedEvent,
};
pub(crate) use self::stored_payloads::StartPayloads;

/// The statements a start prepares on a read connection: the pinned version by its id, the
/// session's working folder, the workflow's pins and provider, a named project's folder, its
/// project's environment rows, the session's project and a joining run's chain's first run; a
/// retry's reads of its source run, the named node's latest step and the trigger's first input;
/// the start's receipt, its session and trigger, the source of a re-run,
/// and a partial run's plan, whose read of each node's steps a retry shares.
pub(crate) const WORKFLOW_RUN_START_STATEMENT_CAPACITY: usize =
    13 + PARTIAL_RUN_PLAN_STATEMENT_CAPACITY;

// The project the session works in, NULL for a chat.
static SESSION_PROJECT_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT {}", session_project_sql("?1")));

/// How a start reached the engine, which decides whether the workflow start rule judges it here.
#[derive(Clone, Debug)]
pub(crate) enum WorkflowStartArrival {
    /// The person's own start, from any of their devices, which no rule judges.
    Person,
    /// An agent's start, which the rule judged when its tool asked.
    Agent(AppendCancellation),
    /// A trigger's fire, which the rule judges here, when it fires.
    Trigger,
}

/// One start: the version it pins, the session it lives in, the project it names, how and by whom
/// it was started, its place in its chain and the items it was given.
#[derive(Clone, Debug)]
pub(crate) struct WorkflowRunStart {
    /// The command the start answers, absent on a start made without a client.
    pub(crate) receipt: Option<RunReceipt>,
    /// The version the run pins.
    pub workflow_version_id: WorkflowVersionId,
    /// The session the run lives in.
    pub session_id: SessionId,
    /// The project whose repository the start names; `None` where it names none.
    pub project_id: Option<ProjectId>,
    /// How it was started.
    pub mode: WorkflowRunMode,
    /// The kind of trigger it is recorded under.
    pub trigger_kind: WorkflowTriggerKind,
    /// How the start reached the engine.
    pub arrival: WorkflowStartArrival,
    /// Who or what started it.
    pub started_by: WorkflowStartedBy,
    /// The exact execution that asked for this child run and its recorded placement.
    pub parent_step: Option<Box<super::children::ChildCall>>,
    /// Its place in its chain.
    pub chain: WorkflowRunChainPlace,
    /// The first item's `json` fills the trigger's declared inputs. Omitted input uses defaults
    /// on a fresh run. Node runs and retries look for the earlier trigger data first.
    pub input: Option<Vec<WorkflowItem>>,
}

/// A run the start wrote: the scope its steps share, which holds the folder it works in, the graph
/// of its pinned version, the input its trigger step starts on where it runs, what a node run
/// covers and reuses, and the sequence of its started event's write.
pub(crate) struct StartedRun {
    /// What the run's steps share, built once here.
    pub(crate) scope: Arc<RunScope>,
    /// The graph of its pinned version, built once by the start's checks.
    pub(crate) graph: Arc<RunGraph>,
    /// The input its trigger step starts on; `None` on a node run or a retry that reuses its
    /// trigger's step.
    pub(crate) trigger: Option<StartedTrigger>,
    /// The places a node run or a retry covers and the earlier steps it replays; `None` on a whole
    /// run.
    pub(crate) node_run: Option<StartedNodeRun>,
    /// The sequence of `workflow.run.started`, whose write readied the trigger step where it runs.
    pub(crate) started_sequence: SafeInt<0>,
    /// The run's hold as under way, taken before the start's own lets go, which the tick keeps
    /// until it ends the run.
    pub(crate) under_way: RunUnderWay,
}

/// The input a run's trigger step starts on, as its `pending` row stores it and as items.
pub(crate) struct StartedTrigger {
    /// The input as stored.
    pub(crate) input_ref: WorkflowPayloadRef,
    /// Its items, kept so the run reads back no artifact the start just wrote.
    pub(crate) items: Vec<WorkflowItem>,
}

/// How a start that passed its checks ended.
#[derive(Debug)]
pub(crate) enum WorkflowStartOutcome {
    /// The run and its started event were written.
    Started(StartedRun),
    /// The run joins a chain that has reached its ask-after limit with no Keep going answer, so
    /// nothing was written; the chain's question decides whether it starts.
    HeldOnChain {
        /// The chain's first run.
        chain_root_run_id: WorkflowRunId,
    },
}

/// What a start's checks read: the workflow with its stored pins and provider, its version's body
/// as the run needs it, the session's working folder and the named project's folder.
struct CheckedStart {
    sandbox_background_browser: bool,
    fire: Option<crate::triggers::FireReceipt>,
    activation: SessionEventLinkage,
    definition_id: WorkflowDefinitionId,
    workflow_name: WorkflowName,
    trigger_node: WorkflowRunTrigger,
    nodes: HashMap<WorkflowNodeId, WorkflowNode>,
    /// The graph of the pinned version, built once here.
    graph: Arc<RunGraph>,
    /// The inputs the trigger declares.
    declared_inputs: Vec<WorkflowTriggerInput>,
    /// The items the trigger step starts on; `None` where it does not run, or until a node run
    /// with omitted input or a retry decides what it runs on.
    start_items: Option<Vec<WorkflowItem>>,
    session: SessionWorkingFolder,
    /// The folder of the project the start names, which its run works in; `None` where it names
    /// none.
    project_root: Option<AttachedProjectRoot>,
    /// The pins the run honors, each hashed once here.
    pins: HashMap<WorkflowNodeId, RunPin>,
    provider: Option<ProviderId>,
}

/// What a run's scope reads beside its version and its workflow's row: the session's project and
/// that project's environment rows, and the workflow's kept values.
struct ScopeReads {
    environment_rows: Vec<EnvironmentRow>,
    project: Option<ProjectId>,
    kept_values: Vec<WorkflowKeptValue>,
    /// The session of the chain's first run a joining run counts on, which takes its
    /// `workflow.chain.runJoined`; `None` for a run that starts its chain.
    chain_root_session: Option<SessionId>,
}

/// What a [`WorkflowRunStarter`] reads, writes and asks through.
pub(crate) struct WorkflowRunStarterDependencies {
    /// The session's browser page, opened on demand.
    pub(crate) browser: Arc<dyn super::ports::browser::WorkflowBrowser>,
    /// The read pool every read of a start goes through.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The event log each start's write is appended to.
    pub(crate) event_log: Arc<EventLogService>,
    /// The writer each payload a start stores is reserved under its run through.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The machine's registry, whose owner a trigger's fire is judged as.
    pub(crate) machines: Arc<MachineRegistry>,
    /// The rules a trigger's fire is judged under.
    pub(crate) authorizer: Arc<Authorizer>,
    /// The store of a trigger input above the inline cap.
    pub(crate) payloads: Arc<dyn StepPayloadArtifacts>,
    /// The limits a run is held to, a joining run's chain count among them.
    pub(crate) run_limits: Arc<dyn WorkflowRunLimits>,
    /// The values each workflow keeps, which its runs read.
    pub(crate) kept_values: Arc<WorkflowKeptValueStore>,
    /// The kinds a start reads its steps' needs from.
    pub(crate) kinds: Arc<NodeKindTable>,
    /// Binds a project session's run to that session's workspace and a named project's run in a
    /// workspace of its own, and is told once the run's write holding its context commits.
    pub(crate) binder: Arc<dyn SessionRunBinder>,
    /// The data folder a run's own folder is made in.
    pub(crate) data_folder: RemovalRoot,
    /// The engine's record, which takes what a held start could not clean up.
    pub(crate) recorder: Arc<EngineRecorder>,
    /// The runs under way, each start holding its run's id until it returns and the run it hands
    /// the tick holding it until the tick ends the run, which the leftover sweep of a session
    /// reloaded reads.
    pub(crate) runs_under_way: Arc<RunsUnderWay>,
}

/// Starts workflow runs: checks each start, prepares the run's folder, reads the scope its steps
/// share, builds its trigger input, and writes the run's row with its started event in one write.
pub(crate) struct WorkflowRunStarter {
    browser: Arc<dyn super::ports::browser::WorkflowBrowser>,
    pool: Arc<DatabaseReadPool>,
    appender: SessionEventAppender,
    writer: Arc<DatabaseWriter>,
    machines: Arc<MachineRegistry>,
    authorizer: Arc<Authorizer>,
    payloads: Arc<dyn StepPayloadArtifacts>,
    run_limits: Arc<dyn WorkflowRunLimits>,
    kept_values: Arc<WorkflowKeptValueStore>,
    kinds: Arc<NodeKindTable>,
    binder: Arc<dyn SessionRunBinder>,
    data_folder: RemovalRoot,
    recorder: Arc<EngineRecorder>,
    runs_under_way: Arc<RunsUnderWay>,
}

impl super::WorkflowEngine {
    /// Commits the cursor and fired event with the run. A chain awaiting approval has no run yet.
    pub(crate) async fn fire(
        &self,
        start: WorkflowRunStart,
        receipt: crate::triggers::FireReceipt,
        session: super::WorkflowSession<'_>,
        armed: &super::WorkflowPlacement,
    ) -> Result<Option<WorkflowRunId>, sidekicks_ipc::registry::HandlerError> {
        let permit = self.reserve().await?;
        if session.version != start.workflow_version_id || &session.placement != armed {
            return Err(check::placement_changed().into());
        }
        let mut checked = self
            .starter
            .check(&start, None, start.mode, session.prospective())
            .await?;
        checked.trigger_node.missed_fire = receipt.missed_fire.clone();
        checked.fire = Some(receipt);
        let outcome = self
            .starter
            .start_checked(start, checked, None, (None, None), Some(session))
            .await?;
        match outcome {
            WorkflowStartOutcome::HeldOnChain { .. } => Ok(None),
            WorkflowStartOutcome::Started(run) => {
                Ok(Some(run.dispatch(permit.slot).workflow_run_id))
            }
        }
    }
}

/// Identifies a start before it stores either a run or an acknowledgment of that run.
pub(crate) fn mint_run_id() -> WorkflowRunId {
    WorkflowRunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id")
}

impl WorkflowRunStarter {
    /// The starter over `dependencies`.
    pub(crate) fn new(dependencies: WorkflowRunStarterDependencies) -> Self {
        let WorkflowRunStarterDependencies {
            pool,
            event_log,
            writer,
            machines,
            browser,
            authorizer,
            payloads,
            run_limits,
            kept_values,
            kinds,
            binder,
            data_folder,
            recorder,
            runs_under_way,
        } = dependencies;
        Self {
            pool,
            appender: SessionEventAppender::new(event_log, SESSION_EVENT_VERSION.clone()),
            writer,
            machines,
            browser,
            authorizer,
            payloads,
            run_limits,
            kept_values,
            kinds,
            binder,
            data_folder,
            recorder,
            runs_under_way,
        }
    }

    /// Starts `start`'s run: checks it, prepares its folder, a project session's run bound to that
    /// session's workspace and a named project's run in a workspace of its own, reads the scope
    /// its steps share, builds its trigger input, then writes its row, its execution context and
    /// its `workflow.run.started` together, the event's instant the row's start, the context's and
    /// the scope's. A run joining a chain at its limit is held, with nothing written. Fails with
    /// [`WorkflowRunStartError::Refused`] (`workflow.run.startDenied`,
    /// `workflow.run.projectOnProjectSession`, `project.notFound` for a named project with no
    /// attached folder, `workflow.run.inputRequired`, `workflow.run.repositoryRequired`,
    /// `workflow.run.providerRequired`, `workflow.run.nodeKindUnavailable`,
    /// `workflow.run.handleUndeclared`), [`WorkflowRunStartError::Version`]
    /// (`workflow.version.notFound`) or [`WorkflowRunStartError::Session`] (`session.notFound`)
    /// before anything is made, with [`WorkflowRunStartError::Binding`] when a run cannot be
    /// bound or its context's write is refused, and with the other variants when a read, the
    /// folder, the payload store or the write fails; the run's own folder, with its workflow's
    /// runs folder once that is empty, the payloads it stored and the workspace a named
    /// project's binding made go with every outcome but a start. A held start whose folder, stored
    /// input or workspace cannot be removed is still answered held, the removal's failure going to
    /// the engine's record.
    pub(crate) async fn start(
        &self,
        start: WorkflowRunStart,
        session: Option<super::WorkflowSession<'_>>,
    ) -> Result<WorkflowStartOutcome, WorkflowRunStartError> {
        let prospective = session
            .as_ref()
            .and_then(super::WorkflowSession::prospective);
        let checked = self.check(&start, None, start.mode, prospective).await?;
        self.start_checked(start, checked, None, (None, None), session)
            .await
    }

    async fn held_chain(
        &self,
        chain: &WorkflowRunChainPlace,
    ) -> Result<Option<WorkflowRunId>, WorkflowRunStartError> {
        let WorkflowRunChainPlace::Joins {
            chain_root_run_id, ..
        } = *chain
        else {
            return Ok(None);
        };
        let chain_ask_after = self.run_limits.chain_ask_after_runs();
        self.pool
            .read(ReadLength::Short, move |connection| {
                let full = is_chain_full(connection, &chain_root_run_id, chain_ask_after)?;
                Ok(full.then_some(chain_root_run_id))
            })
            .await
    }

    async fn prepare_and_write(
        &self,
        start: WorkflowRunStart,
        checked: CheckedStart,
        retried: Option<&RetriedRun>,
        node_run: (Option<WorkflowNodeRun>, Option<StartedNodeRun>),
        workflow_run_id: WorkflowRunId,
        cancel: Option<AppendCancellation>,
    ) -> Result<WorkflowStartOutcome, WorkflowRunStartError> {
        let is_run_owned = checked.project_root.is_some();
        // What a start that makes no run cannot clean up, each on the one sequence of its run.
        let mut faults = self.recorder.ended_run_faults();
        let prepared = match self
            .prepare(&start, workflow_run_id, &checked, cancel)
            .await
        {
            Ok(prepared) => prepared,
            Err(error) if is_run_owned => {
                return self
                    .discard_run_workspace(workflow_run_id, Err(error), &mut faults)
                    .await;
            }
            Err(error) => return Err(error),
        };
        let mut stored = StartPayloads::new(
            &self.writer,
            &*self.payloads,
            start.session_id,
            workflow_run_id,
        );
        let mut ended = self
            .write(start, checked, &prepared, retried, node_run, &mut stored)
            .await;
        if matches!(ended, Ok(WorkflowStartOutcome::Started(_))) {
            return ended;
        }
        let run_id = prepared.workflow_run_id;
        for (artifact_id, removal) in stored.discard().await {
            ended = match ended {
                Ok(held) => {
                    faults
                        .fault(run_id, EngineFault::HeldStartLeftBehind, &*removal)
                        .await;
                    Ok(held)
                }
                Err(error) => Err(WorkflowRunStartError::PayloadLeft {
                    artifact_id,
                    ended: Box::new(error),
                    removal,
                }),
            };
        }
        if let RunFolder::Own(folder) = prepared.folder
            && let Err((folder, removal)) = folder.remove_run().await
        {
            ended = match ended {
                Ok(held) => {
                    faults
                        .fault(run_id, EngineFault::HeldStartLeftBehind, &removal)
                        .await;
                    Ok(held)
                }
                Err(error) => Err(WorkflowRunStartError::FolderLeft {
                    folder,
                    ended: Box::new(error),
                    removal,
                }),
            };
        }
        if is_run_owned {
            return self.discard_run_workspace(run_id, ended, &mut faults).await;
        }
        ended
    }

    // Deletes the workspace a named project's binding made for run `workflow_run_id`, which no
    // start made; a held start whose workspace cannot be deleted is still answered held, the
    // failure going to `faults`.
    async fn discard_run_workspace(
        &self,
        workflow_run_id: WorkflowRunId,
        ended: Result<WorkflowStartOutcome, WorkflowRunStartError>,
        faults: &mut EndedRunFaults<'_>,
    ) -> Result<WorkflowStartOutcome, WorkflowRunStartError> {
        let Err(removal) = self.binder.discard_project_run(workflow_run_id).await else {
            return ended;
        };
        match ended {
            Ok(held) => {
                faults
                    .fault(workflow_run_id, EngineFault::HeldStartLeftBehind, &removal)
                    .await;
                Ok(held)
            }
            Err(error) => Err(WorkflowRunStartError::WorkspaceLeft {
                workflow_run_id,
                ended: Box::new(error),
                removal,
            }),
        }
    }

    // What the run's scope reads beside its version and its workflow's row: one pooled read of the
    // project's environment rows, by the bound workspace's mount where the run is bound, the
    // session's project and a joining run's chain's first run, then the workflow's kept values.
    // Fails with `ChainRootMissing` for a chain whose first run is not a stored first run.
    async fn read_scope(
        &self,
        session_id: SessionId,
        checked: &CheckedStart,
        binding: Option<&RunContextBinding>,
        chain: &WorkflowRunChainPlace,
    ) -> Result<ScopeReads, WorkflowRunStartError> {
        let bound_mount = binding.map(RunContextBinding::repo_mount_id);
        let chain_root_run_id = match chain {
            WorkflowRunChainPlace::Joins {
                chain_root_run_id, ..
            } => Some(*chain_root_run_id),
            WorkflowRunChainPlace::Starts {} => None,
        };
        let (environment_rows, project, chain_root) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                let (environment_rows, project) = match bound_mount {
                    Some(repo_mount_id) => (
                        read_mount_environment_rows(connection, repo_mount_id)?,
                        read_session_project(connection, &session_id)?,
                    ),
                    None => (Vec::new(), None),
                };
                let chain_root = match chain_root_run_id {
                    Some(root) => Some(
                        read_chain_question(connection, &root)?
                            .map(|question| question.keys.session_id)
                            .ok_or(WorkflowRunStartError::ChainRootMissing {
                                chain_root_run_id: root,
                            })?,
                    ),
                    None => None,
                };
                Ok::<_, WorkflowRunStartError>((environment_rows, project, chain_root))
            })
            .await?;
        let kept_values = self.kept_values.read(checked.definition_id).await?;
        Ok(ScopeReads {
            environment_rows,
            project,
            kept_values,
            chain_root_session: chain_root,
        })
    }

    // Reads the run's scope, builds the trigger step's input where it runs and stores again in
    // this run's session each output `node_run` replays from another, then commits the run's row,
    // with its chain's count for a joining run, the run it retries for a retry and the node run's
    // target, and its started event, naming every step it replays, whose instant is the row's
    // start. The scope is read first, so a failed read leaves no stored payload behind; each
    // payload it stores, its pins past the inline cap among them, is reserved in `stored` under the
    // run, which the run's write forgets and the start deletes when no run is made.
    async fn write(
        &self,
        start: WorkflowRunStart,
        checked: CheckedStart,
        prepared: &PreparedStart,
        retried: Option<&RetriedRun>,
        node_run: (Option<WorkflowNodeRun>, Option<StartedNodeRun>),
        stored: &mut StartPayloads<'_>,
    ) -> Result<WorkflowStartOutcome, WorkflowRunStartError> {
        let agent = matches!(start.arrival, WorkflowStartArrival::Agent(_));
        let WorkflowRunStart {
            workflow_version_id,
            session_id,
            project_id,
            receipt,
            mode,
            started_by,
            parent_step: caller,
            chain,
            ..
        } = start;
        let workflow_run_id = prepared.workflow_run_id;
        let parent_step = caller.as_ref().map(|call| call.step.clone());
        let folder_run_id = match &prepared.folder {
            RunFolder::Own(_) => Some(workflow_run_id),
            RunFolder::Session(_) => caller.as_ref().and_then(|call| call.folder_run_id),
        };
        let scope_reads = self
            .read_scope(session_id, &checked, prepared.binding.as_ref(), &chain)
            .await?;
        let trigger_step = trigger_step_key(workflow_run_id, &checked.trigger_node);
        let trigger_input = match &checked.start_items {
            Some(items) => Some(
                stored
                    .store(&trigger_step, items)
                    .await
                    .map_err(WorkflowRunStartError::from_start_payload)?,
            ),
            None => None,
        };
        let (node_run, mut replayed) = node_run;
        if let Some(replayed) = &mut replayed {
            replayed.store_in_session(session_id, stored).await?;
        }
        let (pin_data, pin_data_ref) = started_pins(stored, &trigger_step, &checked.pins).await?;
        let retried_run_id = retried.map(|retried| retried.workflow_run_id);
        let retried_mode = retried.and_then(|retried| retried.first_mode);
        // The limit is read at each joining start, so a changed setting holds the next one.
        let chain_ask_after = match chain {
            WorkflowRunChainPlace::Joins { .. } => self.run_limits.chain_ask_after_runs(),
            WorkflowRunChainPlace::Starts {} => None,
        };
        let creation = WorkflowRunCreation {
            workflow_run_id,
            workflow_version_id,
            session_id,
            mode,
            trigger: checked.trigger_node.clone(),
            started_by: started_by.clone(),
            parent_step: parent_step.clone(),
            folder_run_id,
            chat_mount_id: prepared.chat_mount_id,
            chain: chain.clone(),
            execution_context: prepared
                .binding
                .as_ref()
                .map(|binding| context_statement(binding, &prepared.started_at)),
            provider: checked.provider.clone(),
            sandbox_background_browser: checked.sandbox_background_browser,
            started_at: prepared.started_at.clone(),
            trigger_input: trigger_input.clone(),
            node_run: node_run.clone(),
            retried_run_id,
        };
        let draft = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::WorkflowRunStarted(WorkflowRunStartedPayload {
                session_id,
                workflow_run_id,
                definition_id: checked.definition_id,
                workflow_version_id,
                mode,
                started_by,
                parent_step,
                folder_run_id,
                chat_mount_id: prepared.chat_mount_id,
                trigger: checked.trigger_node.clone(),
                chain: chain.clone(),
                provider: checked.provider.clone(),
                sandbox_background_browser: checked.sandbox_background_browser,
                node_run,
                retried_workflow_run_id: retried_run_id,
                retried_mode,
                pin_data,
                pin_data_ref,
                reused_steps: replayed
                    .as_ref()
                    .map_or_default(StartedNodeRun::started_reused_steps),
                input_ref: trigger_input.clone(),
            }),
        )?;
        // The checkout's lock spans the one write of the run's context, as the agent run's does.
        let checkout_hold = match &prepared.binding {
            Some(binding) => Some(
                self.binder
                    .hold_checkout(binding)
                    .await
                    .map_err(WorkflowRunStartError::Binding)?,
            ),
            None => None,
        };
        // The run's records of what its start stored go last, so the creation's statements keep
        // their indexes.
        let mut transactional_prelude =
            workflow_run_creation_statements(&creation, chain_ask_after);
        transactional_prelude.push(stored.forget_statement());
        let child_guards = caller.as_ref().map(|call| {
            let first = transactional_prelude.len();
            transactional_prelude.push(current_version_guard(
                checked.definition_id,
                workflow_version_id,
            ));
            transactional_prelude.push(call.guard(workflow_run_id));
            first..transactional_prelude.len()
        });
        if let Some(receipt) = receipt {
            transactional_prelude.push(receipt.statement(workflow_run_id, session_id));
        }
        transactional_prelude.extend(checked.activation.transactional_prelude);
        let mut linkage = SessionEventLinkage {
            preceding_events: checked.activation.preceding_events,
            cancel_before_queue: prepared.cancel_before_queue.clone(),
            occurred_at: Some(prepared.started_at.clone()),
            transactional_prelude,
            ..SessionEventLinkage::default()
        };
        if let Some(fire) = checked.fire {
            linkage.transactional_prelude.extend(fire.statements);
            linkage.preceding_events.push(fire.event);
        }
        linkage.preceding_events.extend(stored.take_publications());
        // A joining run's count on its chain's first run is that first run's session's event, so
        // a rebuild of that session counts it; it shares the run's write and its instant.
        let joined = match (&chain, scope_reads.chain_root_session) {
            (
                WorkflowRunChainPlace::Joins {
                    chain_root_run_id, ..
                },
                Some(root_session_id),
            ) => Some(
                SessionEventDraft::of_session(
                    root_session_id,
                    &SessionEvent::WorkflowChainRunJoined(WorkflowChainRunJoinedPayload {
                        session_id: root_session_id,
                        chain_root_run_id: *chain_root_run_id,
                        workflow_run_id,
                    }),
                )?
                .with_occurred_at(prepared.started_at.clone()),
            ),
            _ => None,
        };
        let appended = match joined {
            // The run's own write comes first, so its statements keep their indexes.
            Some(joined) if scope_reads.chain_root_session != Some(session_id) => self
                .appender
                .append_together(vec![
                    (draft, linkage),
                    (joined, SessionEventLinkage::default()),
                ])
                .await
                .map(|receipts| {
                    receipts
                        .into_iter()
                        .next()
                        .expect("the run's write answers a receipt for each draft")
                }),
            Some(joined) => {
                linkage.preceding_events.push(joined);
                self.appender.append(draft, linkage).await
            }
            None => self.appender.append(draft, linkage).await,
        };
        drop(checkout_hold);
        let context_index = execution_context_statement_index(&chain);
        match (appended, chain) {
            (Ok(receipt), _) => {
                if prepared.binding.is_some() {
                    self.binder.note_context_changed(session_id);
                }
                let node_params = checked
                    .nodes
                    .iter()
                    .map(|(node_id, node)| (node_id.clone(), node.params.clone()))
                    .collect();
                let scope = RunScope {
                    session_id,
                    run_id: workflow_run_id,
                    workflow_id: checked.definition_id,
                    workflow_version_id,
                    workflow_name: checked.workflow_name,
                    mode,
                    retried_mode,
                    trigger: checked.trigger_node,
                    tools: Arc::clone(&checked.graph.tools),
                    nodes: checked.nodes,
                    node_params: Arc::new(node_params),
                    pins: checked.pins,
                    run_started_at: prepared
                        .started_at
                        .timestamp()
                        .expect("a minted instant reads as a timestamp"),
                    time_zone: TimeZone::system(),
                    environment_rows: Arc::from(scope_reads.environment_rows),
                    kept_values: Arc::from(scope_reads.kept_values),
                    project: if let Some(call) = caller {
                        call.project
                    } else {
                        project_id.or(scope_reads.project)
                    },
                    working_folder: prepared.folder.path().to_path_buf(),
                    place: checked
                        .project_root
                        .map_or(checked.session.place, |root| root.place),
                    guest_folder: matches!(&prepared.folder, RunFolder::Own(_)).then(|| {
                        crate::wsl::GuestRunFolder::new(
                            self.data_folder.clone(),
                            checked.definition_id,
                            workflow_run_id,
                        )
                    }),
                    is_bound: prepared.binding.is_some(),
                    provider: checked.provider,
                    page: self.browser.page(
                        session_id,
                        workflow_run_id,
                        checked.sandbox_background_browser,
                    ),
                    redaction: Arc::new(RunRedaction::new(&[])),
                    cancel: CancellationToken::new(),
                };
                Ok(WorkflowStartOutcome::Started(StartedRun {
                    scope: Arc::new(scope),
                    graph: checked.graph,
                    trigger: trigger_input
                        .zip(checked.start_items)
                        .map(|(input_ref, items)| StartedTrigger { input_ref, items }),
                    node_run: replayed,
                    started_sequence: receipt.sequence,
                    under_way: self.runs_under_way.hold(workflow_run_id),
                }))
            }
            (
                Err(error),
                WorkflowRunChainPlace::Joins {
                    chain_root_run_id, ..
                },
            ) if error.refused_statement_index() == Some(CHAIN_COUNT_STATEMENT_INDEX) => {
                Ok(WorkflowStartOutcome::HeldOnChain { chain_root_run_id })
            }
            (
                Err(error),
                WorkflowRunChainPlace::Joins {
                    chain_root_run_id, ..
                },
            ) if error.refused_statement_index() == Some(CHAIN_ROOT_CHECK_STATEMENT_INDEX) => {
                Err(WorkflowRunStartError::ChainRootMissing { chain_root_run_id })
            }
            (Err(error), _)
                if child_guards.as_ref().is_some_and(|range| {
                    error
                        .refused_statement_index()
                        .is_some_and(|index| range.contains(&index))
                }) =>
            {
                Err(check::placement_changed().into())
            }
            (Err(error), _) => match &prepared.binding {
                Some(binding) if error.refused_statement_index() == Some(context_index) => Err(
                    WorkflowRunStartError::Binding(context_write_refusal(binding, error)),
                ),
                Some(_) | None => Err(WorkflowRunStartError::append(error, agent)),
            },
        }
    }
}

impl fmt::Debug for StartedRun {
    /// The run and the folder it works in; the rest of its scope is left out.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartedRun")
            .field("workflow_run_id", &self.scope.run_id)
            .field("working_folder", &self.scope.working_folder)
            .field(
                "trigger_input",
                &self.trigger.as_ref().map(|trigger| &trigger.input_ref),
            )
            .field("started_sequence", &self.started_sequence)
            .finish_non_exhaustive()
    }
}

// The project `session_id` works in; `None` for a chat or a session not bound to a project yet.
fn read_session_project(
    connection: &Connection,
    session_id: &SessionId,
) -> rusqlite::Result<Option<ProjectId>> {
    connection
        .prepare_cached(SESSION_PROJECT_SQL.as_str())?
        .query_row([session_id.text().as_str()], |row| {
            optional_text_column(row, 0, |text| ProjectId::new(&text))
        })
}

#[cfg(test)]
mod tests;
