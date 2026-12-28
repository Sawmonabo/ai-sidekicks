//! Driver callbacks must see the same session services as the public methods and recovery.

use std::sync::Arc;

use sidekicks_mcp::client::McpClient;
use sidekicks_mcp::client::dispatch::workflow_step::McpStepToolCaller;
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::ports::SessionPlace;
use sidekicks_session::agent_tree::lookup::StoredAgentTreeLookup;
use sidekicks_session::run::held_tool_calls::StoredHeldToolCalls;
use sidekicks_shell::orphan::guard::OrphanGuard;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::repo::root_resolver::RepoRootResolver;
use tokio_util::sync::CancellationToken;

use crate::daemon::bun::BunInstall;
use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::provider_accounts::ProviderAccountPlane;
use crate::daemon::process::providers::{DriverPortOwners, Providers, register_driver_ports};
use crate::daemon::process::session_services::SessionServices;
use crate::observability::diagnostic_buckets::recorders::{
    raw_message_recorder, tool_trace_recorder,
};

/// Services needed before the first call into a driver.
pub(super) struct DriverStart<'a> {
    pub(super) tools: McpStepToolCaller,
    pub(super) spawner: Spawner,
    pub(super) orphan_guard: Arc<OrphanGuard>,
    pub(super) stop: CancellationToken,
    pub(super) providers: &'a Providers,
    pub(super) accounts: &'a ProviderAccountPlane,
    pub(super) session: &'a SessionServices,
    pub(super) database: &'a DatabaseFile,
    pub(super) mcp_client: &'a Arc<McpClient>,
    pub(super) session_places: Arc<[SessionPlace]>,
    pub(super) git: GitRunner,
    pub(super) bun: Arc<BunInstall>,
    pub(super) storage: &'a RemovalRoot,
    pub(super) configuration: &'a ConfigurationStore,
}

/// Attach the live owners or fail if a port already has one.
pub(super) fn register(start: DriverStart<'_>) -> Result<(), PortRegistrationError> {
    let DriverStart {
        tools,
        spawner,
        orphan_guard,
        stop,
        providers,
        accounts,
        session,
        database,
        mcp_client,
        session_places,
        git,
        bun,
        storage,
        configuration,
    } = start;
    providers.registry.agent_hooks.register(Arc::new(
        crate::provider_hook::handlers::HookServices {
            providers: Arc::downgrade(&providers.registry),
            accounts: Arc::clone(&accounts.starts),
            pool: Arc::clone(&database.pool),
            tools,
            http: sidekicks_std::outbound_http::KeptOutboundClient::new(1)
                .single_attempt(crate::provider_hook::handlers::DEFAULT_TIMEOUT),
            spawner,
            records: orphan_guard,
            stop,
        },
    ))?;
    register_driver_ports(
        &providers.ports,
        DriverPortOwners {
            provider_accounts: Arc::clone(&accounts.reader),
            provider_account_registry: Arc::clone(&accounts.registry),
            session_account_moves: accounts.account_move_record.clone(),
            account_home_lock: Arc::clone(&accounts.home_lock),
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
            server_prompts: Arc::clone(mcp_client) as _,
            plans: Arc::clone(&session.plans),
            reviewer_denials: Arc::clone(&session.approvals.denials),
            writer: Arc::clone(&database.writer),
            approval_rules: Arc::clone(&session.approvals.rules),
            session_places,
            repository_resolver: RepoRootResolver::new(git),
            run_pauses: Arc::clone(&session.pauses),
            usage: Arc::clone(&session.usage),
            running_commands: Arc::clone(&session.running_commands),
            edit_checkpoints: Arc::clone(&session.edit_checkpoints),
            command_windows: Arc::clone(&session.command_windows),
            turn_readings: Arc::clone(&session.turn_readings),
            context_readings: Arc::clone(&session.context_readings),
            tool_call_statuses: Arc::clone(&session.tool_call_statuses),
            held_tool_calls: Arc::new(StoredHeldToolCalls::new(Arc::clone(&database.pool))),
            agent_tree_lookup: Arc::new(StoredAgentTreeLookup::new(Arc::clone(&database.pool))),
            idle_sleep: Arc::clone(&session.idle_sleep),
            provider_sessions: Arc::clone(&session.provider_sessions),
            bun_program: bun,
            raw_provider_messages: Arc::new(raw_message_recorder(storage, configuration)),
            tool_traces: Arc::new(tool_trace_recorder(storage, configuration)),
            chat_versions: Arc::clone(&session.chat_versions),
        },
    )
}
