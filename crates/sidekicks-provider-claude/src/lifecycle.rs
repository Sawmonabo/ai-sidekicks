//! The Claude Code driver as the daemon holds it: the handles it stores when it is built, and the
//! pieces its sessions share, composed once the run engine and the other handles the daemon builds
//! after the drivers are registered, on the first call that needs a session.

use std::sync::{Arc, Mutex, OnceLock, Weak};

use sidekicks_contracts::provider::driver::commands::ProviderCommandListResponse;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_platforms::{PathRules, sign_in_move};
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::command::askpass::command_askpass_program_path;
use sidekicks_provider::command::channel::records::LineCapture;
use sidekicks_provider::command::wrapper::command_wrapper_program_path;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::DriverServices;
use sidekicks_provider::driver::agent_run::AgentRuns;
use sidekicks_provider::driver::attachments::AttachmentResolver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::port::session_inbox_address::SessionInboxAddresser;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_std::scheduler::Scheduler;
use sidekicks_store::data_folder::program_link_folder;
use sidekicks_workspace::git::worktree::staged_changes::StagedChangesWorktrees;
use tokio_util::task::TaskTracker;

use crate::DESCRIPTOR;
use crate::account::ClaudeAccountLegs;
use crate::account::credentials::ClaudeSignInReader;
use crate::agent_sdk::call::ClaudeAgentSdkCalls;
use crate::delivery::commands::{ClaudeCommandChannels, ClaudeCommandPrograms};
use crate::delivery::dialogs::ClaudeProviderDialogs;
use crate::delivery::requests::answers::ClaudeAnswerRules;
use crate::delivery::requests::{ClaudeInboundRequests, ClaudeInboundRequestsDependencies};
use crate::delivery::reviewer::ClaudeReviewerCapture;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::delivery::stream::dependencies::ClaudeStreamDependencies;
use crate::delivery::stream::{ClaudeDeliveryStream, ClaudeSessionStreams};
use crate::frame_routing::ClaudeFrameRouting;
use crate::goals::ClaudeGoalCommands;
use crate::goals::endings::ClaudeGoalEndings;
use crate::handshake_register::ClaudeHandshakeRegister;
use crate::hooks::callbacks::helper_calls::ClaudeMessageChecks;
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::hooks::helper_steers::ClaudeHelperSteers;
use crate::hooks::pause::ClaudeRunPauses;
use crate::inbox::address::ClaudeRegisteredPlacesAddresser;
use crate::inbox::distribution::DistributionInboxes;
use crate::inbox::listener::ClaudeSessionInboxes;
use crate::intervention::ClaudeInterventions;
use crate::mcp::connectors::organization_mark::ClaudeOrganizationMarks;
use crate::mcp::project_servers::ClaudeProjectServers;
use crate::plugin_list::ClaudePluginList;
use crate::pricing::{ClaudeOneTurnPricing, ClaudeRequestPricer};
use crate::rate_limit_windows::ClaudeUsageProbeModels;
use crate::run::controls::ClaudeRunControls;
use crate::run::prompts::ClaudeSentPrompts;
use crate::run::rewind::ClaudeConversationCuts;
use crate::run::routes::ClaudeRunRoutes;
use crate::run::self_started_turns::ClaudeSelfStartedTurns;
use crate::run::settlement::ClaudeTurnSettlement;
use crate::run::start::ClaudeRunStart;
use crate::session::account_servers::ClaudeAccountServerReads;
use crate::session::added_folders::ClaudeAddedFolderReports;
use crate::session::arrivals::task::ClaudeSessionTaskServices;
use crate::session::context_reading::ClaudeContextReadings;
use crate::session::controls::{ClaudeCommandListReader, ClaudeSessionControls};
use crate::session::establishment::ClaudeSessionEstablishment;
use crate::session::establishment::figures::ClaudeHeldFigures;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::idle_sleep::ClaudeIdleSleep;
use crate::session::ignored_settings::ClaudeIgnoredSettings;
use crate::session::inspector_reads::ClaudeInspectorReads;
use crate::session::restart::ClaudeSessionRestarts;
use crate::session::restart::ended_process::{ClaudeEndedConversation, ended_conversation_of};
use crate::session::resting_listing::ClaudeRestingListingReads;
use crate::session::slots::ClaudeSessionSlots;
use crate::session::waiting_changes::ClaudeWaitingChanges;
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::installed_build::{ClaudeInstalledBuild, ClaudeProcessStarts};
use crate::spawn::own_setup::ClaudeOwnSetup;
use crate::telemetry::ClaudeExports;

mod apart;
pub(crate) mod controls;
mod held_calls;
mod inspector;
mod runs;
pub(crate) mod sandbox;
mod sessions;
mod side_question;

/// The Claude Code driver: what it stores when built, and the session pieces it composes once.
pub(crate) struct ClaudeDriver {
    /// Every process the driver starts.
    pub(crate) starts: Arc<dyn ClaudeProcessStarts>,
    /// The launcher every process the driver starts goes through, which knows the ones running.
    pub(crate) launcher: Arc<ClaudeProcessLauncher>,
    figures: Arc<ClaudeHeldFigures>,
    /// Each account's read of its connectors and organization servers.
    pub(crate) account_servers: Arc<ClaudeAccountServerReads>,
    /// Claude Code's plugin list for the reads that ask for its verdicts: one run at a time, each
    /// read answered by a run that began after it asked.
    pub(crate) plugin_list: ClaudePluginList,
    /// One cancellable terminal plugin action per installation.
    pub(crate) terminal_plugin: crate::terminal_plugin::TerminalPlugin,
    /// The daemon's services every session's process is started from.
    pub(crate) sources: Arc<ClaudeSpawnSources>,
    /// Reads Claude Code's stored credentials, and removes an MCP sign-in's keychain item.
    pub(crate) credentials: ClaudeSignInReader,
    attachments: Arc<dyn AttachmentResolver>,
    staged_changes: StagedChangesWorktrees,
    pending_compactions: PendingCompactionRegistry,
    shell_lines: Arc<ShellLineReadingBound>,
    scheduler: Arc<Scheduler>,
    /// The model each account's latest limits read named for its weekly window over one model.
    pub(crate) usage_probe_models: Arc<ClaudeUsageProbeModels>,
    /// Each session's inbox addresses over the places the daemon's start registers.
    pub(super) inbox_addresser: Arc<ClaudeRegisteredPlacesAddresser>,
    /// Claude Code's own acts on one account's home, which the account plane runs.
    pub(crate) account_legs: Arc<ClaudeAccountLegs>,
    // One capability read at a time, since each makes and removes the same folder.
    capability_read: tokio::sync::Mutex<()>,
    /// One read of the sessions typed in a terminal at a time, so at most one list process runs.
    pub(crate) standalone_list: tokio::sync::Mutex<()>,
    /// Each session process's telemetry export, read for price, and the live pricing every
    /// request is priced through.
    pub(crate) exports: Arc<ClaudeExports>,
    /// The Agent SDK's calls, on the SDK fetched for the installed version the driver's reads
    /// report.
    pub(crate) agent_sdk: Arc<ClaudeAgentSdkCalls>,
    // The windows and notes of every session's commands, which the command channels pair each
    // line with and every compose of the session pieces shares.
    command_windows: Arc<ClaudeCommandWindows>,
    sandbox: sandbox::Sandboxes,
    /// Each session's list of the person's own tool servers and its switch of one.
    pub(crate) project_servers: Arc<ClaudeProjectServers>,
    /// Independent conversations selected by a run or its binding.
    pub(crate) agents: Arc<AgentRuns<ClaudeSessionParts>>,
    parts: Arc<OnceLock<Arc<ClaudeSessionParts>>>,
}

/// What every session shares once the daemon's run engine is registered.
pub(crate) struct ClaudeSessionParts {
    /// Brings sessions up and holds what their tasks share.
    pub(crate) establishment: Arc<ClaudeSessionEstablishment>,
    /// Relaunches, sleeps and wakes a session's process.
    pub(crate) restarts: Arc<ClaudeSessionRestarts>,
    /// Starts runs on live sessions.
    pub(crate) run_start: ClaudeRunStart,
    /// Interrupts, pauses and answers live runs.
    pub(crate) run_controls: ClaudeRunControls,
    /// Applies steers and interruptions.
    pub(crate) interventions: Arc<ClaudeInterventions>,
    cuts: Arc<ClaudeConversationCuts>,
    /// Build or Plan, side questions, reviews and the other controls on a whole session.
    pub(crate) session_controls: Arc<ClaudeSessionControls>,
    /// Reads a resting session's commands and agents.
    pub(crate) resting_listings: ClaudeRestingListingReads,
    goals: Arc<ClaudeGoalCommands>,
    reviewer: Arc<ClaudeReviewerCapture>,
}

/// The launcher every Claude Code process the driver keeps starts through, over `services`'
/// handles: the spawner, the child records, the process table, the accounts port, the telemetry
/// target port, the raw-message port and the data folder, handing `own_setup` to an account's
/// home before a process starts on it.
pub(crate) fn compose_claude_launcher(
    services: &DriverServices,
    own_setup: &Arc<ClaudeOwnSetup>,
) -> Arc<ClaudeProcessLauncher> {
    Arc::new(
        ClaudeProcessLauncher::new(
            services.spawner.clone(),
            Arc::clone(&services.child_records),
            Arc::clone(&services.processes),
            Arc::clone(&services.ports.provider_accounts),
            Arc::clone(&services.ports.telemetry_target),
            Arc::clone(&services.ports.raw_provider_messages),
            &services.data_folder,
        )
        .handing_over(Arc::clone(own_setup)),
    )
}

impl ClaudeDriver {
    /// The driver over the shared services, starting every process from the installed build the
    /// command names, whose reported versions the Agent SDK is fetched for, and handing each
    /// account folder the setup in the config folder the person's own environment names. Stores
    /// handles and does no I/O.
    pub(crate) fn new(services: &DriverServices) -> Self {
        let own_setup = Arc::new(ClaudeOwnSetup::new(
            Some(services.base_environment.clone()),
            services,
        ));
        let launcher = compose_claude_launcher(services, &own_setup);
        let agent_sdk = Arc::new(ClaudeAgentSdkCalls::new(services));
        let starts = Arc::new(ClaudeInstalledBuild::new(
            Arc::clone(&launcher),
            Arc::clone(&services.command_search),
            services.home_folder.clone(),
            Arc::clone(&agent_sdk),
        ));
        Self::with_sign_in(
            services,
            starts,
            launcher,
            ClaudeSignInReader::new(sign_in_move(), &services.spawner, &services.keychain_turn),
            agent_sdk,
            own_setup,
        )
    }

    /// The driver over the shared services, starting every process through `starts` and reading
    /// keychain items through `keychain`, a test's stand-in tool, never the system's.
    #[cfg(test)]
    pub(crate) fn with_starts(
        services: &DriverServices,
        starts: Arc<dyn ClaudeProcessStarts>,
        keychain: Option<sidekicks_platforms::SignInMove>,
    ) -> Self {
        let own_setup = Arc::new(ClaudeOwnSetup::new(None, services));
        Self::with_sign_in(
            services,
            starts,
            compose_claude_launcher(services, &own_setup),
            ClaudeSignInReader::new(keychain, &services.spawner, &services.keychain_turn),
            Arc::new(ClaudeAgentSdkCalls::new(services)),
            own_setup,
        )
    }

    // The driver over the shared services, starting every process through `starts`, reading each
    // account's claude.ai sign-in through `sign_in` and handing `own_setup` to each account folder.
    fn with_sign_in(
        services: &DriverServices,
        starts: Arc<dyn ClaudeProcessStarts>,
        launcher: Arc<ClaudeProcessLauncher>,
        sign_in: ClaudeSignInReader,
        agent_sdk: Arc<ClaudeAgentSdkCalls>,
        own_setup: Arc<ClaudeOwnSetup>,
    ) -> Self {
        let usage_probe_models: Arc<ClaudeUsageProbeModels> = Arc::default();
        let link_folder = program_link_folder(&services.data_folder);
        let command_windows = Arc::new(ClaudeCommandWindows::new(Arc::clone(
            &services.ports.command_capture,
        )));
        let sources = Arc::new(ClaudeSpawnSources {
            agent: None,
            spawner: services.spawner.clone(),
            runtime_bindings: Arc::clone(&services.runtime_bindings),
            pool: Arc::clone(&services.pool),
            execution_postures: Arc::clone(&services.execution_postures),
            base_environment: services.base_environment.clone(),
            command_search: Arc::clone(&services.command_search),
            reserved_names: Arc::clone(&services.reserved_names),
            background_work: Arc::clone(&services.background_work),
            data_folder: services.data_folder.clone(),
            provider_scratch_folder: services.provider_scratch_folder.clone(),
            home_folder: services.home_folder.clone(),
            processes: Arc::clone(&services.processes),
            command_channels: Arc::new(ClaudeCommandChannels::new(
                &services.data_folder,
                ClaudeCommandPrograms {
                    wrapper_program: command_wrapper_program_path(&link_folder),
                    askpass_program: command_askpass_program_path(&link_folder),
                },
                Arc::clone(&services.caller_processes),
                Arc::clone(&services.input_waits),
                Arc::clone(&services.ports.command_output),
                LineCapture {
                    capture: Arc::clone(&services.ports.command_capture),
                    noted_calls: Some(Arc::clone(&command_windows) as _),
                },
            )),
            ports: Arc::clone(&services.ports),
            agent_sdk: Arc::clone(&agent_sdk),
        });
        let parts = Arc::new(OnceLock::new());
        let agents = Arc::new(AgentRuns::default());
        Self {
            project_servers: Arc::new(ClaudeProjectServers::new(
                Arc::clone(&sources),
                Arc::clone(&launcher),
                Arc::clone(&parts),
                Arc::clone(&agents),
            )),
            figures: Arc::new(ClaudeHeldFigures::new(
                Arc::clone(&starts),
                PathRules::NATIVE,
            )),
            account_servers: Arc::new(ClaudeAccountServerReads::new(
                Arc::clone(&starts),
                Arc::clone(&sources),
                ClaudeOrganizationMarks::new(sign_in.clone()),
            )),
            terminal_plugin: crate::terminal_plugin::TerminalPlugin::default(),
            plugin_list: ClaudePluginList::new(Arc::clone(&sources)),
            starts,
            sources,
            credentials: sign_in,
            attachments: Arc::clone(&services.attachments),
            staged_changes: services.staged_changes.clone(),
            pending_compactions: services.pending_compactions.clone(),
            shell_lines: Arc::clone(&services.shell_lines),
            scheduler: Arc::clone(&services.scheduler),
            usage_probe_models: Arc::clone(&usage_probe_models),
            inbox_addresser: Arc::new(ClaudeRegisteredPlacesAddresser::new(
                Arc::clone(&services.ports.session_places),
                DistributionInboxes::for_host(services),
            )),
            account_legs: Arc::new(ClaudeAccountLegs::new(
                services,
                Arc::clone(&launcher),
                usage_probe_models,
                own_setup,
            )),
            launcher,
            capability_read: tokio::sync::Mutex::default(),
            standalone_list: tokio::sync::Mutex::default(),
            exports: Arc::new(ClaudeExports::new(
                Arc::clone(&services.scheduler),
                Arc::clone(&services.ports.usage),
                Arc::new(LivePricing::new(
                    DESCRIPTOR.provider_id(),
                    Arc::new(ClaudeRequestPricer),
                    &services.ports,
                )),
            )),
            agent_sdk,
            command_windows,
            sandbox: sandbox::Sandboxes::new(Arc::clone(&services.child_records)),
            agents,
            parts,
        }
    }

    /// The driver with its session pieces composed over the recording run engine.
    #[cfg(test)]
    pub(crate) fn with_engine(
        services: &DriverServices,
        starts: Arc<dyn ClaudeProcessStarts>,
        keychain: Option<sidekicks_platforms::SignInMove>,
        engine: &Arc<dyn RunHost>,
        dispatch: &Arc<dyn InboundDispatch>,
    ) -> Result<Self, DriverError> {
        let driver = Self::with_starts(services, starts, keychain);
        let parts = driver.compose(engine, dispatch, None)?;
        drop(driver.parts.set(Arc::new(parts)));
        Ok(driver)
    }

    /// The session pieces, composed on first use. Fails while the run engine, its dispatch or the
    /// queue's binding of the daemon's own turns is not registered yet.
    pub(crate) fn parts(&self) -> Result<&Arc<ClaudeSessionParts>, DriverError> {
        if let Some(parts) = self.parts.get() {
            return Ok(parts);
        }
        let ports = &self.sources.ports;
        let engine = ports.run_engine.require_port().map_err(internal)?;
        let dispatch = ports.inbound_dispatch.require_port().map_err(internal)?;
        let composed = Arc::new(self.compose(engine, dispatch, None)?);
        // Two first calls may both compose; the one set first is kept, and the other, which
        // started nothing, is dropped.
        Ok(self.parts.get_or_init(|| composed))
    }

    /// The session pieces once composed; `None` before any session call composed them, when no
    /// session is live either.
    pub(crate) fn composed_parts(&self) -> Option<&Arc<ClaudeSessionParts>> {
        self.parts.get()
    }

    /// The conversation, and the environment naming its home, that the session's next process
    /// starts from: the live process's, else the last ended one's; `None` when no process ran
    /// since the daemon started.
    pub(super) fn last_conversation(
        &self,
        session_id: SessionId,
    ) -> Option<ClaudeEndedConversation> {
        let parts = self.composed_parts()?;
        parts
            .slots()
            .live_session(session_id)
            .map(|live| ended_conversation_of(&live))
            .or_else(|| parts.restarts.ended_conversation(session_id))
    }

    // Every piece a session shares, wired over `engine` and its `dispatch`.
    fn compose(
        &self,
        engine: &Arc<dyn RunHost>,
        dispatch: &Arc<dyn InboundDispatch>,
        agent: Option<Arc<sidekicks_provider::driver::agent_run::AgentRunSettings>>,
    ) -> Result<ClaudeSessionParts, DriverError> {
        let (sources, command_windows, pending_compactions) = match agent {
            Some(agent) => {
                let ports = self.sources.ports.for_agent();
                let windows = Arc::new(ClaudeCommandWindows::new(Arc::clone(
                    &ports.command_capture,
                )));
                let sources = Arc::new(ClaudeSpawnSources {
                    agent: Some(agent),
                    processes: Arc::default(),
                    command_channels: Arc::new(self.sources.command_channels.for_agent(
                        LineCapture {
                            capture: Arc::clone(&ports.command_capture),
                            noted_calls: Some(Arc::clone(&windows) as _),
                        },
                    )),
                    ports,
                    ..(*self.sources).clone()
                });
                (sources, windows, PendingCompactionRegistry::default())
            }
            None => (
                Arc::clone(&self.sources),
                Arc::clone(&self.command_windows),
                self.pending_compactions.clone(),
            ),
        };
        let ports = &sources.ports;
        let bindings = Arc::clone(
            ports
                .daemon_turn_bindings
                .require_port()
                .map_err(internal)?,
        );
        let routes = Arc::new(ClaudeRunRoutes::default());
        let streams = Arc::new(ClaudeSessionStreams::default());
        let handshakes = Arc::new(ClaudeHandshakeRegister::new(Arc::clone(
            &ports.binding_reports,
        )));
        let resting_listings = ClaudeRestingListingReads {
            handshakes: Arc::clone(&handshakes),
            sources: Arc::clone(&sources),
            starts: Arc::clone(&self.starts),
        };
        let prompts = Arc::new(Mutex::new(ClaudeSentPrompts::default()));
        let pauses = Arc::new(Mutex::new(ClaudeRunPauses::default()));
        let helper_steers = Arc::new(Mutex::new(ClaudeHelperSteers::default()));
        let dialogs = Arc::new(ClaudeProviderDialogs::new(ClaudeStreamDialogPorts::new(
            Arc::clone(dispatch),
            Arc::clone(&routes),
            Arc::clone(&streams),
        )));
        let reviewer = Arc::new(ClaudeReviewerCapture::new(Arc::clone(
            &ports.reviewer_denials,
        )));
        let idle_sleep = Arc::new(ClaudeIdleSleep::new(Arc::clone(
            &ports.session_schedule_stores,
        )));
        let waiting_changes = Arc::new(ClaudeWaitingChanges::new(
            Arc::clone(dispatch),
            Arc::clone(&streams),
        ));
        let requests = Arc::new(ClaudeInboundRequests::new(
            ClaudeInboundRequestsDependencies {
                dispatch: Arc::clone(dispatch),
                routes: Arc::clone(&routes),
                permission_asks: Arc::clone(&ports.permission_asks),
                questions: Arc::clone(&ports.questions),
                plans: Arc::clone(&ports.plans),
                dialogs: Arc::clone(&dialogs),
                reviewer: Arc::clone(&reviewer),
                answer_rules: ClaudeAnswerRules {
                    spawner: sources.spawner.clone(),
                    session_rules: Arc::clone(&ports.session_rules),
                    repositories: Arc::clone(&ports.repositories),
                    home_folder: sources.home_folder.clone(),
                    path_rules: PathRules::NATIVE,
                    waiting_changes: Arc::clone(&waiting_changes),
                },
                command_windows: Arc::clone(&command_windows),
                idle_sleep: Arc::clone(&idle_sleep),
            },
        ));
        let message_taken = Arc::clone(&ports.message_taken);
        let inspector_reads = Arc::new(ClaudeInspectorReads::default());
        let context_readings = Arc::new(ClaudeContextReadings::new(
            Arc::clone(&ports.context_readings),
            Arc::clone(dispatch),
            Arc::clone(&streams),
            Arc::clone(&inspector_reads),
            Arc::clone(&sources),
        ));
        let goal_endings = Arc::new(ClaudeGoalEndings::default());
        let pricing = Arc::clone(self.exports.pricing());
        let hosted = Arc::new(crate::delivery::peer_arrival::ClaudeHostedMessages::default());
        let delivery = Arc::new(ClaudeDeliveryStream::new(ClaudeStreamDependencies {
            hosted: Arc::clone(&hosted),
            engine: Arc::clone(engine),
            dispatch: Arc::clone(dispatch),
            routes: Arc::clone(&routes),
            dialogs: Arc::clone(&dialogs),
            pauses: Arc::clone(&pauses),
            helper_steers: Arc::clone(&helper_steers),
            reviewer: Arc::clone(&reviewer),
            // Before the queue registers its intake there is no queue to tell.
            message_taken: Arc::new(move |session_id, message_id: &str, run_id| {
                if let Some(listener) = message_taken.port() {
                    listener.message_taken(session_id, message_id, run_id);
                }
            }),
            usage: Arc::clone(&ports.usage),
            usage_probe_models: Arc::clone(&self.usage_probe_models),
            command_output: Arc::clone(&ports.command_output),
            turn_readings: Arc::clone(&ports.turn_readings),
            context: Arc::clone(&context_readings),
            tool_call_statuses: Arc::clone(&ports.tool_call_statuses),
            tool_traces: Arc::clone(&ports.tool_traces),
            file_tool_writes: Arc::clone(&ports.file_tool_writes),
            goal_endings: Arc::clone(&goal_endings),
            session_message_readings: Arc::clone(&ports.session_message_readings),
            command_windows: Arc::clone(&command_windows),
            pricing: Arc::clone(&pricing),
            pending_compactions: pending_compactions.clone(),
        }));
        let goals = Arc::new(ClaudeGoalCommands::new(Arc::clone(&goal_endings)));
        let cuts = Arc::new(ClaudeConversationCuts {
            routes: Arc::clone(&routes),
            prompts: Arc::clone(&prompts),
            dialogs: Arc::clone(&dialogs),
            streams: Arc::clone(&streams),
            context_readings: Arc::clone(&context_readings),
            reviewer_denials: Arc::clone(&ports.reviewer_denials),
        });
        let routing = Arc::new(ClaudeFrameRouting::new(
            Arc::clone(&handshakes),
            Arc::clone(&ports.usage),
        ));
        let mut composed = None;
        let establishment = Arc::new_cyclic(|establishment: &Weak<ClaudeSessionEstablishment>| {
            let restarts = ClaudeSessionRestarts::new(
                Arc::clone(&routes),
                Arc::clone(engine),
                Arc::clone(dispatch),
                establishment.clone(),
                Arc::clone(ports),
                waiting_changes,
            );
            let slots = restarts.slots().clone();
            let inboxes = Arc::new(ClaudeSessionInboxes::new(
                Arc::clone(&self.inbox_addresser) as Arc<dyn SessionInboxAddresser>,
                self.inbox_addresser
                    .distributions
                    .clone()
                    .filter(|_| sources.agent.is_none()),
                Arc::clone(&ports.session_wakes),
                slots.clone(),
                Arc::clone(&idle_sleep),
                Arc::clone(&ports.session_message_readings),
                Arc::clone(&hosted),
            ));
            let run_start = ClaudeRunStart {
                slots: slots.clone(),
                routes: Arc::clone(&routes),
                streams: Arc::clone(&streams),
                handshakes: Arc::clone(&handshakes),
                prompts: Arc::clone(&prompts),
                engine: Arc::clone(engine),
                dispatch: Arc::clone(dispatch),
                attachments: Arc::clone(&self.attachments),
                bindings,
                idle_sleep: Arc::clone(&idle_sleep),
                session_wakes: Arc::clone(&ports.session_wakes),
                lead_free_runs: Arc::clone(&ports.lead_free_runs),
                restarts: Arc::clone(&restarts),
            };
            let interventions = Arc::new(ClaudeInterventions::new(
                run_start.clone(),
                Arc::clone(&dialogs),
                Arc::clone(&requests),
                Arc::clone(&helper_steers),
                Arc::clone(&pauses),
                Arc::clone(&ports.message_taken),
            ));
            let one_turn_tasks = TaskTracker::new();
            let session_controls = Arc::new(ClaudeSessionControls::new(
                run_start.clone(),
                Arc::clone(&self.starts),
                Arc::clone(&sources),
                self.staged_changes.clone(),
                Arc::clone(&ports.session_rules),
                Arc::clone(&ports.in_process_tool_servers),
                compose_command_list_reader(slots.clone(), Arc::clone(&handshakes), &routes),
                resting_listings.clone(),
                Arc::clone(&sources.command_channels),
                ClaudeOneTurnPricing {
                    usage: Arc::clone(&ports.usage),
                    live: Arc::clone(&pricing),
                },
                ClaudeMessageChecks {
                    agent_tree_lookup: Arc::clone(&ports.agent_tree_lookup),
                    pauses: Arc::clone(&pauses),
                },
                one_turn_tasks,
            ));
            let run_controls = ClaudeRunControls {
                start: run_start.clone(),
                dialogs: Arc::clone(&dialogs),
                requests: Arc::clone(&requests),
                pauses: Arc::clone(&pauses),
                helper_steers: Arc::clone(&helper_steers),
                interventions: Arc::clone(&interventions),
                command_channels: Arc::clone(&sources.command_channels),
                edit_checkpoint: Arc::clone(&ports.edit_checkpoint),
                command_windows: Arc::clone(&command_windows),
            };
            let task_services = Arc::new(ClaudeSessionTaskServices {
                delivery,
                streams: Arc::clone(&streams),
                requests: Arc::clone(&requests),
                dialogs: Arc::clone(&dialogs),
                reviewer: Arc::clone(&reviewer),
                prompts: Arc::clone(&prompts),
                pauses: Arc::clone(&pauses),
                helper_steers,
                interventions: Arc::clone(&interventions),
                goals: Arc::clone(&goals),
                goal_endings,
                self_started: ClaudeSelfStartedTurns {
                    start: run_start.clone(),
                    pauses,
                },
                settlement: ClaudeTurnSettlement {
                    handshakes: Arc::clone(&handshakes),
                    engine: Arc::clone(engine),
                    pending_compactions: pending_compactions.clone(),
                },
                cuts: Arc::clone(&cuts),
                shell_lines: Arc::clone(&self.shell_lines),
                scheduler: Arc::clone(&self.scheduler),
                background_work: Arc::clone(&sources.background_work),
                agent_tree_lookup: Arc::clone(&ports.agent_tree_lookup),
                session_directory_lookup: Arc::clone(&ports.session_directory_lookup),
                provider_account_registry: Arc::clone(&ports.provider_account_registry),
                figures: Arc::clone(&self.figures),
                base_environment: sources.base_environment.clone(),
                edit_checkpoint: Arc::clone(&ports.edit_checkpoint),
                command_windows,
                processes: Arc::clone(&sources.processes),
                restarts: Arc::clone(&restarts),
                controls: Arc::clone(&session_controls),
                idle_sleep,
                inboxes,
                context_readings,
                ignored_settings: Arc::new(ClaudeIgnoredSettings::new(
                    sources.spawner.clone(),
                    Arc::clone(dispatch),
                    &sources.data_folder,
                )),
                added_folder_reports: Arc::new(ClaudeAddedFolderReports::new(Arc::clone(dispatch))),
                exports: Arc::clone(&self.exports),
                inspector_reads: Arc::clone(&inspector_reads),
            });
            composed = Some((
                restarts,
                run_start,
                run_controls,
                interventions,
                session_controls,
            ));
            ClaudeSessionEstablishment {
                starts: Arc::clone(&self.starts),
                figures: Arc::clone(&self.figures),
                slots,
                routes: Arc::clone(&routes),
                streams: Arc::clone(&streams),
                prompts: Arc::clone(&prompts),
                handshakes: Arc::clone(&handshakes),
                routing,
                task_services,
                sources: Arc::clone(&sources),
                account_servers: Arc::clone(&self.account_servers),
                inspector_reads,
            }
        });
        let (restarts, run_start, run_controls, interventions, session_controls) =
            composed.expect("the establishment's composition ran");
        if sources.agent.is_none() {
            self.account_legs
                .attach_sessions(Arc::downgrade(&establishment));
        }
        Ok(ClaudeSessionParts {
            establishment,
            restarts,
            run_start,
            run_controls,
            interventions,
            cuts,
            session_controls,
            resting_listings,
            goals,
            reviewer,
        })
    }
}

impl ClaudeSessionParts {
    /// Every session's slot.
    pub(crate) fn slots(&self) -> &ClaudeSessionSlots {
        &self.establishment.slots
    }
}

// Reads a session's command list as its live process last declared it, the `initialize` list held
// at bring-up until each `system/init` and `commands_changed` replaces it, stamped with the account
// it was admitted on and its lead run; `None` with no live process and in the moment before its
// declaration is held, so its list is read at rest.
fn compose_command_list_reader(
    slots: ClaudeSessionSlots,
    handshakes: Arc<ClaudeHandshakeRegister>,
    routes: &Arc<ClaudeRunRoutes>,
) -> ClaudeCommandListReader {
    let routes = Arc::clone(routes);
    Box::new(move |session_id: SessionId| {
        let live = slots.live_session(session_id)?;
        let run_id = routes.lead_run_on(session_id).map(|lead| lead.run_id);
        let group = handshakes.declared_command_group(session_id, run_id, &live)?;
        Some(ProviderCommandListResponse {
            bindings: BoundedVec::new(vec![group]).expect("one group is within the bounds"),
        })
    })
}

/// A failure the caller cannot act on beyond reporting it.
pub(crate) fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}

#[cfg(test)]
mod tests;
