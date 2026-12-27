//! The session directory's answers to the providers as the daemon's start builds them: the project
//! records its reads share, the port that resolves each provider process's spawn context and
//! records each relaunch, and the queue's composer of a session's opening, the session tools its
//! spawn offers among it, as its provider's listing filters them, with each binding's function
//! legs.

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_agent::tools::group::{AgentTool, AgentToolGroup};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::ProviderCommandBinding;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_mcp::binding::resolver::McpAttributionTable;
use sidekicks_mcp::binding::session_tool_servers::McpSessionToolServers;
use sidekicks_mcp::status::McpServerStatusTracker;
use sidekicks_provider::driver::ports::{DriverPorts, SessionRelaunchListener};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_pack::NativeAgentRead;
use sidekicks_provider::driver::{
    ProviderDescriptorLookup, SessionSpawnContext, SessionSpawnContextResolver,
};
use sidekicks_provider::git_folder::sweep::GitFolderSweep;
use sidekicks_queue::provider_session::resumed_runs::{ResumedRuns, ResumedRunsIngress};
use sidekicks_queue::provider_session::{
    GitFolderReadError, ProviderSessionGitFolderReader, ProviderSessionOpeningComposer,
};
use sidekicks_session::directory::provider_port::{
    SessionDirectoryProviderPort, SessionDirectoryProviderPortDeps, SessionGitFolder,
};
use sidekicks_session::directory::run_activity::ProjectSessionActivityReader;
use sidekicks_session::plan_holds::PlanHolds;
use sidekicks_session::run::binding_cursors::RunBindingCursors;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::project::folder_health::ProjectFolderHealth;
use sidekicks_workspace::project::records::ProjectRecords;

use crate::agent_tools::executor::OfferedSessionTools;

/// What the session directory's port is built from.
pub(crate) struct ProviderPortStart<'start> {
    /// Prepares the local account folder for a distribution session.
    pub(crate) homes: sidekicks_provider::wsl::DistributionHomes,
    /// Drivers resolving a record read when they start their own relaunch.
    pub(crate) registry: std::sync::Weak<ProviderRegistry>,
    /// The daemon's one read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// Where each damaged session's log stops being readable.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// Each run's binding cursors, which a relaunch opens and records through.
    pub(crate) binding_cursors: Arc<RunBindingCursors>,
    /// The daemon's git.
    pub(crate) git: GitRunner,
    /// The machine's settings file.
    pub(crate) settings: Arc<dyn MachineSettingsReader>,
    /// The plan store's holds, the same the session list and the run engine read.
    pub(crate) plan_holds: &'start dyn PlanHolds,
    /// The ports the drivers read, on which the port registers.
    pub(crate) ports: &'start DriverPorts,
    /// The keeper of every MCP binding's status, on which each process's leg is opened.
    pub(crate) mcp_status: Arc<McpServerStatusTracker>,
    /// Which binding each server name a session reports resolves to at its root.
    pub(crate) mcp_attribution: Arc<McpAttributionTable>,
    /// The set of tool servers each opening sends.
    pub(crate) mcp_tool_servers: Arc<McpSessionToolServers>,
    /// Finds the descriptor of a registered provider by its id, which says whether its driver
    /// takes a set of tool servers.
    pub(crate) find_descriptor: ProviderDescriptorLookup,
    /// The mounts' health re-probe, which the project records read each project's folder from.
    pub(crate) folder_health: Arc<dyn ProjectFolderHealth>,
    /// The sweep of the git folders, which each resolved spawn context records its session in.
    pub(crate) git_folder_sweep: Arc<GitFolderSweep>,
}

// The session directory's spawn-context resolver, recording each session's git folder in the
// sweep before its process starts.
struct SweptSpawnContexts {
    port: Arc<SessionDirectoryProviderPort>,
    git_folder_sweep: Arc<GitFolderSweep>,
}

/// The session directory's answers to the providers, and the project records they read.
pub(crate) struct ProviderPort {
    /// The queue and driver relaunch listener use the same finalize.
    pub(crate) resumed_runs: Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>>,
    /// The project records, shared by the project service, the projects list and the port.
    pub(crate) project_records: Arc<ProjectRecords>,
    /// Composes a session's opening from its lead, for the queue.
    pub(crate) compose_opening: ProviderSessionOpeningComposer,
    /// Reads a session's git folder, for the queue's level moves and run gates.
    pub(crate) read_git_folder: ProviderSessionGitFolderReader,
    /// The session tools every spawn offers, which the tool server's registration fixes before
    /// the first spawn.
    pub(crate) offered_session_tools: OfferedSessionTools,
}

/// Builds the project records and the session directory's port over `start`, and registers the
/// port as the drivers' spawn-context resolver and relaunch listener. Fails when either is
/// registered already, which only a second call does.
pub(crate) fn build_provider_port(
    start: ProviderPortStart<'_>,
) -> Result<ProviderPort, PortRegistrationError> {
    let ProviderPortStart {
        homes,
        registry,
        reads,
        read_damaged_from_sequence,
        binding_cursors,
        git,
        settings,
        plan_holds,
        ports,
        mcp_status,
        mcp_attribution,
        mcp_tool_servers,
        find_descriptor,
        folder_health,
        git_folder_sweep,
    } = start;
    let resume_registry = registry.clone();
    let resumed_runs: Arc<PortRegistration<Arc<dyn ResumedRunsIngress>>> =
        Arc::new(PortRegistration::new("resumed runs"));
    let ingress = Arc::downgrade(&resumed_runs);
    let offered_session_tools = OfferedSessionTools::default();
    let project_records = Arc::new(ProjectRecords::new(
        Arc::clone(&reads),
        Arc::new(ProjectSessionActivityReader::new(plan_holds)),
        folder_health,
    ));
    let port = Arc::new(SessionDirectoryProviderPort::new(
        SessionDirectoryProviderPortDeps {
            homes,
            resumed_runs: Arc::new(move |binding, provider, runs| {
                let registry = resume_registry.upgrade();
                let ingress = ingress.upgrade();
                async move {
                    let driver = registry
                        .ok_or("the provider registry has stopped")?
                        .lookup(&provider)?;
                    let ingress = ingress.ok_or("the resumed runs ingress has stopped")?;
                    ingress
                        .require_port()?
                        .take_resumed_runs(
                            driver,
                            ResumedRuns {
                                session_id: binding.session_id,
                                runs,
                                binding_id: Some(binding.binding_id),
                            },
                        )
                        .await
                }
                .boxed()
            }),
            pool: Arc::clone(&reads),
            read_damaged_from_sequence,
            binding_cursors,
            git,
            settings,
            project_records: Arc::clone(&project_records),
            provider_accounts: Arc::clone(&ports.provider_accounts),
            mcp_status,
            mcp_attribution,
            mcp_tool_servers,
            find_descriptor,
            callback_tools: {
                let offered = Arc::clone(&offered_session_tools);
                Arc::new(move |descriptor| {
                    let offered = offered
                        .get()
                        .expect("the tool server is registered before the first spawn");
                    // The filter the listing applies, so a spawn offers what its server lists.
                    AgentToolGroup::session(offered.tools, descriptor)
                        .tools
                        .iter()
                        .map(AgentTool::callback_tool)
                        .chain(descriptor.into_iter().flat_map(|driver| {
                            crate::agent_tools::browser::offered_browser_tools(
                                driver.agent_tool_changes,
                            )
                        }))
                        .collect()
                })
            },
        },
    ));
    ports.spawn_contexts.register(Arc::new(SweptSpawnContexts {
        port: Arc::clone(&port),
        git_folder_sweep,
    }) as Arc<dyn SessionSpawnContextResolver>)?;
    ports
        .session_relaunched
        .register(Arc::clone(&port) as Arc<dyn SessionRelaunchListener>)?;
    Ok(ProviderPort {
        resumed_runs,
        project_records,
        compose_opening: compose_opening(Arc::clone(&port), reads, registry),
        read_git_folder: read_git_folder(port),
        offered_session_tools,
    })
}

impl SweptSpawnContexts {
    async fn record_start(&self, session_id: SessionId, context: &SessionSpawnContext) {
        let Some(common) = context.git_common_folder.as_deref() else {
            return;
        };
        let place = context.guest.as_deref().map(|guest| &guest.place);
        let common = sidekicks_platforms::wsl::host_path(place, common);
        let working = sidekicks_platforms::wsl::host_path(place, &context.working_directory);
        if let Err(error) = self
            .git_folder_sweep
            .record_session_start(session_id, &working, &common)
            .await
        {
            tracing::warn!(
                %session_id,
                error = &error as &(dyn Error + 'static),
                "a git folder's start record was not taken, so nothing a sandbox leaves in it \
                 is removed"
            );
        }
    }
}

impl SessionSpawnContextResolver for SweptSpawnContexts {
    /// The session directory's context, its session recorded in the sweep of its repository's git
    /// folder first. A record that could not be taken is logged and the spawn goes on, since that
    /// folder's sweep then removes nothing. Fails as the directory's resolve fails.
    fn resolve_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn Error + Send + Sync>>> {
        async move {
            let context = self
                .port
                .resolve_spawn_context(session_id, provider_account_id)
                .await?;
            self.record_start(session_id, &context).await;
            Ok(context)
        }
        .boxed()
    }

    fn resolve_agent_spawn_context(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        working_folder: PathBuf,
        git_common_folder: Option<PathBuf>,
        workspace: Option<std::sync::Arc<sidekicks_provider::driver::agent_run::AgentWorkspace>>,
    ) -> BoxFuture<'_, Result<SessionSpawnContext, Box<dyn Error + Send + Sync>>> {
        async move {
            let context = self
                .port
                .resolve_agent_spawn_context(
                    session_id,
                    provider_account_id,
                    working_folder,
                    git_common_folder,
                    workspace,
                )
                .await?;
            self.record_start(session_id, &context).await;
            Ok(context)
        }
        .boxed()
    }

    /// The session directory's run folder.
    fn resolve_run_folder(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<Option<PathBuf>, Box<dyn Error + Send + Sync>>> {
        self.port.resolve_run_folder(session_id)
    }

    fn resolve_review_base(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> BoxFuture<'_, Result<GitObjectId, Box<dyn Error + Send + Sync>>> {
        self.port.resolve_review_base(session_id, run_id)
    }
}

// A session's opening as `port` composes it, each binding's function legs among it.
fn compose_opening(
    port: Arc<SessionDirectoryProviderPort>,
    reads: Arc<DatabaseReadPool>,
    providers: std::sync::Weak<ProviderRegistry>,
) -> ProviderSessionOpeningComposer {
    Arc::new(move |session_id, lead, provider_account_id, tool_servers| {
        let port = Arc::clone(&port);
        let reads = Arc::clone(&reads);
        let providers = providers.upgrade();
        async move {
            let mut opening = port
                .compose_opening(session_id, lead, provider_account_id, tool_servers)
                .await?;
            let providers = providers.ok_or("the provider registry has stopped")?;
            if let Some(sidekicks_provider::driver::session_control::SubagentPolicy::Enabled {
                definitions,
                ..
            }) = &mut opening.create_params.subagent_policy
            {
                if opening.create_params.callback_tools.iter().flatten().any(|tool| tool.name == sidekicks_provider::driver::native_helpers::AGENT_RUN) {
                    opening.create_params.agent_pack = providers
                        .session_packs
                        .require_port()?
                        .agents(session_id, opening.provider.clone())
                        .await?;
                }
                *definitions =
                    sidekicks_session::directory::provider_port::agents::read_spawn_subagent_definitions(
                        &reads,
                        &providers,
                        session_id,
                        ProviderCommandBinding {
                            provider_name: opening.provider.clone(),
                            provider_account_id: opening.create_params.provider_account_id.clone(),
                        },
                        NativeAgentRead::Launch { auto_memory: false },
                    )
                    .await?;
            }
            Ok(opening)
        }
        .boxed()
    })
}

// A plain mount has no extra writable root. An unavailable folder still refuses the move.
fn read_git_folder(port: Arc<SessionDirectoryProviderPort>) -> ProviderSessionGitFolderReader {
    Arc::new(move |session_id| {
        let port = Arc::clone(&port);
        async move {
            match port.read_git_folder(session_id).await {
                Ok(SessionGitFolder::Available(git_folder)) => Ok(Some(git_folder)),
                Ok(SessionGitFolder::Plain) => Ok(None),
                Ok(SessionGitFolder::Unavailable(why)) => {
                    Err(GitFolderReadError::Unavailable(Box::new(why)))
                }
                Err(failure) => Err(GitFolderReadError::Failed(Box::new(failure))),
            }
        }
        .boxed()
    })
}
