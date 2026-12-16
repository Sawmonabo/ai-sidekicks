//! Builds the daemon's services and registers their socket methods before recovery.

use std::sync::Arc;

use crate::ipc::handlers::session::import::SessionImports;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_ipc::presence::PresenceRegister;
use sidekicks_ipc::registry::MethodRegistryBuilder;
use sidekicks_mcp::client::{McpClient, dispatch::McpToolDispatch};
use sidekicks_platforms::{
    TOOL_MEMORY_CAP_ENFORCEABLE, available_memory, physical_memory, read_process_peak_bytes,
};
use sidekicks_provider::port::run_pause::ContinuedMessages;
use sidekicks_provider::port::session_wake::SessionWaker;
use sidekicks_queue::memory_gate::{INGEST_WORKER_BYTES, MemoryGate, MemoryGateFigures};
use sidekicks_queue::provider_session::auto_memory::SessionInspector;
use sidekicks_queue::run_token_limit::RunTokenLimitReader;
use sidekicks_queue::service::answer_continue::HaltedRunRecord;
use sidekicks_session::agent_tree::controls::ChildRunControls;
use sidekicks_session::agent_tree::lookup::StoredAgentTreeLookup;
use sidekicks_session::attention::banner_launcher::BannerLauncher;
use sidekicks_session::attention::delivery::web_address::sender::{
    WebAddressSender, WebAddressSenderDependencies,
};
use sidekicks_session::attention::service::{AttentionService, AttentionServiceDependencies};
use sidekicks_session::changes::UnarchivedCreateListener;
use sidekicks_session::groups::service::SessionGroupService;
use sidekicks_session::interventions::service::InterventionService;
use sidekicks_session::run::held_tool_calls::StoredHeldToolCalls;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_workflow::packages::QUICK_THREAD_BYTES;
use sidekicks_workspace::clone::service::CloneAttachedListener;
use sidekicks_workspace::folder::list::FolderListService;
use sidekicks_workspace::machine_settings::MachineSettingsReader;
use sidekicks_workspace::project::list_feed::ProjectListFeed;
use sidekicks_workspace::project::service::{ProjectService, ProjectServiceDeps};
use sidekicks_workspace::repo::root_resolver::RepoRootResolver;

use crate::daemon::backup::methods::BackupMethodsDeps;
use crate::daemon::config_methods::ConfigMethodsDeps;
use crate::daemon::machine_settings::methods::{
    MachineSettingsMethodsDeps, machine_pattern_refusal,
};
use crate::daemon::process::method_inputs::clones::{CloneServiceStart, start_clone_service};
use crate::daemon::process::method_inputs::data::{DataMethodsStart, build_data_methods};
use crate::daemon::process::method_inputs::error::MethodInputsError;
use crate::daemon::process::method_inputs::mcp::{
    McpGovernanceStart, McpSignInStart, build_sign_ins, open_mcp_status,
};
use crate::daemon::process::method_inputs::plan_hand_off::build_plan_hand_off;
use crate::daemon::process::method_inputs::recovery::{
    RecoveryServiceStart, RecoveryServices, build_recovery_services,
};
use crate::daemon::process::method_inputs::wire_forms::filesystem_path;
use crate::daemon::process::method_inputs::worktree::{
    WorktreeServiceStart, WorktreeServices, build_worktree_services,
};
use crate::daemon::process::method_tables::{MethodTableServices, register_method_tables};
use crate::daemon::process::provider_accounts::{
    ProviderAccountPlaneStart, build_provider_account_plane,
};
use crate::daemon::process::provider_port::{ProviderPortStart, build_provider_port};
use crate::daemon::process::providers::{
    DriverPortOwners, compose_session_inbox_addresses, native_session_places, register_driver_ports,
};
use crate::daemon::process::session_services::{SessionServiceStart, build_session_services};
use crate::daemon::process::shell_table::{ShellTableStart, build_shell_table};
use crate::daemon::process::workspace_services::{
    ExecutionRootStart, WorkspaceServiceStart, build_execution_root_services,
    build_workspace_services,
};
use crate::daemon::process_tree_usage::ProcessTreeUsageReader;
use crate::daemon::status_methods::StatusMethodsDeps;
use crate::ipc::handlers::agent::command::CommandMethodSources;
use crate::ipc::handlers::approval::ApprovalMethodSources;
use crate::ipc::handlers::driver::DriverMethodSources;
use crate::ipc::handlers::mcp::McpMethodSources;
use crate::ipc::handlers::repo::diff::register_git_diff;
use crate::ipc::handlers::run::control::RunControlServices;
use crate::ipc::handlers::run::queue::RunQueueMethods;
use crate::ipc::handlers::session::controls::SessionControlMethods;
use crate::ipc::handlers::session::fork::ParentResume;
use crate::ipc::handlers::session::mcp_servers::McpServerMethods;
use crate::ipc::handlers::session::restore::RestoreMethods;
use crate::ipc::handlers::session::search::SessionSearchMethods;
use crate::ipc::handlers::session::snapshots::SessionSnapshotSources;
use crate::observability::diagnostic_buckets::recorders::{
    provider_messages_folder, raw_message_recorder, tool_trace_recorder,
};
use crate::orchestration::goal_service::SessionGoals;
use crate::orchestration::workflow::prepare_workflows;
use sidekicks_session::create::fork::SessionForks;
use sidekicks_workspace::managed::watermark::{
    ManagedWritesWatermarkFile, managed_writes_watermark_path,
};

mod agent_switches;
mod clones;
mod cloud;
mod data;
pub(crate) mod error;
pub(crate) mod mcp;
mod plan_hand_off;
mod recovery;
mod services;
mod skills;
pub(crate) mod wire_forms;
mod worktree;

pub(crate) use services::{MethodInputs, MethodInputsStart};

/// Builds and registers the socket methods, reporting any service that could not start.
pub(crate) async fn register_method_inputs(
    builder: &mut MethodRegistryBuilder,
    page_host: Arc<crate::ipc::local_gateway::page_host::PageHostRole>,
    start: MethodInputsStart<'_>,
) -> Result<MethodInputs, MethodInputsError> {
    let physical_memory_bytes = physical_memory();
    let browser = Arc::new(sidekicks_browser::host::Browser::new(
        Arc::clone(&page_host),
        sidekicks_browser::headless::Launch {
            folder: start.data_folder.join("browser"),
            headroom: sidekicks_queue::memory_gate::headroom_bytes(physical_memory_bytes),
            spawner: start.spawner.clone(),
            environment: start.base_environment.clone(),
            settings: start
                .settings
                .watch()
                .await
                .map_err(|error| MethodInputsError::WorkflowEngine(Box::new(error)))?,
            stop: start.work_stop.clone(),
        },
        Arc::clone(&start.database.pool),
        Arc::clone(&start.database.writer),
    ));
    crate::ipc::handlers::preview::register(
        builder,
        Arc::clone(&browser),
        page_host,
        start.data_folder.join("preview-staging"),
    )?;
    let launch_workflows = prepare_workflows(&start, browser.clone());

    let cloud = cloud::CloudStart::new(&start)?;
    let MethodInputsStart {
        database,
        repo,
        providers,
        artifacts,
        machine,
        machine_device_id,
        scheduler,
        search_index,
        session_directory,
        clock,
        spawner,
        git,
        base_environment,
        shell_lines,
        authorizer,
        secret_items,
        machine_identity,
        settings,
        configuration,
        backups,
        bun,
        list_feed,
        plan_holds,
        orphan_guard,
        copier,
        home_folder,
        data_folder,
        run_folder,
        daemon_program,
        process_identity,
        version,
        started_at,
        process_state,
        in_flight,
        accept_stop,
        stop_intent,
        stop_work,
        close_data_folder,
        work_stop,
    } = start;
    let wake_helper_spawner = spawner.clone();
    let resource_copy_spawner = spawner.clone();
    let presence = Arc::new(PresenceRegister::default());
    let reads = Arc::clone(&database.pool);
    let writer = Arc::clone(&database.writer);
    register_git_diff(
        builder,
        git.clone(),
        Arc::clone(&reads),
        Arc::clone(&repo.snapshots),
        data_folder.to_path_buf(),
    )?;
    let read_damaged_from_sequence = Arc::clone(&database.read_damaged_from_sequence);
    let budget = Arc::new(
        crate::orchestration::budget_accountant::BudgetAccountant::new(
            Arc::clone(&reads),
            configuration.follow(),
            Arc::clone(&read_damaged_from_sequence),
        ),
    );
    crate::ipc::handlers::session::budget::register(builder, Arc::clone(&budget))?;
    let registry = Arc::clone(&providers.registry);
    let settings_reader: Arc<dyn MachineSettingsReader> = Arc::clone(&settings) as _;
    let epochs = Arc::clone(&providers.epochs);
    let binding_cursors = Arc::clone(&providers.binding_cursors);
    let mcp = open_mcp_status(&writer, &reads).await;
    let port = build_provider_port(ProviderPortStart {
        homes: sidekicks_provider::wsl::DistributionHomes::new(
            spawner.clone(),
            Arc::clone(&writer),
        ),
        registry: Arc::downgrade(&registry),
        reads: Arc::clone(&reads),
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        binding_cursors: Arc::clone(&binding_cursors),
        git: git.clone(),
        settings: Arc::clone(&settings_reader),
        plan_holds: plan_holds.as_ref(),
        ports: &providers.ports,
        mcp_status: Arc::clone(&mcp.status),
        mcp_attribution: Arc::clone(&mcp.attribution),
        mcp_tool_servers: Arc::clone(&mcp.session_tool_servers),
        find_descriptor: Arc::clone(&providers.find_descriptor),
        folder_health: Arc::clone(&repo.mount_health) as _,
        git_folder_sweep: Arc::clone(&providers.git_folder_sweep),
    })?;
    let mcp_inventory = mcp.build_governance(&McpGovernanceStart {
        providers: &registry,
        projects: &port.project_records,
        reads: &reads,
    });
    mcp.session_tool_servers
        .register_inventory(Arc::clone(&mcp_inventory))?;
    let WorktreeServices {
        setup: worktree_setup,
        live_run_folders,
        creator: worktree_creator,
    } = build_worktree_services(WorktreeServiceStart {
        reads: &reads,
        writer: &writer,
        repo,
        records: &port.project_records,
        settings: &settings_reader,
        base_environment: &base_environment,
        reserved_names: &providers.reserved_names,
        git: git.clone(),
        spawner: spawner.clone(),
    });
    let checkout_lock = Arc::clone(&repo.checkout_lock);
    let preparation_lock = Arc::new(KeyedLock::new());
    let attention = Arc::new(AttentionService::new(AttentionServiceDependencies {
        writer: Arc::clone(&writer),
        pool: Arc::clone(&reads),
        changes: database.attention_changes.clone(),
        settings: Arc::clone(&settings_reader),
        presence: Arc::clone(&presence),
        launcher: Arc::new(BannerLauncher::new(Arc::new(spawner.clone()))),
        machine_device_id: machine_device_id.clone(),
        scheduler: Arc::clone(&scheduler),
        find_descriptor: Arc::clone(&providers.find_descriptor),
    }));
    let web_address_sender = Arc::new(WebAddressSender::new(WebAddressSenderDependencies {
        writer: Arc::clone(&writer),
        pool: Arc::clone(&reads),
        changes: database.attention_changes.clone(),
        settings: Arc::clone(&settings_reader),
        keychain: Arc::new(secret_items.keychain(KeychainService::DeliverySecrets)),
        scheduler: Arc::clone(&scheduler),
        clock: Arc::clone(&clock),
    }));
    let project_list_feed = Arc::new(ProjectListFeed::new(
        Arc::clone(&port.project_records),
        &database.followers,
    ));
    let roots = build_execution_root_services(ExecutionRootStart {
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        event_log: Arc::clone(&database.event_log),
        git: git.clone(),
        repo,
        creator: Arc::clone(&worktree_creator),
        setup: Arc::clone(&worktree_setup),
        live_run_folders,
        checkout_lock,
        preparation_lock: Arc::clone(&preparation_lock),
        project_list_feed: Arc::clone(&project_list_feed),
        data_folder: data_folder.to_path_buf(),
    });
    let token_limits = PortRegistration::new("run token limits");
    token_limits.register(Arc::clone(&configuration) as Arc<dyn RunTokenLimitReader>)?;
    let session = build_session_services(SessionServiceStart {
        resumed_runs: port.resumed_runs,
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        event_log: Arc::clone(&database.event_log),
        followers: Arc::clone(&database.followers),
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        providers: Arc::clone(&registry),
        execution_postures: Arc::clone(&providers.execution_postures),
        execution_root_gate: Arc::clone(&roots.gate) as _,
        binding_cursors,
        epochs,
        compose_opening: port.compose_opening,
        read_git_folder: port.read_git_folder,
        processes: Arc::clone(&providers.processes) as _,
        memory_gate: Arc::new(MemoryGate::new(
            MemoryGateFigures {
                physical_memory_bytes,
                quick_thread_bytes: QUICK_THREAD_BYTES,
                ingest_worker_bytes: INGEST_WORKER_BYTES,
            },
            Arc::new(available_memory),
            Arc::new(read_process_peak_bytes),
        )),
        machine: machine.clone(),
        machine_device_id: machine_device_id.clone(),
        shell_lines,
        background_work: Arc::clone(&providers.background_work),
        authorizer,
        data_folder: data_folder.to_path_buf(),
        working_folders: Arc::clone(&repo.folder_watch),
        git: git.clone(),
        mount_health: Arc::clone(&repo.mount_health),
        preparation_lock,
        snapshots: Arc::clone(&repo.snapshots),
        command_captures: Arc::clone(&repo.command_captures),
        packing: Arc::clone(&repo.packing),
        list_feed: Arc::clone(&list_feed),
        plan_holds,
        payloads: Arc::clone(&artifacts.payloads),
        publisher: Arc::clone(&artifacts.publisher),
        attachments: Arc::clone(&artifacts.attachments),
        spool_folder: artifacts.spool_folder.clone(),
        occupancy: repo.occupancy.clone(),
        workspace_writes: repo
            .workspace_writes
            .take()
            .expect("the start takes the chats' writes once"),
        // The one keeper of the instant the chats' write watch walks from at the next start.
        managed_writes_watermark: Arc::new(ManagedWritesWatermarkFile {
            path: managed_writes_watermark_path(home_folder),
        }),
        clock: Arc::clone(&clock),
        spawner,
        daemon_program: daemon_program.to_path_buf(),
        provider_accounts: Arc::clone(&providers.ports.provider_accounts),
        token_limits: Arc::new(token_limits),
        halted_runs: Arc::clone(&database.status) as Arc<dyn HaltedRunRecord>,
        scheduler: Arc::clone(&scheduler),
        mcp_status: Arc::clone(&mcp.status),
        mcp_first_observations: mcp.first_observations,
        stop: work_stop.clone(),
    })?;
    let mcp_client = Arc::new(McpClient::new(
        Arc::clone(&providers.ports.questions),
        version.clone(),
    )?);
    let mcp_dispatch = Arc::new(McpToolDispatch::new(Arc::clone(&writer)));
    let tool_caller = sidekicks_mcp::client::dispatch::workflow_step::McpStepToolCaller::new(
        Arc::clone(&mcp_client),
        Arc::clone(&mcp_dispatch),
    );
    browser.attach_log(Arc::clone(&session.appender));
    crate::ipc::handlers::repo::actions::register(
        builder,
        git.clone(),
        Arc::clone(&reads),
        Arc::clone(&session.appender),
    )?;
    let mcp_sign_ins = build_sign_ins(&McpSignInStart {
        providers: &registry,
        inventory: &mcp_inventory,
        board: &mcp.board,
        provider_accounts: &providers.ports.provider_accounts,
        settings: &settings_reader,
        projects: &port.project_records,
        secret_items: &secret_items,
        writer: &writer,
        reads: &reads,
        appender: &session.appender,
    })
    .map_err(MethodInputsError::McpSignInPools)?;
    let workflows = launch_workflows(
        &session,
        Arc::clone(&roots.gate) as _,
        tool_caller.for_workflows(
            Arc::clone(&mcp_inventory),
            Arc::clone(&reads),
            Arc::clone(&mcp_sign_ins.service),
            resource_copy_spawner.clone(),
            base_environment.clone(),
        ),
    )
    .map_err(MethodInputsError::WorkflowEngine)?;
    let accounts = build_provider_account_plane(ProviderAccountPlaneStart {
        project_changes: repo.mounts.attach_notice().subscribe(),
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        data_folder,
        provider_tokens: Arc::new(secret_items.keychain(KeychainService::ProviderTokens)),
        providers: Arc::clone(&registry),
        usage: Arc::clone(&session.usage),
        binding_cursors: Arc::clone(&session.binding_cursors),
        scheduler: Arc::clone(&scheduler),
        clock,
        machine_device_id: machine_device_id.clone(),
        spawner: wake_helper_spawner,
        daemon_program,
        provider_sessions: Arc::clone(&session.provider_sessions),
        appender: Arc::clone(&session.appender),
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        request_held: Arc::clone(&providers.ports.request_held),
        find_descriptor: Arc::clone(&providers.find_descriptor),
        daemon_started_at: WireInstant::from_timestamp(started_at)
            .expect("the clock reads after year 0000"),
    })
    .await;
    let skills = skills::start(
        resource_copy_spawner.clone(),
        Arc::clone(&settings_reader),
        database,
        providers,
        Arc::clone(&port.project_records),
        repo,
        &accounts,
        home_folder,
        work_stop.clone(),
    )
    .await?;
    let definitions = crate::ipc::handlers::agent::definition::DefinitionMethods {
        registry: sidekicks_agent::definition::registry::DefinitionRegistry::start(
            Arc::clone(&skills),
            Arc::clone(&reads),
            Arc::clone(&database.writer),
            data_folder.to_path_buf(),
            work_stop.clone(),
        )
        .await
        .map_err(MethodInputsError::Definitions)?,
        reads: Arc::clone(&reads),
        kinds: workflows.engine.kinds().kinds,
    };
    session
        .queue
        .admission()
        .register_spend_hold(Arc::clone(&budget) as _)?;
    let limits = crate::orchestration::budget_accountant::limits::LimitChanges::listen(
        Arc::clone(&budget),
        Arc::clone(&writer),
        Arc::clone(&session.engine),
        Arc::clone(&session.queue),
        Arc::clone(&session.appender),
        &database.followers,
    );
    crate::ipc::handlers::session::limits::register(builder, limits)?;
    let switches = agent_switches::register_switches(
        database,
        &session,
        Arc::clone(&accounts.reader),
        Arc::clone(&registry),
        Arc::clone(&settings),
        data_folder,
        git.clone(),
    )?;
    providers
        .ports
        .binding_reports
        .register(Arc::new(switches.agent_changes.clone()))?;
    // Before the drivers' ports, the socket and the recovery pass, so every session open now is
    // held before a driver can publish for it and no create or close races the read.
    session.open_sessions.take_in_stored(&reads).await?;
    registry
        .agent_hooks
        .register(Arc::new(crate::provider_hook::handlers::HookServices {
            providers: Arc::downgrade(&registry),
            accounts: Arc::clone(&accounts.starts),
            pool: Arc::clone(&reads),
            tools: tool_caller,
            http: sidekicks_std::outbound_http::KeptOutboundClient::new(1),
            spawner: resource_copy_spawner.clone(),
            records: Arc::clone(&orphan_guard) as _,
            stop: work_stop,
        }))?;
    let session_places = native_session_places(&base_environment);
    register_driver_ports(
        &providers.ports,
        DriverPortOwners {
            provider_accounts: accounts.reader,
            provider_account_registry: accounts.registry,
            session_account_moves: accounts.account_move_record,
            account_home_lock: accounts.home_lock,
            run_engine: Arc::clone(&session.engine),
            inbound_dispatch: Arc::clone(&session.inbound_dispatch),
            queue_admission: session.queue.admission(),
            queue_delivery: session.queue.delivery(),
            session_titles: Arc::clone(&session.changes) as _,
            process_gone: session.queue.process_gone_listener(),
            continue_given_back: session.queue.continue_given_back_listener(),
            lead_free_runner: session.queue.lead_free_runner(),
            permission_asks: Arc::clone(&session.approvals.asks),
            questions: Arc::clone(&session.questions),
            server_prompts: Arc::clone(&mcp_client) as _,
            plans: Arc::clone(&session.plans),
            reviewer_denials: Arc::clone(&session.approvals.denials),
            writer: Arc::clone(&writer),
            approval_rules: Arc::clone(&session.approvals.rules),
            session_places: Arc::clone(&session_places),
            repository_resolver: RepoRootResolver::new(git.clone()),
            run_pauses: Arc::clone(&session.pauses),
            usage: Arc::clone(&session.usage),
            running_commands: Arc::clone(&session.running_commands),
            edit_checkpoints: Arc::clone(&session.edit_checkpoints),
            command_windows: Arc::clone(&session.command_windows),
            turn_readings: Arc::clone(&session.turn_readings),
            context_readings: Arc::clone(&session.context_readings),
            tool_call_statuses: Arc::clone(&session.tool_call_statuses),
            held_tool_calls: Arc::new(StoredHeldToolCalls::new(Arc::clone(&reads))),
            agent_tree_lookup: Arc::new(StoredAgentTreeLookup::new(Arc::clone(&reads))),
            idle_sleep: Arc::clone(&session.idle_sleep),
            provider_sessions: Arc::clone(&session.provider_sessions),
            bun_program: bun,
            raw_provider_messages: Arc::new(raw_message_recorder(data_folder, &configuration)),
            tool_traces: Arc::new(tool_trace_recorder(data_folder, &configuration)),
            chat_versions: Arc::clone(&session.chat_versions),
        },
    )?;
    mcp_sign_ins.service.start_signed_in_seed();
    let shells = Arc::new(
        build_shell_table(ShellTableStart {
            terminals: Arc::clone(&session.terminals),
            machine_device_id: machine_device_id.clone(),
            reads: Arc::clone(&reads),
            appender: Arc::clone(&session.appender),
            settings: Arc::clone(&settings),
            base_environment,
            providers,
            run_folder: run_folder.folder_path.clone(),
            orphan_guard,
            daemon_program: daemon_program.to_path_buf(),
            release_version: version.clone(),
        })
        .await?,
    );
    let driver_set_names = providers.reserved_names.names().to_vec();
    let projects = Arc::new(ProjectService::new(ProjectServiceDeps {
        writer: Arc::clone(&writer),
        records: Arc::clone(&port.project_records),
        mounts: Arc::clone(&repo.mounts),
        sessions: Arc::clone(&session.changes) as _,
        git: git.clone(),
        settings: Arc::clone(&settings_reader),
        driver_set_names: driver_set_names.clone(),
        worktrees_folder: repo.worktrees_folder.clone(),
        list_feed: Arc::clone(&project_list_feed),
    }));
    let workspace = build_workspace_services(WorkspaceServiceStart {
        reads: Arc::clone(&reads),
        writer: Arc::clone(&writer),
        event_log: Arc::clone(&database.event_log),
        git: git.clone(),
        repo,
        roots: &roots,
        creator: Arc::clone(&worktree_creator),
        setup: Arc::clone(&worktree_setup),
        shells: Arc::clone(&shells),
        appender: Arc::clone(&session.appender),
        providers: Arc::clone(&registry),
        settings: Arc::clone(&settings_reader),
        changes: Arc::clone(&session.changes),
        projects: Arc::clone(&projects),
        records: Arc::clone(&port.project_records),
        project_list_feed: Arc::clone(&project_list_feed),
        scheduler: Arc::clone(&scheduler),
    });
    workflows.register(builder, providers, &workspace, &session)?;
    let clone_attached = Arc::new(PortRegistration::new("clone attached"));
    clone_attached.register(Arc::clone(&workspace.creation) as Arc<dyn CloneAttachedListener>)?;
    session
        .changes
        .unarchived_creates()
        .register(Arc::clone(&workspace.creation) as Arc<dyn UnarchivedCreateListener>)?;
    let plan_hand_off = build_plan_hand_off(
        &session,
        &workspace.creation,
        &reads,
        &read_damaged_from_sequence,
        providers,
        data_folder,
    );
    let clones = start_clone_service(CloneServiceStart {
        repo,
        projects: &projects,
        records: &port.project_records,
        reads: &reads,
        writer: &writer,
        settings: &settings_reader,
        home_folder,
        git: git.clone(),
        clone_attached,
    })
    .await;
    let imports = SessionImports::new(&workspace.creation, &projects, &registry, &reads, &writer);
    let RecoveryServices {
        decisions,
        stored,
        recovery,
        restart_settle,
    } = build_recovery_services(RecoveryServiceStart {
        database,
        reads: &reads,
        writer,
        session: &session,
        repo,
        providers,
        registry: &registry,
        artifacts,
        shells: &shells,
        mcp_client: &mcp_client,
        project_list_feed: &project_list_feed,
        machine_id: machine.machine_id,
        configuration: &configuration,
        scheduler: &scheduler,
        backups: &backups,
        in_flight,
        accept_stop: &accept_stop,
        data_folder,
        copier,
        stop_intent,
        mcp_dispatch,
    })?;
    let cloud = cloud.register(builder, &session, &workspace, &worktree_creator, &imports)?;
    let driver_methods = Arc::new(DriverMethodSources {
        pool: Arc::clone(&reads),
        providers: Arc::clone(&registry),
        directory: session_directory,
        read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
        price_list: Arc::clone(&providers.ports.price_list),
    });
    use crate::ipc::handlers::driver::rules;
    rules::register(
        builder,
        rules::RuleMethods {
            providers: Arc::clone(&registry),
            accounts: Arc::clone(&accounts.methods.accounts),
            projects: Arc::clone(&port.project_records),
            postures: Arc::clone(&providers.execution_postures),
            installations: Arc::clone(&providers.installations),
            spawner: resource_copy_spawner.clone(),
        },
    )?;
    crate::ipc::handlers::repo::generate::register(
        builder,
        git.clone(),
        Arc::clone(&driver_methods),
        Arc::clone(&settings),
        accounts.starts,
    )?;
    let voice = Arc::new(crate::ipc::handlers::voice::VoiceMethods {
        sources: Arc::clone(&driver_methods),
        activity: Arc::clone(&session.changes.voice),
        transitions: Arc::clone(session.changes.transition_lock()),
        git: git.clone(),
        sleep: Arc::clone(&session.idle_sleep),
        settings: Arc::clone(&settings),
        accounts: Arc::clone(&providers.ports.provider_accounts),
        observer: Arc::clone(&accounts.methods.observer),
        appender: Arc::clone(&session.appender),
        writer: Arc::clone(&database.writer),
    });
    voice
        .settle_previous()
        .await
        .map_err(MethodInputsError::Voice)?;
    crate::ipc::handlers::voice::register(builder, voice)?;
    let continued: Arc<dyn ContinuedMessages> = Arc::new(session.queue.delivery());
    let data = build_data_methods(DataMethodsStart {
        reads: &reads,
        read_damaged_from_sequence: &read_damaged_from_sequence,
        payloads: &artifacts.payloads,
        data_folder,
        providers: &registry,
        find_descriptor: &providers.find_descriptor,
        accounts: &accounts.methods,
        secret_items: Arc::clone(&secret_items),
        stop_work,
        close_data_folder,
        accept_stop,
    });
    let files = session.checkpoint_files(&reads, data_folder, repo);
    register_method_tables(
        builder,
        MethodTableServices {
            status: StatusMethodsDeps {
                spawner: resource_copy_spawner.clone(),
                process_identity,
                read_process_state: Arc::new(move || process_state.read()),
                recovery: Arc::clone(&database.status),
                reads: Arc::clone(&reads),
                version,
                transport_endpoint: BoundedText::new(
                    run_folder.socket_path.to_string_lossy().into_owned(),
                )
                .ok_or_else(|| MethodInputsError::SocketPathText {
                    path: run_folder.socket_path.clone(),
                })?,
                data_directory: filesystem_path(data_folder)?,
                started_at,
                usage_reader: Arc::new(ProcessTreeUsageReader::new()),
                secret_items,
                machine_identity,
                accounts: Arc::clone(&accounts.methods.accounts),
                wake_helper: accounts.methods.wake_helper.clone(),
            },
            lifecycle: stored.lifecycle,
            retention: stored.retention,
            backups: BackupMethodsDeps { backups, scheduler },
            config: ConfigMethodsDeps {
                configuration,
                tool_memory_cap_enforceable: TOOL_MEMORY_CAP_ENFORCEABLE,
                provider_messages_path: filesystem_path(&provider_messages_folder(data_folder))?,
            },
            machine_settings: MachineSettingsMethodsDeps {
                spawner: resource_copy_spawner.clone(),
                settings_file: Arc::clone(&settings),
                driver_set_names,
                find_branch_pattern_refusal: machine_pattern_refusal(Arc::clone(&projects)),
            },
            data,
            data_folder: data_folder.to_path_buf(),
            driver_methods: Arc::clone(&driver_methods),
            approval_methods: Arc::new(ApprovalMethodSources {
                pool: Arc::clone(&reads),
                permission_asks: Arc::clone(&session.approvals.asks),
                rules: Arc::clone(&session.approvals.rules),
                reviewer_denials: Arc::clone(&session.approvals.denials),
                queue: Arc::clone(&session.queue),
            }),
            definitions,
            switches: Arc::clone(&switches),
            run_control: RunControlServices {
                queue: Arc::clone(&session.queue),
                recovery: Arc::new(crate::ipc::handlers::run::recovery::RunRecovery {
                    decisions,
                    switches: Arc::clone(&switches),
                    admission: session.queue.admission(),
                    undo: Arc::clone(&session.undo),
                    files: Arc::clone(&files),
                }),
                interventions: Arc::clone(&session.interventions),
                pauses: Arc::clone(&session.pauses),
                choices: Arc::clone(&session.choices),
                continued: Arc::clone(&continued),
            },
            child_run_controls: Arc::new(ChildRunControls::new(
                Arc::clone(&reads),
                Arc::clone(&registry),
                InterventionService::clone(&session.interventions),
                Arc::clone(&session.pauses),
                continued,
                Arc::clone(&session.appender),
                Arc::clone(&read_damaged_from_sequence),
            )),
            command_methods: Arc::new(CommandMethodSources {
                pool: Arc::clone(&reads),
                running: Arc::clone(&session.running_commands),
                providers: Arc::clone(&registry),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
            }),
            turn_readings: Arc::clone(&session.turn_readings),
            tool_call_statuses: Arc::clone(&session.tool_call_statuses),
            context_readings: Arc::clone(&session.context_readings),
            providers: Arc::clone(&registry),
            installations: Arc::clone(&providers.installations),
            run_queue: RunQueueMethods {
                queue: Arc::clone(&session.queue),
                log: Arc::clone(&database.event_log),
                pool: Arc::clone(&reads),
                signals: Arc::clone(&session.signals),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
                attachments: Arc::clone(&artifacts.attachments) as _,
            },
            event_log: Arc::clone(&database.event_log),
            mcp_methods: McpMethodSources {
                log: Arc::clone(&database.event_log),
                board: mcp.board,
                inventory: Arc::clone(&mcp_inventory),
                mutations: Arc::clone(&mcp_sign_ins.mutations),
                sign_ins: mcp_sign_ins.commands,
            },
            run_safety_holds: Arc::clone(&session.run_safety_holds),
            sessions: Arc::clone(&session.sessions),
            drafts: Arc::clone(&session.drafts),
            browser: Arc::clone(&browser),
            staged_attachments: Arc::clone(&artifacts.staged_attachments),
            inbox_addresses: Arc::new(compose_session_inbox_addresses(&registry, &session_places)?),
            machine_device_id,
            tags: Arc::clone(&session.tags),
            session_groups: Arc::new(SessionGroupService::new(
                Arc::clone(&database.writer),
                list_feed,
            )),
            links: Arc::clone(&session.links),
            related_ranking: Arc::clone(&session.related_ranking),
            imports,
            list_feed: Arc::clone(&session.list_feed),
            questions: Arc::clone(&session.questions),
            approvals: Arc::clone(&session.approvals.service),
            damaged_history: stored.damaged_history,
            highlighter: Arc::clone(&session.highlighter),
            shells: Arc::clone(&shells),
            session_changes: Arc::clone(&session.changes),
            mcp_client: Arc::clone(&mcp_client),
            review_notes: Arc::clone(&repo.review_notes),
            forks: Arc::new(SessionForks {
                creation: Arc::clone(&workspace.creation),
                resume: Arc::new(ParentResume(Arc::clone(&session.provider_sessions))),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
                creator: Arc::clone(&worktree_creator),
                git: git.clone(),
                files: Arc::clone(&files),
            }),
            restore: RestoreMethods {
                undo: Arc::clone(&session.undo),
                files,
            },
            session_snapshots: SessionSnapshotSources {
                reads: Arc::clone(&reads),
                read_damaged_from_sequence: Arc::clone(&read_damaged_from_sequence),
            },
            session_search: SessionSearchMethods {
                index: search_index,
                files: Arc::clone(&session.file_search),
                read_damaged_from_sequence,
            },
            mcp_servers: McpServerMethods {
                sources: Arc::clone(&driver_methods),
                statuses: mcp.status,
                client: Arc::clone(&mcp_client),
                spawner: resource_copy_spawner,
                followers: Arc::clone(&database.followers),
                tool_servers: Arc::clone(&mcp.session_tool_servers),
                writer: Arc::clone(&database.writer),
            },
            session_goals: Arc::new(SessionGoals {
                read_damaged_from_sequence: Arc::clone(&database.read_damaged_from_sequence),
                pool: Arc::clone(&reads),
                providers: Arc::clone(&registry),
                session_wakes: Arc::clone(&session.idle_sleep) as Arc<dyn SessionWaker>,
            }),
            session_controls: SessionControlMethods {
                sources: driver_methods,
                provider_sessions: Arc::clone(&session.provider_sessions),
                run_queue: Arc::clone(&session.queue),
                binding_cursors: Arc::clone(&session.binding_cursors),
            },
            session_inspector: Arc::new(SessionInspector {
                sessions: Arc::clone(&session.provider_sessions),
                accounts: Arc::clone(&providers.ports.provider_accounts),
                folders: Arc::clone(&providers.ports.spawn_contexts),
                writer: Arc::clone(&database.writer),
            }),
            session_max_steps: Arc::clone(&database.writer),
            git_hosts: crate::ipc::handlers::repo::hosting::GitHosts {
                git: git.clone(),
                reads: Arc::clone(&reads),
                writer: Arc::clone(&database.writer),
            },
            branches: Arc::clone(&repo.branches),
            skills,
            working_folders: Arc::clone(&repo.folder_watch),
            projects,
            project_list_feed: Arc::clone(&project_list_feed),
            clones: clones.clone(),
            machine_folders: (
                Arc::new(FolderListService::new(home_folder.to_path_buf(), git)),
                Arc::clone(&reads),
            ),
            presence: Arc::clone(&presence),
            attention: Arc::clone(&attention),
            web_address_sender: Arc::clone(&web_address_sender),
            repo_mounts: workspace.repo_mounts,
            workspaces: roots.workspaces,
            execution_roots: roots.execution_roots,
            worktree_methods: workspace.worktree_methods,
            session_creation: workspace.creation,
            session_conversion: workspace.conversion,
            session_working_folders: roots.session_working_folders,
            machine_settings_file: settings,
            provider_accounts: accounts.methods,
        },
    )?;
    Ok(MethodInputs {
        browser: Arc::new(crate::agent_tools::browser::SessionBrowser(browser)),
        cloud,
        switches,
        session,
        workflows,
        recovery,
        restart_settle,
        project_list_feed,
        clones: clones.ok(),
        worktree_setup,
        worktree_creator,
        shells,
        presence,
        attention,
        web_address_sender,
        workspace_work: workspace.work,
        plan_hand_off,
        mcp_inventory,
        mcp_mutations: mcp_sign_ins.mutations,
        mcp_sign_ins: mcp_sign_ins.service,
        mcp_owed_sign_outs: mcp_sign_ins.owed_sign_outs,
        provider_accounts: accounts.observation,
        mcp_client,
        offered_session_tools: port.offered_session_tools,
    })
}
