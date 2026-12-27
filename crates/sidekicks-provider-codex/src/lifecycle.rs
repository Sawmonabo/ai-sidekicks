//! The Codex driver as the daemon holds it: the services, homes and session slots it builds at
//! once, so a probe reaches a service before any session; and the pieces its sessions share,
//! composed once the run engine and the other handles the daemon registers after the drivers are
//! built, on the first call that needs a session.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::command::askpass::command_askpass_program_path;
use sidekicks_provider::command::channel::command_channel_root;
use sidekicks_provider::command::wrapper::command_wrapper_program_path;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::agent_run::{AgentRunSettings, AgentRuns};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_messages::{
    SessionMessageDelivery, SessionMessageSent, SessionMessageTarget,
};
use sidekicks_provider::driver::{DriverServices, attachments::AttachmentResolver};
use sidekicks_provider::driver::{ProviderAccountReader, SessionSpawnContextResolver};
use sidekicks_provider::port::run_host::RunHost;
use sidekicks_provider::pricing::live::LivePricing;
use sidekicks_provider::process_registry::ProviderProcessRegistry;
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;
use sidekicks_provider::spawn_environment::ReservedEnvironmentNames;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::data_folder::{program_link_folder, service_log_folder};
use tokio_util::task::TaskTracker;

use crate::account::CodexAccountLegs;
use crate::calibration::CodexCompactionLimits;
use crate::commands::{CodexCommandSource, CodexProviderCommandCache};
use crate::delivery::asks::attribution::CodexAskIntake;
use crate::delivery::asks::{CodexAskHandOff, CodexAskHandOffDependencies, CodexAskOwners};
use crate::delivery::frames::{CodexFrameDelivery, CodexFrameDeliveryDependencies};
use crate::exec_relay::CodexExecRelayDependencies;
use crate::goals::CodexSessionGoals;
use crate::hooks::call_checks::runs::CodexEngineCallRuns;
use crate::hooks::call_checks::{CodexCallChecks, CodexCallChecksDependencies};
use crate::hooks::pause::CodexRunPauses;
use crate::hooks::server::CodexHookAnswerer;
use crate::hooks::tools::{CodexHookOnlyTools, CodexHookTools};
use crate::lifecycle::effects::{CodexDriverEffects, CodexDriverLink};
use crate::lifecycle::intake::CodexSessionIntake;
use crate::lifecycle::service_events::CodexDriverServiceEvents;
use crate::lifecycle::views::CodexSessionViews;
use crate::mcp::live_switch::CodexSessionServerSwitch;
use crate::model_windows::CodexModelWindowCache;
use crate::plugins::PluginCatalog;
use crate::pricing::compose_codex_live_pricing;
use crate::rate_limits::CodexRateLimitFiling;
use crate::rules::CodexProjectRuleFiles;
use crate::rules::check::RuleChecker;
use crate::run::control::{CodexRunControl, CodexRunControlDependencies};
use crate::run::faster_model_retry::{CodexFasterModelRetries, CodexFasterModelRetryDependencies};
use crate::run::routes::CodexRunRoutes;
use crate::run::self_started_turns::CodexSelfStartedTurnDependencies;
use crate::run::start::record::{CodexBindingAdoptions, CodexRunCallDependencies};
use crate::run::start::{CodexRunStart, CodexRunStartDependencies};
use crate::run::stopped_helpers::CodexStoppedHelpers;
use crate::service::home::{CodexHomes, PersonalHome};
use crate::service::program::CodexInstalledProgram;
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::drain::LastingServiceDrains;
use crate::service::supervisor::{CodexServiceDependencies, CodexServiceId};
use crate::service::switching::CodexSwitchingAccount;
use crate::session::calls::CodexSessionCallDependencies;
use crate::session::controls::CodexSessionControls;
use crate::session::conversation_release::CodexConversationRelease;
use crate::session::establishment::answer_steer::{
    CodexAnswerSteerDependencies, CodexAnswerSteers,
};
use crate::session::establishment::{
    CodexOpenedSession, CodexSessionEstablishment, CodexSessionEstablishmentDependencies,
};
use crate::session::fork::CodexForkDependencies;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::peer_delivery::{
    CodexPeerDelivery, CodexPeerDeliveryDependencies, CodexPeerMessages,
};
use crate::session::recovery::{CodexServiceRecovery, CodexServiceRecoveryDependencies};
use crate::session::rewind::CodexConversationRewind;
use crate::session::side_questions::CodexSideQuestions;
use crate::session::slots::CodexSessionSlots;
use crate::shells::CodexShellLookup;
use crate::telemetry::exports::CodexExports;

pub(super) mod account_move;
mod apart;
mod controls;
mod effects;
mod held_calls;
mod inspector;
pub(super) mod intake;
pub(crate) mod kept_turns;
mod lead;
pub(super) mod naming;
mod runs;
mod service_events;
pub(super) mod sessions;
mod views;

/// The folder under the daemon's data folder that holds each session's helper role files.
pub(crate) const CODEX_HELPER_ROLES_FOLDER_NAME: &str = "codex-helper-roles";

/// How long a service's start or redial has to dial and complete its handshake.
pub(crate) const CODEX_SERVICE_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// The Codex driver: what it builds at once, and the session pieces it composes once.
pub(crate) struct CodexDriver {
    home_folder: PathBuf,
    base_environment: sidekicks_platforms::LoginEnvironment,
    reserved_names: Arc<ReservedEnvironmentNames>,
    spawn_contexts: Arc<PortRegistration<Arc<dyn SessionSpawnContextResolver>>>,
    provider_accounts: Arc<PortRegistration<Arc<dyn ProviderAccountReader>>>,
    /// Supplies the same credential denies to terminal copies as to hosted conversations.
    pub(super) execution_postures: Arc<ExecutionPostureService>,
    attachments: Arc<dyn AttachmentResolver>,
    runtime_bindings: Arc<dyn RuntimeBindingWriter>,
    shell_lines: Arc<sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound>,
    background_work: Arc<BackgroundWorkForms>,
    /// The shells Codex can start in the current login environment.
    pub(crate) shells: Arc<CodexShellLookup>,
    pending_compactions: PendingCompactionRegistry,
    processes: Arc<ProviderProcessRegistry>,
    /// Daemon services shared with each driver, including raw provider message recording.
    pub(super) ports: Arc<DriverPorts>,
    helper_roles_folder: PathBuf,
    /// The Codex service of each credential home.
    pub(super) registry: Arc<CodexServiceRegistry>,
    /// The browser's temporary hold on the catalog service and its plugin addresses.
    pub(super) plugin_catalog: PluginCatalog,
    release: Arc<CodexConversationRelease>,
    /// The switch of each session's own set of tool servers.
    pub(super) session_servers: Arc<CodexSessionServerSwitch>,
    /// The project rule files the daemon edits, with the person's home folder.
    pub(super) project_rules: Arc<CodexProjectRuleFiles>,
    /// Each home's model windows, with the calibration their catalogs are handed to.
    pub(super) model_windows: Arc<CodexModelWindowCache>,
    // The services whose rate limits were read since they first started.
    rate_limits_read: Mutex<HashSet<CodexServiceId>>,
    // The one filing of rate limits, which the session pieces and the account legs share.
    rate_limits: CodexRateLimitFiling,
    /// Codex's own acts on one account's home, which the account plane runs.
    pub(crate) account_legs: Arc<CodexAccountLegs>,
    // Allow one capability probe at a time through retirement of its private service.
    capability_read: tokio::sync::Mutex<()>,
    tasks: TaskTracker,
    // The export drain, its launches' work and each write of a charge outside any session, apart
    // from `tasks`, whose sessions charge on them, so the shutdown waits for them last.
    export_tasks: TaskTracker,
    link: Arc<CodexDriverLink>,
    /// Codex's live pricing, which every session's recorder and every copy price through and a
    /// reroute marks its model in use on.
    pricing: Arc<LivePricing>,
    /// The register of the driver's launches' exports, which the receiver hands each export to.
    pub(super) exports: Arc<CodexExports>,
    /// The lead conversations on this driver.
    pub(super) sessions: CodexSessions,
    /// Independent conversations selected by a run or its binding.
    pub(crate) agents: AgentRuns<CodexDriverParts>,
    parts: OnceLock<Arc<CodexDriverParts>>,
}

/// What every session shares once the daemon's run engine is registered; each session's task
/// holds it.
pub(crate) struct CodexDriverParts {
    /// The active voice call and any start awaiting its answer.
    pub(crate) voice_calls: Arc<crate::realtime::Calls>,
    /// A separate agent conversation never owns the session's lead or its relay.
    pub(crate) independent_agent: Option<AgentId>,
    /// The local hook requests awaiting the person's answers.
    pub(crate) call_checks: Arc<CodexCallChecks>,
    /// The helpers stopped in this set of conversations.
    pub(crate) stopped_helpers: Arc<CodexStoppedHelpers>,
    /// The run engine each session's runs open and end in.
    pub(crate) engine: Arc<dyn RunHost>,
    /// The ports the daemon registers on the driver.
    pub(crate) ports: Arc<DriverPorts>,
    /// The Codex service of each credential home.
    pub(crate) registry: Arc<CodexServiceRegistry>,
    /// Lets go of each conversation a session moved off once no command of it runs.
    pub(crate) release: Arc<CodexConversationRelease>,
    /// Every session's slot.
    pub(crate) slots: Arc<CodexSessionSlots>,
    /// Which run each session's frames deliver to.
    pub(crate) run_routes: Arc<CodexRunRoutes>,
    /// The forks each session's conversation owes onto its changed config.
    pub(crate) config_forks: Arc<CodexConfigForks>,
    /// Each session's listing of Codex's commands.
    pub(crate) provider_commands: Arc<CodexProviderCommandCache>,
    /// Every live session's view.
    pub(crate) views: Arc<CodexSessionViews>,
    /// The waits on compactions the sessions started.
    pub(crate) pending_compactions: PendingCompactionRegistry,
    /// Delivers each session's frames to its runs.
    pub(crate) delivery: Arc<CodexFrameDelivery>,
    /// Hands Codex's approvals and questions to the run engine and carries the answers back.
    pub(crate) hand_off: Arc<CodexAskHandOff>,
    /// What each routed approval or question is attributed and held by.
    pub(crate) ask_intake: CodexAskIntake,
    /// The side questions asked on the sessions' conversations.
    pub(crate) side_questions: CodexSideQuestions,
    /// Opens and resumes sessions' conversations.
    pub(crate) establishment: Arc<CodexSessionEstablishment>,
    /// Keeps each service's conversations through its exits and restarts.
    pub(crate) recovery: Arc<CodexServiceRecovery>,
    /// Starts each run's turn.
    pub(crate) run_start: Arc<CodexRunStart>,
    /// Sends each held lead's answers once its session's task runs.
    pub(crate) answer_steers: Arc<CodexAnswerSteers>,
    /// Pauses, continues and stops the sessions' runs.
    pub(crate) run_control: Arc<CodexRunControl>,
    /// Retries held turns on a faster model.
    pub(crate) retries: Arc<CodexFasterModelRetries>,
    /// Sets and clears each session's goal.
    pub(crate) goals: CodexSessionGoals,
    /// Sends `Allow once` on the blocks Codex's reviewer made.
    pub(crate) controls: CodexSessionControls,
    /// Cuts sessions' conversations back in place.
    pub(crate) rewind: CodexConversationRewind,
    /// What the calls on a session's record act through.
    pub(crate) calls: CodexSessionCallDependencies,
    /// What opening the run of a turn Codex started by itself acts through.
    pub(crate) self_started: CodexSelfStartedTurnDependencies,
    /// Each session's latest binding adoption, so a failed start undoes only its own.
    pub(crate) adoptions: Arc<CodexBindingAdoptions>,
    /// Files the rate-limit windows Codex reports.
    pub(crate) rate_limits: CodexRateLimitFiling,
    /// Tracks the work the sessions run off their tasks.
    pub(crate) tasks: TaskTracker,
    /// Each home's model windows as its catalog last gave them.
    pub(crate) model_windows: Arc<CodexModelWindowCache>,
    /// The binding store, which keeps each binding's recovery data.
    pub(crate) runtime_bindings: Arc<dyn RuntimeBindingWriter>,
    /// Codex's live pricing, which every session's recorder and every copy price through and a
    /// reroute marks its model in use on.
    pub(crate) pricing: Arc<LivePricing>,
    /// Delivers the daemon's texts for other sessions' messages, wake-ups and reminders.
    pub(crate) peer_delivery: Arc<CodexPeerDelivery>,
    /// The daemon's own messages each session was handed, which its task settles.
    pub(crate) peer_messages: Arc<CodexPeerMessages>,
}

/// Per-conversation state. Independent agents share the account service with the lead, but
/// never its permission holds, command listings, run routes or live session slot.
pub(super) struct CodexSessions {
    /// The helpers stopped alone, whose later turns are interrupted at their start.
    pub(crate) stopped_helpers: Arc<CodexStoppedHelpers>,
    /// The holds and waiting messages of native helpers.
    helper_pauses: Arc<CodexRunPauses>,
    /// The daemon's own checks on a tool call at the pre-tool hook, whose held calls a card's
    /// answer settles and a session's close refuses.
    call_checks: Arc<CodexCallChecks>,
    /// Answers the calls every conversation's hook rows make on its hooks entry, and the calls
    /// of the daemon's `hook provider` mode.
    pub(crate) hook_tools: Arc<CodexHookTools>,
    /// Every session's slot.
    pub(super) slots: Arc<CodexSessionSlots>,
    run_routes: Arc<CodexRunRoutes>,
    config_forks: Arc<CodexConfigForks>,
    /// Each session's listing of Codex's commands, which its replies are composed from.
    pub(super) provider_commands: Arc<CodexProviderCommandCache>,
    /// Every live session's view.
    pub(super) views: Arc<CodexSessionViews>,
}

impl CodexSessions {
    fn new(
        ports: &DriverPorts,
        registry: &Arc<CodexServiceRegistry>,
        shell_lines: &Arc<sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound>,
        background_work: &Arc<BackgroundWorkForms>,
        shells: &Arc<CodexShellLookup>,
        tasks: &TaskTracker,
        agent: Option<Arc<AgentRunSettings>>,
    ) -> Self {
        let slots = Arc::new(CodexSessionSlots::new());
        let config_forks = Arc::new(CodexConfigForks::new(Arc::clone(&slots), tasks.clone()));
        let views = Arc::new(CodexSessionViews::new(Arc::clone(&ports.binding_reports)));
        let source_views = Arc::clone(&views);
        let provider_commands = CodexProviderCommandCache::new(
            Arc::clone(&ports.run_engine),
            Arc::clone(&ports.server_prompts),
            Arc::new(move |session_id: SessionId| -> Option<CodexCommandSource> {
                source_views.command_source(session_id)
            }),
            Arc::clone(registry),
            Arc::clone(&ports.spawn_contexts),
            Arc::clone(&ports.provider_accounts),
        );
        let stopped_helpers = Arc::new(CodexStoppedHelpers::new(tasks.clone()));
        let run_routes = Arc::new(CodexRunRoutes::new(
            ports,
            agent.as_ref().map(|agent| agent.agent_id),
        ));
        let runs = Arc::new(CodexEngineCallRuns::new(
            Arc::clone(&run_routes),
            Arc::clone(&ports.run_engine),
        ));
        let helper_pauses = Arc::new(CodexRunPauses::for_runs(ports, &run_routes, &slots));
        let call_checks = Arc::new(CodexCallChecks::new(CodexCallChecksDependencies {
            agent,
            agent_tree: Arc::clone(&ports.agent_tree_lookup),
            permission_asks: Arc::clone(&ports.permission_asks),
            session_rules: Arc::clone(&ports.session_rules),
            shell_lines: Arc::clone(shell_lines),
            background_work: Arc::clone(background_work),
            shells: Arc::clone(shells),
            runs,
            tasks: tasks.clone(),
        }));
        let hook_tools = Arc::new(CodexHookTools::new(
            compose_hook_answerers(&stopped_helpers, &helper_pauses, &call_checks),
            Arc::clone(&run_routes),
        ));
        Self {
            stopped_helpers,
            helper_pauses,
            call_checks,
            hook_tools,
            slots,
            run_routes,
            config_forks,
            provider_commands,
            views,
        }
    }
}

impl CodexDriver {
    /// The driver over the shared services: its homes, services and slots are built now, with no
    /// I/O and no process started, and its export drain spawned on its own tasks; must be called
    /// within the daemon's runtime.
    pub(crate) fn new(services: &DriverServices) -> Self {
        let tasks = TaskTracker::new();
        let homes = Arc::new(CodexHomes::new(
            Arc::clone(&services.ports.provider_accounts),
            services.base_environment.clone(),
            &services.home_folder,
        ));
        let link = Arc::new(CodexDriverLink::default());
        let shells = Arc::new(CodexShellLookup::new(services.base_environment.clone()));
        let release = Arc::new(CodexConversationRelease::default());
        let link_folder = program_link_folder(&services.data_folder);
        let exec_relay = Arc::new(CodexExecRelayDependencies {
            shells: Arc::clone(&shells),
            lead_routes: {
                let link = Arc::clone(&link);
                Arc::new(move |session_id, service| {
                    let parts = link.parts()?;
                    Arc::ptr_eq(service, &parts.views.service(session_id)?)
                        .then(|| Arc::clone(&parts.run_routes))
                })
            },
            spawner: services.spawner.clone(),
            command_channel_root: command_channel_root(&services.data_folder),
            caller_processes: Arc::clone(&services.caller_processes),
            input_waits: Arc::clone(&services.input_waits),
            command_output: Arc::clone(&services.ports.command_output),
            command_capture: Arc::clone(&services.ports.command_capture),
            edit_checkpoint: Arc::clone(&services.ports.edit_checkpoint),
            wrapper_program: command_wrapper_program_path(&link_folder),
            askpass_program: command_askpass_program_path(&link_folder),
            tasks: tasks.clone(),
        });
        let export_tasks = TaskTracker::new();
        let pricing = compose_codex_live_pricing(&services.ports);
        let exports = Arc::new(CodexExports::new(
            Arc::clone(&services.scheduler),
            &services.ports,
            Arc::clone(&pricing),
            export_tasks.clone(),
        ));
        // One drain takes every service's exported responses to their sessions.
        let drain = exports
            .take_drain()
            .expect("a new register's drain is untaken");
        export_tasks.spawn(drain.run(export_tasks.clone()));
        let compaction_limits = Arc::new(CodexCompactionLimits::new(
            Arc::clone(&services.pool),
            Arc::clone(&services.ports.database_writer),
            tasks.clone(),
        ));
        let model_windows = Arc::new(CodexModelWindowCache::new(compaction_limits));
        let dependencies = Arc::new(CodexServiceDependencies {
            pool: Arc::clone(&services.pool),
            command_search: Arc::clone(&services.command_search),
            guest: None,
            reserved_names: Arc::clone(&services.reserved_names),
            agent_hooks: Arc::clone(&services.ports.agent_hooks),
            session_packs: Arc::clone(&services.ports.session_packs),
            price_list: Arc::clone(&services.ports.price_list),
            model_windows: Arc::clone(&model_windows),
            spawner: services.spawner.clone(),
            provider_services: Arc::clone(&services.provider_services),
            processes: Arc::clone(&services.processes),
            child_records: Arc::clone(&services.child_records),
            program: Arc::new(CodexInstalledProgram::new(
                Arc::clone(&services.command_search),
                services.home_folder.clone(),
                services.base_environment.clone(),
                Arc::clone(&services.reserved_names),
            )),
            data_folder: services.data_folder.clone(),
            logs_folder: service_log_folder(&services.data_folder),
            personal_home: PersonalHome::Native(Arc::clone(&homes)),
            additional_config_overrides: Vec::new(),
            startup_timeout: CODEX_SERVICE_STARTUP_TIMEOUT,
            dispatches_hook_mode: services.dispatches_hook_mode,
            session_shell_kind: {
                let shells = Arc::clone(&shells);
                Arc::new(move || shells.snapshot().session_kind)
            },
            events: Arc::new(CodexDriverServiceEvents::new(Arc::clone(&link))),
            release: Arc::clone(&release),
            drains: LastingServiceDrains::default(),
            tasks: tasks.clone(),
            exec_relay,
            switching: Arc::new(CodexSwitchingAccount::new(Arc::clone(
                &services.ports.provider_accounts,
            ))),
            provider_accounts: Arc::clone(&services.ports.provider_accounts),
            account_registry: Arc::clone(&services.ports.provider_account_registry),
            account_home_lock: Arc::clone(&services.ports.account_home_lock),
            private_mcp_servers: Arc::clone(&services.ports.private_mcp_servers),
            telemetry_target: Arc::clone(&services.ports.telemetry_target),
            exports: Arc::clone(&exports),
            raw_messages: Arc::clone(&services.ports.raw_provider_messages),
        });
        let registry = Arc::new(CodexServiceRegistry::new(
            homes as _,
            Arc::clone(&dependencies),
        ));
        exports.start_turn_costs(services, &registry, &export_tasks);
        // One filing, so the account legs' reads and the services' pushes share what was filed.
        let rate_limits = CodexRateLimitFiling::new(Arc::clone(&services.ports.usage));
        let account_legs = CodexAccountLegs::new(
            Arc::clone(&registry),
            dependencies,
            rate_limits.clone(),
            Arc::clone(&services.ports.provider_account_registry),
            Arc::clone(&services.runtime_bindings),
            Arc::clone(&services.ports.account_home_lock),
        );
        let sessions = CodexSessions::new(
            &services.ports,
            &registry,
            &services.shell_lines,
            &services.background_work,
            &shells,
            &tasks,
            None,
        );
        Self {
            home_folder: services.home_folder.clone(),
            base_environment: services.base_environment.clone(),
            reserved_names: Arc::clone(&services.reserved_names),
            spawn_contexts: Arc::clone(&services.ports.spawn_contexts),
            provider_accounts: Arc::clone(&services.ports.provider_accounts),
            execution_postures: Arc::clone(&services.execution_postures),
            attachments: Arc::clone(&services.attachments),
            runtime_bindings: Arc::clone(&services.runtime_bindings),
            shell_lines: Arc::clone(&services.shell_lines),
            background_work: Arc::clone(&services.background_work),
            shells,
            pending_compactions: services.pending_compactions.clone(),
            processes: Arc::clone(&services.processes),
            ports: Arc::clone(&services.ports),
            helper_roles_folder: services.data_folder.join(CODEX_HELPER_ROLES_FOLDER_NAME),
            project_rules: Arc::new(CodexProjectRuleFiles {
                checker: RuleChecker::Native {
                    spawner: services.spawner.clone(),
                    login: services.base_environment.clone(),
                    search: Arc::clone(&services.command_search),
                    data: services.data_folder.clone(),
                },
                home_folder: services.home_folder.clone(),
                repositories: Arc::clone(&services.ports.repositories),
            }),
            registry,
            plugin_catalog: PluginCatalog::default(),
            release,
            session_servers: Arc::new(CodexSessionServerSwitch {
                runtime_bindings: Arc::clone(&services.runtime_bindings),
                slots: Arc::clone(&sessions.slots),
                config_forks: Arc::clone(&sessions.config_forks),
            }),
            model_windows,
            rate_limits_read: Mutex::default(),
            rate_limits,
            account_legs,
            capability_read: tokio::sync::Mutex::default(),
            tasks,
            export_tasks,
            link,
            pricing,
            exports,
            sessions,
            agents: AgentRuns::default(),
            parts: OnceLock::new(),
        }
    }

    /// The session pieces, composed on first use. Fails while the run engine, its dispatch or the
    /// queue's binding of the daemon's own turns is not registered yet.
    pub(super) fn parts(&self) -> Result<&Arc<CodexDriverParts>, DriverError> {
        if let Some(parts) = self.parts.get() {
            return Ok(parts);
        }
        let composed = Arc::new(self.compose(&self.sessions, &self.ports, &self.link, None)?);
        // Two first calls may both compose; the one set first is kept and linked, and the other,
        // which started nothing, is dropped.
        Ok(self.parts.get_or_init(|| {
            self.link.set(&composed);
            composed
        }))
    }

    /// Delivers `delivery` into a session the daemon hosts through the peer delivery, or into a
    /// conversation a person typed in a terminal on a seat of its own on the terminal service.
    /// Fails as the driver's pieces cannot be composed and as the delivery fails.
    pub(crate) async fn deliver_session_message(
        &self,
        delivery: SessionMessageDelivery,
    ) -> Result<SessionMessageSent, DriverError> {
        match delivery.target.clone() {
            SessionMessageTarget::Hosted(session_id)
            | SessionMessageTarget::Caller { session_id, .. } => {
                self.parts()?
                    .peer_delivery
                    .deliver(session_id, delivery)
                    .await
            }
            SessionMessageTarget::Terminal(thread_id) => {
                self.registry
                    .deliver_session_message_to_terminal(
                        &thread_id,
                        delivery,
                        &self.ports.session_message_readings,
                        &self.tasks,
                    )
                    .await
            }
        }
    }

    // Every piece a session shares, over the registered run engine.
    fn compose(
        &self,
        sessions: &CodexSessions,
        ports: &Arc<DriverPorts>,
        link: &Arc<CodexDriverLink>,
        agent: Option<Arc<AgentRunSettings>>,
    ) -> Result<CodexDriverParts, DriverError> {
        let independent_agent = agent.as_ref().map(|settings| settings.agent_id);
        // The shared service observes command endings and owes their release,
        // even when an independent agent has already left its last thread.
        let (processes, pending_compactions) = if independent_agent.is_some() {
            (Arc::default(), PendingCompactionRegistry::default())
        } else {
            (
                Arc::clone(&self.processes),
                self.pending_compactions.clone(),
            )
        };
        let engine = Arc::clone(ports.run_engine.require_port().map_err(internal)?);
        let dispatch = Arc::clone(ports.inbound_dispatch.require_port().map_err(internal)?);
        let daemon_turn_bindings = Arc::clone(
            ports
                .daemon_turn_bindings
                .require_port()
                .map_err(internal)?,
        );
        let effects = Arc::new(CodexDriverEffects::new(Arc::clone(link)));
        let calls = Arc::new(crate::realtime::Calls::default());
        let peer_messages = Arc::new(CodexPeerMessages::new(Arc::clone(
            &ports.session_message_readings,
        )));
        let delivery = Arc::new(CodexFrameDelivery::new(CodexFrameDeliveryDependencies {
            peer_messages: Arc::clone(&peer_messages),
            calls: Arc::clone(&calls),
            engine: Arc::clone(&engine),
            dispatch: Arc::clone(&dispatch),
            run_routes: Arc::clone(&sessions.run_routes),
            reviewer_denials: Arc::clone(&ports.reviewer_denials),
            command_output: Arc::clone(&ports.command_output),
            pending_compactions: pending_compactions.clone(),
            stopped_helpers: Arc::clone(&sessions.stopped_helpers),
            effects,
            provider_accounts: Arc::clone(&ports.provider_accounts),
            pricing: Arc::clone(&self.pricing),
            tool_traces: Arc::clone(&ports.tool_traces),
            file_tool_writes: Arc::clone(&ports.file_tool_writes),
            line_shells: Arc::clone(&self.shells.snapshot().line_shells),
        }));
        let hand_off = Arc::new(CodexAskHandOff::new(CodexAskHandOffDependencies {
            delivery: Arc::clone(&delivery),
            owners: CodexAskOwners {
                permission_asks: Arc::clone(&ports.permission_asks),
                questions: Arc::clone(&ports.questions),
            },
            shell_lines: Arc::clone(&self.shell_lines),
            background_work: Arc::clone(&self.background_work),
            project_rules: Arc::clone(&self.project_rules) as _,
            tasks: self.tasks.clone(),
        }));
        let establishment = Arc::new(CodexSessionEstablishment::new(
            CodexSessionEstablishmentDependencies {
                continue_given_back: Arc::clone(&ports.continue_given_back),
                slots: Arc::clone(&sessions.slots),
                config_forks: Arc::clone(&sessions.config_forks),
                agent,
                services: Arc::clone(&self.registry),
                spawn_contexts: Arc::clone(&self.spawn_contexts),
                execution_postures: Arc::clone(&self.execution_postures),
                base_environment: self.base_environment.clone(),
                reserved_names: Arc::clone(&self.reserved_names),
                helper_roles_folder: self.helper_roles_folder.clone(),
                tool_server_route: Arc::clone(&ports.tool_server_route),
                callback_tool_host: Arc::clone(&ports.callback_tool_host),
                hook_tools: Arc::clone(&sessions.hook_tools),
                delivery: Arc::clone(&delivery),
                run_routes: Arc::clone(&sessions.run_routes),
                provider_commands: Arc::clone(&sessions.provider_commands),
                processes,
                reviewer_denials: Arc::clone(&ports.reviewer_denials),
            },
        ));
        let rate_limits = self.rate_limits.clone();
        let run_start = Arc::new(CodexRunStart::new(CodexRunStartDependencies {
            message_taken: Arc::clone(&ports.message_taken),
            tasks: self.tasks.clone(),
            spawn_contexts: Arc::clone(&self.spawn_contexts),
            readings: independent_agent
                .is_none()
                .then(|| Arc::clone(&ports.session_message_readings)),
            slots: Arc::clone(&sessions.slots),
            config_forks: Arc::clone(&sessions.config_forks),
            run_routes: Arc::clone(&sessions.run_routes),
            engine: Arc::clone(&engine),
            attachments: Arc::clone(&self.attachments),
            dispatch: Arc::clone(&dispatch),
        }));
        let answer_steers = Arc::new(CodexAnswerSteers::new(CodexAnswerSteerDependencies {
            run_routes: Arc::clone(&sessions.run_routes),
            run_start: Arc::clone(&run_start),
            dispatch: Arc::clone(&dispatch),
            continue_given_back: Arc::clone(&ports.continue_given_back),
        }));
        let recovery = Arc::new(CodexServiceRecovery::new(
            CodexServiceRecoveryDependencies {
                slots: Arc::clone(&sessions.slots),
                establishment: Arc::clone(&establishment),
                services: Arc::clone(&self.registry),
                release: Arc::clone(&self.release),
                run_ends: Arc::clone(&engine),
                dispatch: Arc::clone(&dispatch),
                answer_steers: Arc::clone(&answer_steers),
                reviewer_denials: Arc::clone(&ports.reviewer_denials),
                process_gone: Arc::clone(&ports.process_gone),
                session_relaunched: Arc::clone(&ports.session_relaunched),
                rate_limits: rate_limits.clone(),
                tasks: self.tasks.clone(),
            },
        ));
        let retries = Arc::new(CodexFasterModelRetries::new(
            CodexFasterModelRetryDependencies {
                slots: Arc::clone(&sessions.slots),
                run_routes: Arc::clone(&sessions.run_routes),
                run_start: Arc::clone(&run_start),
                dispatch: Arc::clone(&dispatch),
            },
        ));
        let run_control = Arc::new(CodexRunControl::new(CodexRunControlDependencies {
            helper_pauses: Arc::clone(&sessions.helper_pauses),
            slots: Arc::clone(&sessions.slots),
            config_forks: Arc::clone(&sessions.config_forks),
            run_routes: Arc::clone(&sessions.run_routes),
            run_start: Arc::clone(&run_start),
            retries: Arc::clone(&retries),
            attachments: Arc::clone(&self.attachments),
            dispatch: Arc::clone(&dispatch),
            run_pauses: Arc::clone(&ports.run_pauses),
            continued_messages: Arc::clone(&ports.continued_messages),
            tasks: self.tasks.clone(),
        }));
        let adoptions = Arc::new(CodexBindingAdoptions::default());
        let peer_delivery = Arc::new(CodexPeerDelivery::new(CodexPeerDeliveryDependencies {
            slots: Arc::clone(&sessions.slots),
            engine: Arc::clone(&engine),
            daemon_turn_bindings: Arc::clone(&daemon_turn_bindings),
            run_start: Arc::clone(&run_start),
            run_control: Arc::clone(&run_control),
            run_routes: Arc::clone(&sessions.run_routes),
            sent: Arc::clone(&peer_messages),
            readings: Arc::clone(&ports.session_message_readings),
            tasks: self.tasks.clone(),
        }));
        Ok(CodexDriverParts {
            voice_calls: calls,
            independent_agent,
            call_checks: Arc::clone(&sessions.call_checks),
            stopped_helpers: Arc::clone(&sessions.stopped_helpers),
            peer_delivery,
            peer_messages,
            model_windows: Arc::clone(&self.model_windows),
            runtime_bindings: Arc::clone(&self.runtime_bindings),
            ask_intake: CodexAskIntake {
                hand_off: Arc::clone(&hand_off),
                run_routes: Arc::clone(&sessions.run_routes),
            },
            side_questions: CodexSideQuestions::new(Arc::clone(&dispatch), self.tasks.clone()),
            goals: CodexSessionGoals::new(
                Arc::clone(&sessions.slots),
                Arc::clone(&sessions.config_forks),
                Arc::clone(&run_start),
                Arc::clone(&sessions.run_routes),
                Arc::clone(&engine),
                Arc::clone(&daemon_turn_bindings),
            ),
            controls: CodexSessionControls::new(Arc::clone(&sessions.slots)),
            rewind: CodexConversationRewind::new(
                Arc::clone(&sessions.slots),
                Arc::clone(&sessions.config_forks),
                Arc::clone(&run_start),
            ),
            calls: CodexSessionCallDependencies {
                forks: CodexForkDependencies {
                    delivery: Arc::clone(&delivery),
                    release: Arc::clone(&self.release),
                    bindings: Arc::clone(&self.runtime_bindings),
                    services: Arc::clone(&self.registry),
                    tool_server_route: Arc::clone(&ports.tool_server_route),
                    callback_tool_host: Arc::clone(&ports.callback_tool_host),
                    hook_tools: Arc::clone(&sessions.hook_tools),
                    reviewer_denials: Arc::clone(&ports.reviewer_denials),
                    pending_compactions: pending_compactions.clone(),
                    session_relaunched: Arc::clone(&ports.session_relaunched),
                },
                runs: CodexRunCallDependencies {
                    execution_postures: Arc::clone(&self.execution_postures),
                    run_routes: Arc::clone(&sessions.run_routes),
                    config_forks: Arc::clone(&sessions.config_forks),
                    adoptions: Arc::clone(&adoptions),
                    bindings: Arc::clone(&self.runtime_bindings),
                    disposal: Arc::new(CodexDriverEffects::new(Arc::clone(link))),
                },
            },
            self_started: CodexSelfStartedTurnDependencies {
                engine: Arc::clone(&engine),
                daemon_turn_bindings,
                delivery: Arc::clone(&delivery),
            },
            rate_limits,
            engine,
            ports: Arc::clone(ports),
            registry: Arc::clone(&self.registry),
            release: Arc::clone(&self.release),
            slots: Arc::clone(&sessions.slots),
            run_routes: Arc::clone(&sessions.run_routes),
            config_forks: Arc::clone(&sessions.config_forks),
            provider_commands: Arc::clone(&sessions.provider_commands),
            views: Arc::clone(&sessions.views),
            pending_compactions,
            delivery,
            hand_off,
            establishment,
            recovery,
            run_start,
            answer_steers,
            run_control,
            retries,
            adoptions,
            tasks: self.tasks.clone(),
            pricing: Arc::clone(&self.pricing),
        })
    }

    /// Hands an opened session to a task of its own, the only reader of its queue, which applies
    /// the frames its opening released first.
    fn spawn_session_task(&self, parts: &Arc<CodexDriverParts>, opened: CodexOpenedSession) {
        let CodexOpenedSession {
            record,
            receiver,
            routing,
            routed,
            context_start,
        } = opened;
        let independent = record
            .thread_settings
            .agent
            .is_some()
            .then(|| Arc::clone(&record.service));
        let intake = CodexSessionIntake::new(record, routing, Arc::clone(parts), context_start);
        self.tasks.spawn(intake.run(receiver, routed));
        if let Some(service) = independent
            && service.attached_sessions().is_empty()
        {
            self.read_rate_limits_once(parts, service);
        }
    }

    // Retire on every service before releasing the session claim. Only closing the
    // retired watches and their own directories can run alongside a later opening.
    fn forget_relayed_commands(&self, session_id: SessionId) -> impl Future<Output = ()> + use<> {
        let cleanups: Vec<_> = self
            .registry
            .lasting_services()
            .iter()
            .filter_map(|service| service.exec_relay())
            .map(|relay| relay.forget_commands(Some(session_id)))
            .collect();
        async move {
            for cleanup in cleanups {
                if let Err(error) = cleanup.await {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        %session_id,
                        "a closed codex session's relayed command channel could not be removed"
                    );
                }
            }
        }
    }

    // A standalone agent has no lead to apply usage notices. Read without opting in.
    fn read_rate_limits_once(
        &self,
        parts: &Arc<CodexDriverParts>,
        service: Arc<crate::service::supervisor::CodexService>,
    ) {
        let is_first = lock(&self.rate_limits_read).insert(service.id());
        if !is_first {
            return;
        }
        let parts = Arc::clone(parts);
        self.tasks.spawn(async move {
            if let Err(error) = parts.rate_limits.read(&service).await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "the codex account's rate limits could not be read after its service started"
                );
            }
        });
    }
}

/// The answerers every hooks entry's dispatch point asks, in order: a model's call to a hook tool
/// is refused before any other answerer reads it, a stopped helper's call is denied with its
/// stop's sentence, then the daemon's own checks answer.
pub(super) fn compose_hook_answerers(
    stopped_helpers: &Arc<CodexStoppedHelpers>,
    helper_pauses: &Arc<CodexRunPauses>,
    call_checks: &Arc<CodexCallChecks>,
) -> Vec<Arc<dyn CodexHookAnswerer>> {
    vec![
        Arc::new(CodexHookOnlyTools),
        Arc::clone(stopped_helpers) as _,
        Arc::clone(helper_pauses) as _,
        Arc::clone(call_checks) as _,
    ]
}

/// A failure the caller cannot act on beyond reporting it.
pub(crate) fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}

#[cfg(test)]
mod tests;
