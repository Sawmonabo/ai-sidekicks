//! The workflow engine over the daemon's session, approval, artifact and checkout services.

use std::error::Error;
use std::sync::{Arc, Weak};

use sidekicks_artifact::publish::workflow::WorkflowPayloads;
use sidekicks_ipc::registry::{MethodRegistryBuilder, RegistrationError};
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workflow::engine::ports::tool_call::StepToolCaller;
use sidekicks_workflow::engine::ports::{EnginePorts, PortError, step_http_client};
use sidekicks_workflow::engine::{WorkflowEngine, WorkflowEngineServices};
use sidekicks_workflow::runs::deletion::WorkflowRunDeletion;
use sidekicks_workflow::secrets::records::WorkflowSecretRecords;
use sidekicks_workflow::secrets::store::WorkflowSecretStore;
use sidekicks_workflow::triggers::{SessionHooks, TriggerServices, WorkflowTriggers};
use sidekicks_workspace::run_setup_gates::execution_root::context::SessionRunBinder;
use tokio::task::JoinHandle;

use self::gate_cards::WorkflowGateCards;
use self::launch::StepLauncher;
use self::snapshots::WorkflowRunSnapshotPoints;
use self::wait_questions::WorkflowWaitQuestions;
use crate::agent_tools::executor::{OfferedSessionTools, callback_tools};
use crate::daemon::process::method_inputs::MethodInputsStart;
use crate::daemon::process::providers::Providers;
use crate::daemon::process::session_services::SessionServices;
use crate::daemon::process::workspace_services::WorkspaceServices;
use crate::ipc::handlers::workflow::{WorkflowMethodSources, register_workflow_methods};
use crate::observability::diagnostic_buckets::recorders::workflow_engine_events_bucket;

mod authoring;
mod gate_cards;
mod launch;
mod packages;
mod snapshots;
mod wait_questions;
pub(crate) mod wsl;

/// One running engine and the tasks the daemon drains before closing the database.
pub(crate) struct WorkflowRuntime {
    /// The same engine takes starts, the restart's unfinished runs and the answers to its waits.
    pub(crate) engine: Arc<WorkflowEngine>,
    /// The same switch serves the desktop and the workflow authoring tools.
    pub(crate) triggers: WorkflowTriggers,
    trigger_task: JoinHandle<()>,
    pool: Arc<DatabaseReadPool>,
    deletion: Arc<WorkflowRunDeletion>,
    credentials: Arc<WorkflowSecretRecords>,
    removals: JoinHandle<()>,
    tick: JoinHandle<()>,
    limits: JoinHandle<()>,
}

impl WorkflowRuntime {
    /// Registers workflow controls, their cards and package maintenance on this engine.
    pub(crate) fn register(
        &self,
        builder: &mut MethodRegistryBuilder,
        providers: &Providers,
        workspace: &WorkspaceServices,
        session: &SessionServices,
    ) -> Result<(), RegistrationError> {
        authoring::register(builder, &self.engine, providers)?;
        self.credentials.register(builder)?;
        packages::register(builder, Arc::clone(&self.engine.packages))?;
        gate_cards::register(
            builder,
            Arc::clone(&session.approvals.asks),
            Arc::clone(&self.pool),
        )?;
        register_workflow_methods(
            builder,
            WorkflowMethodSources {
                tools: self.tools(providers),
                appender: Arc::clone(&session.appender),
                pool: Arc::clone(&self.pool),
                creation: Arc::clone(&workspace.creation),
                queue: Arc::clone(&session.queue),
                find_descriptor: Arc::clone(&providers.find_descriptor),
                deletion: Arc::clone(&self.deletion),
            },
        )
    }

    /// Binds the session tools to the same engine, account ordering and scheduler.
    pub(crate) fn tools(
        &self,
        sources: &Providers,
    ) -> sidekicks_workflow::agent_tools::callback::WorkflowTools {
        sidekicks_workflow::agent_tools::callback::WorkflowTools {
            engine: Arc::clone(&self.engine),
            triggers: self.triggers.clone(),
            default_provider: authoring::default_provider(sources),
        }
    }

    /// The tasks to join once the daemon signals its work to stop.
    pub(crate) fn tasks(self) -> [(&'static str, JoinHandle<()>); 4] {
        [
            ("workflow triggers", self.trigger_task),
            ("workflow credential removals", self.removals),
            ("workflow run limits", self.limits),
            ("workflow engine", self.tick),
        ]
    }
}

// The services that hold these callbacks are themselves held by the running engine.
struct WorkflowAnswers(Weak<WorkflowEngine>);

type WorkflowLaunchResult = Result<WorkflowRuntime, PortError>;
type WorkflowBinder = Arc<dyn SessionRunBinder>;
type WorkflowToolCaller = Arc<dyn StepToolCaller>;
type WorkflowSessionHooks = Arc<dyn SessionHooks>;

/// Keeps the services a workflow shares with the rest of startup until the session is built.
pub(crate) fn prepare_workflows(
    start: &MethodInputsStart<'_>,
    browser: Arc<dyn sidekicks_workflow::engine::ports::browser::WorkflowBrowser>,
) -> impl FnOnce(
    &SessionServices,
    OfferedSessionTools,
    WorkflowBinder,
    WorkflowToolCaller,
    WorkflowSessionHooks,
) -> WorkflowLaunchResult
+ use<> {
    let git = start.git.clone();
    let spawner = start.spawner.clone();
    let shell_lines = Arc::clone(&start.shell_lines);
    let packages = packages::code_packages(start);
    let pool = Arc::clone(&start.database.pool);
    let writer = Arc::clone(&start.database.writer);
    let event_log = Arc::clone(&start.database.event_log);
    let authorizer = Arc::clone(&start.authorizer);
    let followers = Arc::clone(&start.database.followers);
    let read_damaged_from_sequence = Arc::clone(&start.database.read_damaged_from_sequence);
    let scheduler = Arc::clone(&start.scheduler);
    let data_folder = start.data_folder.clone();
    let payloads = Arc::new(WorkflowPayloads::new(
        Arc::clone(&start.artifacts.publisher),
        Arc::clone(&writer),
    ));
    let deletion = Arc::new(WorkflowRunDeletion::new(
        Arc::clone(&pool),
        Arc::clone(&writer),
        Arc::clone(&event_log),
        data_folder.clone(),
        Arc::clone(&start.repo.packing),
        payloads.clone(),
    ));
    let run_limits = Arc::clone(&start.configuration);
    let stop = start.work_stop.clone();
    let secrets = Arc::new(WorkflowSecretStore::new(Arc::new(
        start
            .secret_items
            .keychain(KeychainService::WorkflowSecrets),
    )));
    let credentials = Arc::new(WorkflowSecretRecords::new(
        Arc::clone(&secrets),
        Arc::clone(&pool),
        Arc::clone(&writer),
    ));
    let processes = Arc::new(StepLauncher::new(
        Arc::clone(&start.providers.registry),
        Arc::clone(&start.settings),
        start.spawner.clone(),
        Arc::clone(&start.orphan_guard) as _,
        Arc::clone(&start.shell_lines),
        start.base_environment.clone(),
    ));
    let snapshot_points = Arc::new(WorkflowRunSnapshotPoints {
        captures: Arc::clone(&start.repo.command_captures),
        packing: Arc::clone(&start.repo.packing),
        reads: Arc::clone(&pool),
        snapshots: Arc::clone(&start.repo.snapshots),
        data_folder: data_folder.clone(),
    });
    move |session, offered, binder, tool_calls, session_hooks| {
        let ports = EnginePorts {
            file_writes: session.edit_checkpoints.file_writes.clone(),
            process_captures: snapshot_points.clone(),
            tool_calls,
            admission: session.queue.memory_gate(),
            agent_steps: session.queue.clone(),
            processes,
            payloads,
            step_actions: session.approvals.callbacks.clone(),
            records: Arc::new(workflow_engine_events_bucket(&data_folder)),
        };
        let cards = Arc::new(WorkflowGateCards {
            approvals: Arc::clone(&session.approvals.service),
        });
        let questions = Arc::new(WorkflowWaitQuestions {
            questions: Arc::clone(&session.questions),
        });
        let mut configuration = run_limits.follow();
        let services = WorkflowEngineServices {
            browser,
            offers_callback: Box::new(move |name| {
                let offer = offered
                    .get()
                    .expect("the tool server is registered before the first workflow save");
                callback_tools(offer.tools).any(|(listed, _)| listed == name)
            }),
            git,
            shell_lines,
            pool: Arc::clone(&pool),
            writer: Arc::clone(&writer),
            event_log,
            machines: Arc::clone(&session.approvals.machines),
            authorizer: Arc::clone(&authorizer),
            binder,
            data_folder,
            scheduler: Arc::clone(&scheduler),
            run_limits,
            ports,
            packages,
            secrets,
            http: step_http_client()?,
            cards,
            questions,
            snapshot_points,
        };
        let (engine, tick) = WorkflowEngine::launch(services, stop.clone())?;
        let engine = Arc::new(engine);
        let answers = Arc::new(WorkflowAnswers(Arc::downgrade(&engine)));
        session
            .approvals
            .service
            .waits()
            .register(Arc::clone(&answers) as _)?;
        session.questions.waits().register(answers)?;
        let (triggers, trigger_task) = WorkflowTriggers::launch(
            TriggerServices {
                read_damaged_from_sequence,
                spawner,
                session_hooks,
                engine: Arc::clone(&engine),
                pool: Arc::clone(&pool),
                writer,
                authorizer,
                scheduler,
                followers,
                machines: Arc::clone(&session.approvals.machines),
                appender: Arc::clone(&session.appender),
            },
            configuration.clone(),
            |config| {
                (
                    config.workflow_listener_port,
                    config.workflow_listener_revision,
                )
            },
            stop.clone(),
        );
        let limits = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move {
                let mut limit = configuration.borrow_and_update().run_time_limit_minutes;
                loop {
                    tokio::select! {
                        () = stop.cancelled() => break,
                        changed = configuration.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            let next = configuration.borrow_and_update().run_time_limit_minutes;
                            if next != limit {
                                if let Err(error) = engine.run_limit_changed().await {
                                    if !stop.is_cancelled() {
                                        tracing::error!(
                                            error = error.as_ref() as &(dyn Error + 'static),
                                            "workflow run limits could not be updated"
                                        );
                                    }
                                    break;
                                }
                                limit = next;
                            }
                        }
                    }
                }
            })
        };
        let removals = {
            let credentials = Arc::clone(&credentials);
            tokio::spawn(async move {
                if let Err(error) = credentials.finish_removals().await {
                    tracing::error!(
                        error = &error as &(dyn Error + 'static),
                        "could not finish removing workflow credentials"
                    );
                }
            })
        };
        Ok(WorkflowRuntime {
            engine,
            triggers,
            trigger_task,
            pool,
            deletion,
            credentials,
            removals,
            tick,
            limits,
        })
    }
}
