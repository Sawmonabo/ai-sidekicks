//! The workflow engine: the ports through which it reaches the services above this crate, which the
//! program implements and hands it, a run's start, a person's Cancel and Resume, the tick that
//! walks, admits, dispatches and commits a run's steps, the waits of steps waiting on a person, a
//! chain's question and its Keep going, the deadline clock over its waits, the results a finished
//! run posts, a partial run's plan, the reservations of the payloads a run stores ahead of the
//! write that names them, the runs under way, which the restart's leftover sweep leaves alone, and
//! the record of its own decisions.

mod authoring;
pub use authoring::DefaultProvider;
pub(crate) mod chain;
pub(crate) mod children;
mod commands;
mod preview;
pub(crate) use commands::RunReceipt;
pub use commands::{SessionForWorkflow, WorkflowPlacement, WorkflowSession};
pub(crate) mod controls;
pub(crate) mod deadlines;
pub(crate) mod event_record;
pub mod files;
pub(crate) mod partial_run;
pub(crate) mod payload_reservations;
pub mod ports;
mod release;
pub(crate) mod results;
mod snapshots;
pub(crate) mod start;
pub(crate) mod tick;
pub(crate) mod under_way;
pub mod waits;

use std::sync::Arc;

use crate::runs::gate_resolution::{ApprovalCardAnswer, WorkflowGateAnswer};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::kind::WorkflowKindListResponse;
use sidekicks_contracts::workflow::run::control::{
    WorkflowRunCancelRequest, WorkflowRunCancelResponse, WorkflowRunResumeRequest,
    WorkflowRunResumeResponse, WorkflowRunResumeStatus, WorkflowRunStartResponse,
    WorkflowRunStartStatus,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_policy::authorizer::Authorizer;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::log_service::EventLogService;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;
use sidekicks_store::machine::registry::MachineRegistry;
use sidekicks_workspace::run_setup_gates::execution_root::context::SessionRunBinder;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::controls::{WorkflowRunControlError, WorkflowRunControls};
use self::deadlines::{ENGINE_DEADLINE_STATEMENT_CAPACITY, EngineDeadlines};
use self::event_record::EngineRecorder;
use self::ports::{
    ApprovalCardRaiser, EnginePorts, PersonWaitQuestions, PortError, RunSnapshotPoints,
    WorkflowRunLimits,
};
use self::start::reload::RunReloader;
use self::start::{
    WORKFLOW_RUN_START_STATEMENT_CAPACITY, WorkflowRunStarter, WorkflowRunStarterDependencies,
    WorkflowStartOutcome,
};
use self::tick::dispatch::StepDispatch;
use self::tick::turns::{
    ENGINE_TICK_STATEMENT_CAPACITY, EngineTick, EngineTickDependencies, EngineTickInput,
    TURN_REPORT_LIMIT,
};
use self::under_way::RunsUnderWay;
use self::waits::PersonWaitPorts;
use self::waits::answers::EngineAnswers;
use crate::definitions::kept_values::WorkflowKeptValueStore;
use crate::expressions::evaluator::ExpressionEvaluator;
use crate::kinds::NodeKindTable;
use crate::secrets::resolution::STEP_SECRET_STATEMENT_CAPACITY;
use crate::secrets::store::WorkflowSecretStore;

/// The engine's pooled reads, including six for recovery, three for cancellation, the runs of a
/// chain, a suspended form, parent calls, process writes and chain decisions. The run progress
/// query belongs to the deletion service.
pub const WORKFLOW_ENGINE_STATEMENT_CAPACITY: usize = WORKFLOW_RUN_START_STATEMENT_CAPACITY
    + ENGINE_TICK_STATEMENT_CAPACITY
    + crate::triggers::TRIGGER_STATEMENT_CAPACITY
    + ENGINE_DEADLINE_STATEMENT_CAPACITY
    + STEP_SECRET_STATEMENT_CAPACITY
    + 6
    + 3
    + 1
    + 1
    + 9;

/// Services shared by starts, recovery and the turns of every live workflow run.
pub struct WorkflowEngineServices {
    /// Resolves the workflow's browser setting once at start and binds its page on demand.
    pub browser: Arc<dyn ports::browser::WorkflowBrowser>,
    /// Whether a callback name appears in the machine's app tool picker.
    pub offers_callback: Box<dyn Fn(&str) -> bool + Send + Sync>,
    /// The daemon's Git executable and repository checks.
    pub git: sidekicks_workspace::git::process::GitRunner,
    /// The daemon's shared limit on reading workflow commands.
    pub shell_lines: Arc<sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound>,
    /// The daemon's read pool.
    pub pool: Arc<DatabaseReadPool>,
    /// The writer that keeps the runs and their events together.
    pub writer: Arc<DatabaseWriter>,
    /// The session event log.
    pub event_log: Arc<EventLogService>,
    /// The machines where a workflow can start.
    pub machines: Arc<MachineRegistry>,
    /// The rules for a triggered start.
    pub authorizer: Arc<Authorizer>,
    /// The execution context a run holds through its ending point.
    pub binder: Arc<dyn SessionRunBinder>,
    /// The root of the runs' own folders.
    pub data_folder: RemovalRoot,
    /// The scheduler that wakes steps and enforces run limits.
    pub scheduler: Arc<Scheduler>,
    /// The current run and chain limits.
    pub run_limits: Arc<dyn WorkflowRunLimits>,
    /// The daemon's dispatch services.
    pub ports: EnginePorts,
    /// The Code steps’ package store.
    pub packages: Arc<crate::packages::CodePackages>,
    /// The store that resolves a step's secrets.
    pub secrets: Arc<WorkflowSecretStore>,
    /// The shared client for a step's HTTP requests.
    pub http: reqwest::Client,
    /// The cards a step or a chain can raise.
    pub cards: Arc<dyn ApprovalCardRaiser>,
    /// The questions a step can ask.
    pub questions: Arc<dyn PersonWaitQuestions>,
    /// The run's review points and the working tree of each canceled wave.
    pub snapshot_points: Arc<dyn RunSnapshotPoints>,
}

/// The running engine, with a single ordered inbox for starts, recovery, answers and controls.
pub struct WorkflowEngine {
    /// Holds new starts without blocking any existing run's progress.
    pub(crate) starts: Arc<start::hold::StartQueue>,
    file_writes: files::WorkflowFileWrites,
    /// The one store for tool and socket edits.
    pub(crate) definitions: Arc<crate::definitions::store::WorkflowDefinitionStore>,
    /// Shared admission for all run origins.
    pub(crate) starter: Arc<WorkflowRunStarter>,
    /// Posts the result of an explicitly selected run.
    pub(crate) poster: results::WorkflowResultsPoster,
    controls: WorkflowRunControls,
    /// The running service’s stores and payloads.
    pub(crate) reloader: RunReloader,
    inbox: mpsc::Sender<EngineTickInput>,
    /// The package store shared by Code and cache maintenance.
    pub packages: Arc<crate::packages::CodePackages>,
    /// The answers to the engine's questions and approval cards.
    pub answers: EngineAnswers,
}

impl WorkflowEngine {
    /// Starts the loop and returns the task to join after signaling `stop`. Fails when a kind is
    /// invalid or the evaluator thread cannot start.
    pub fn launch(
        services: WorkflowEngineServices,
        stop: CancellationToken,
    ) -> Result<(Self, JoinHandle<()>), PortError> {
        let WorkflowEngineServices {
            browser,
            offers_callback,
            git,
            shell_lines,
            pool,
            writer,
            event_log,
            machines,
            authorizer,
            binder,
            data_folder,
            scheduler,
            run_limits,
            ports,
            packages,
            secrets,
            http,
            cards,
            questions,
            snapshot_points,
        } = services;
        ports.file_writes.bind(&writer);
        let (inbox, received) = mpsc::channel(TURN_REPORT_LIMIT);
        let starts = Arc::new(start::hold::StartQueue::new(stop.clone()));
        let children = Arc::new(children::ChildWorkflows::new(
            Arc::clone(&starts),
            Arc::clone(&pool),
            Arc::clone(&event_log),
            inbox.downgrade(),
        ));
        let kinds = Arc::new(NodeKindTable::builtins(
            git,
            Arc::clone(&packages),
            Arc::clone(&pool),
            Arc::clone(&children),
        )?);
        let recorder = Arc::new(EngineRecorder::new(Arc::clone(&ports.records)));
        let definitions = Arc::new(crate::definitions::store::WorkflowDefinitionStore::new(
            Arc::clone(&pool),
            Arc::clone(&writer),
            Arc::clone(&kinds),
            offers_callback,
            shell_lines,
            Arc::clone(&ports.payloads),
            Arc::clone(&packages),
        ));
        let kept_values = Arc::new(WorkflowKeptValueStore::new(
            Arc::clone(&pool),
            Arc::clone(&writer),
            Arc::clone(&ports.payloads),
        ));
        let runs_under_way = Arc::new(RunsUnderWay::default());
        let starter = WorkflowRunStarter::new(WorkflowRunStarterDependencies {
            browser: Arc::clone(&browser),
            pool: Arc::clone(&pool),
            writer: Arc::clone(&writer),
            event_log: Arc::clone(&event_log),
            machines,
            authorizer,
            payloads: Arc::clone(&ports.payloads),
            run_limits: Arc::clone(&run_limits),
            kept_values: Arc::clone(&kept_values),
            kinds: Arc::clone(&kinds),
            binder: Arc::clone(&binder),
            data_folder: data_folder.clone(),
            recorder: Arc::clone(&recorder),
            runs_under_way: Arc::clone(&runs_under_way),
        });
        let reloader = RunReloader {
            browser,
            pool: Arc::clone(&pool),
            kinds: Arc::clone(&kinds),
            kept_values,
            data_folder,
            binder: Arc::clone(&binder),
            payloads: Arc::clone(&ports.payloads),
            writer: Arc::clone(&writer),
            recorder: Arc::clone(&recorder),
            runs_under_way: Arc::clone(&runs_under_way),
        };
        let starter = Arc::new(starter);
        children.bind(&starter);
        let (reports, received_reports) = mpsc::channel(TURN_REPORT_LIMIT);
        let release = release::RunRelease {
            binder,
            packages: Arc::clone(&packages),
        };
        let controls = WorkflowRunControls {
            inbox: inbox.clone(),
            pool: Arc::clone(&pool),
            appender: SessionEventAppender::new(
                Arc::clone(&event_log),
                SESSION_EVENT_VERSION.clone(),
            ),
            release: release.clone(),
            cards: Arc::clone(&cards),
            recorder: Arc::clone(&recorder),
            snapshots: Arc::clone(&snapshot_points),
            artifacts: Arc::clone(&ports.payloads),
        };
        let deadlines =
            EngineDeadlines::new(scheduler, Arc::clone(&pool), reports.clone(), run_limits);
        let dispatch = StepDispatch::new(
            ports.clone(),
            ExpressionEvaluator::start()?,
            Arc::clone(&pool),
            secrets,
            http,
            Arc::clone(&kinds),
            reports,
            Arc::clone(&recorder),
        );
        let poster = results::WorkflowResultsPoster::new(
            Arc::clone(&event_log),
            Arc::clone(&pool),
            Arc::clone(&ports.payloads),
        );
        let tick = EngineTick::new(EngineTickDependencies {
            dispatch,
            event_log,
            pool,
            kinds,
            recorder,
            payloads: ports.payloads,
            writer,
            runs_under_way,
            admission: ports.admission,
            reports: received_reports,
            inbox: received,
            person_waits: PersonWaitPorts { cards, questions },
            deadlines,
            snapshot_points,
            release,
        });
        let answers = EngineAnswers::new(inbox.clone());
        Ok((
            Self {
                starts,
                definitions,
                file_writes: ports.file_writes,
                starter,
                poster,
                controls,
                reloader,
                inbox,
                answers,
                packages,
            },
            tokio::spawn(tick.run(stop)),
        ))
    }

    /// Lists the kinds this running engine can execute.
    pub fn kinds(&self) -> WorkflowKindListResponse {
        WorkflowKindListResponse {
            kinds: self.reloader.kinds.specs(),
        }
    }

    /// Recovers the sessions with unfinished work after the queue has resumed their agent runs.
    pub async fn recover(&self, writable: impl Fn(&SessionId) -> bool) -> Result<(), PortError> {
        for session_id in self.reloader.sessions_with_work().await? {
            if writable(&session_id) {
                self.recover_session(session_id).await?;
            }
        }
        Ok(())
    }

    /// Takes a settled session's unfinished runs back, sweeping leftovers of an interrupted start.
    pub async fn recover_session(&self, session_id: SessionId) -> Result<(), PortError> {
        self.controls.finish_chain_stops(session_id).await?;
        let runs = self.reloader.reload_session(session_id).await?;
        if !runs.is_empty() {
            self.inbox
                .send(EngineTickInput::TakeBack(runs))
                .await
                .map_err(|_closed| WorkflowRunControlError::EngineGone)?;
        }
        Ok(())
    }

    /// Recalculates the caps on all live runs after the time limit changes.
    pub async fn run_limit_changed(&self) -> Result<(), PortError> {
        self.inbox
            .send(EngineTickInput::RunLimitChanged)
            .await
            .map_err(|_closed| WorkflowRunControlError::EngineGone.into())
    }

    /// Reserves a place on the tick before the write, failing if the engine has closed.
    pub(crate) async fn reserve(&self) -> Result<mpsc::Permit<'_, EngineTickInput>, HandlerError> {
        Ok(self
            .inbox
            .reserve()
            .await
            .map_err(|_closed| WorkflowRunControlError::EngineGone)?)
    }

    /// Stops the run and its children and answers once their cancellations commit.
    pub async fn cancel(
        &self,
        request: WorkflowRunCancelRequest,
        cancel: Option<&AppendCancellation>,
    ) -> Result<WorkflowRunCancelResponse, HandlerError> {
        self.controls.cancel_family(request, cancel).await
    }

    /// Stops all runs still going in a chain when a person declines its approval card.
    pub async fn decline_chain(
        &self,
        gate: WorkflowGateAnswer,
        card: ApprovalCardAnswer,
    ) -> Result<bool, HandlerError> {
        Ok(self.controls.decline_chain(gate, card).await?)
    }

    /// Resumes a parked run, reporting both versions only when a re-pin committed.
    pub async fn resume(
        &self,
        request: WorkflowRunResumeRequest,
        cancel: Option<&AppendCancellation>,
    ) -> Result<WorkflowRunResumeResponse, HandlerError> {
        let workflow_run_id = request.workflow_run_id;
        let target = request
            .version_repin
            .as_ref()
            .map(|repin| repin.target_workflow_version_id);
        let previous = self
            .controls
            .resume_family(workflow_run_id, request.version_repin, cancel)
            .await?;
        Ok(WorkflowRunResumeResponse {
            workflow_run_id,
            status: WorkflowRunResumeStatus::Running,
            repinned_from_workflow_version_id: previous,
            repinned_to_workflow_version_id: previous.and(target),
        })
    }
}

/// Submits a started run to the tick or refuses a start held on its chain.
pub(crate) fn submit(
    permit: mpsc::Permit<'_, EngineTickInput>,
    outcome: WorkflowStartOutcome,
) -> Result<WorkflowRunStartResponse, HandlerError> {
    match outcome {
        WorkflowStartOutcome::Started(run) => {
            let response = WorkflowRunStartResponse {
                workflow_run_id: run.scope.run_id,
                session_id: run.scope.session_id,
                status: WorkflowRunStartStatus::New,
            };
            permit.send(EngineTickInput::Started(run));
            Ok(response)
        }
        WorkflowStartOutcome::HeldOnChain { chain_root_run_id } => Err(DomainError::new(
            format!("The chain starting at {chain_root_run_id} needs approval to keep going."),
            RefusalCode::WorkflowRunStartDenied,
        )
        .into()),
    }
}
