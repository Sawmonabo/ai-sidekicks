//! The daemon's own tool server at its start: the loopback listener, bound before any driver is
//! built so no conversation's first call meets a closed port; the tool-server key, read on its own
//! task while the drivers are built; and the host, the routes and the session directory the
//! drivers reach through their ports. The listener serves on its own stop, which the daemon's stop
//! cancels once the drivers are shut down, so a provider process that is ending still reaches its
//! tools.
//!
//! A listener that does not bind or a key that cannot be read fails neither the start nor any
//! session: each is logged with its causes, and the route is left unregistered, so a Codex session
//! starts with no daemon tools while a Claude Code session reaches them in process.

use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_agent::tools::entries::ToolServerEntries;
use sidekicks_agent::tools::in_process::InProcessAgentToolServers;
use sidekicks_agent::tools::listener::{ToolServerListener, ToolServerListenerError};
use sidekicks_agent::tools::route::AgentToolServerRoute;
use sidekicks_agent::tools::secret_key::{ToolServerSecretKey, ToolServerSecretKeyError};
use sidekicks_agent::tools::server::AgentToolServer;
use sidekicks_approval::callback_tool_approvals::CallbackToolApprovals;
use sidekicks_contracts::keychain::KeychainRefusalCause;
use sidekicks_provider::callback_tools::host::CallbackToolHost;
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::session_directory_lookup::SessionDirectoryLookup;
use sidekicks_session::related::ranking::SessionRelatedRanking;
use sidekicks_session::search::index::live::LiveIndex;
use sidekicks_session::service::SessionService;
use sidekicks_std::port_registration::PortRegistrationError;
use sidekicks_store::credential_store::items::SecretItems;
use sidekicks_store::credential_store::service::KeychainService;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_workspace::git::worktree::branch_list::BranchListReader;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agent_tools::activity::CallbackToolActivityLog;
use crate::agent_tools::executor::{
    OfferedSessionTools, SessionToolExecutor, SessionToolOffer, offered_session_tools,
};
use crate::agent_tools::session::list::SessionLineReads;
use crate::agent_tools::session::read::output::LineCursorKey;
use crate::daemon::process::providers::pricing::mount_telemetry;
use crate::daemon::process::stop::{DaemonStopFailure, TaskStopFailure};
use crate::orchestration::session_directory::SessionDirectory;

/// What the listener's task is called in a stop failure.
const LISTENER_TASK: &str = "tool servers' listener";

/// What the tool server's start takes from the steps before it.
pub(crate) struct ToolServerStart<'start> {
    /// Session actions under the calling session’s approval gate.
    pub(crate) actions: crate::agent_tools::session::SessionActions,
    /// The client's standing connections, also used for a session's prompts.
    pub(crate) mcp_client: Arc<sidekicks_mcp::client::McpClient>,
    /// The same dispatch that resumes tasks after a restart.
    pub(crate) mcp_dispatch: Arc<sidekicks_mcp::client::dispatch::McpToolDispatch>,
    /// Authorizes connections without handing the provider the daemon's credentials.
    pub(crate) sign_ins: Arc<sidekicks_mcp::sign_in::service::SignInService>,
    /// Starts the commands selected by providers.
    pub(crate) spawner: sidekicks_platforms::Spawner,
    /// The browser shared with the preview.
    pub(crate) browser: Arc<crate::agent_tools::browser::SessionBrowser>,
    /// Each conversation reads the latest browser switch only at a turn boundary.
    pub(crate) settings:
        tokio::sync::watch::Receiver<sidekicks_contracts::machine::settings::MachineSettings>,
    /// Executes agent calls after the session's approval check.
    pub(crate) bridge: Arc<crate::agent_tools::bridge::AgentBridge>,
    /// The ports the drivers read, on which the host, the routes and the directory register.
    pub(crate) ports: &'start DriverPorts,
    /// Every driver, whose descriptors say how each provider loads its tools.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The listener bound before the drivers were built or the reason it could not bind.
    pub(crate) listener: Result<ToolServerListener, &'static str>,
    /// The listener's own stop, which it was bound with.
    pub(crate) listener_stop: CancellationToken,
    /// The derivation key or the reason the store could not supply it.
    pub(crate) key: Result<ToolServerSecretKey, &'static str>,
    /// The session tools every spawn offers, fixed here by whether the key was read.
    pub(crate) offered: OfferedSessionTools,
    /// The session directory, the one the driver methods read.
    pub(crate) directory: Arc<SessionDirectory>,
    /// The daemon's read connections.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// Each listed session's line.
    pub(crate) line_reads: SessionLineReads,
    /// The session search index.
    pub(crate) index: Arc<LiveIndex>,
    /// Why one session is related to another.
    pub(crate) related: Arc<SessionRelatedRanking>,
    /// Each project's branches.
    pub(crate) branches: Arc<BranchListReader>,
    /// The sessions' transcripts.
    pub(crate) sessions: Arc<SessionService>,
    /// Commands run through the same terminals as the desktop.
    pub(crate) shells: crate::agent_tools::shell::ShellTools,
    /// Workflow calls, using the engine serving the socket.
    pub(crate) workflows: crate::agent_tools::workflow::WorkflowExecutor,
    /// The gate every sensitive action passes, which adjudicates each call.
    pub(crate) approvals: Arc<CallbackToolApprovals>,
}

/// The listener serving the tool servers, until the stop ends it.
pub(crate) struct ToolServerServing {
    /// Ends serving, every call and every standing stream.
    stop: CancellationToken,
    /// Serves the listener.
    task: JoinHandle<io::Result<()>>,
}

/// Binds the loopback listener, returning a public explanation on failure.
pub(crate) async fn bind_tool_server_listener(
    data_folder: &Path,
    stop: CancellationToken,
) -> Result<ToolServerListener, &'static str> {
    ToolServerListener::bind(data_folder, stop)
        .await
        .map_err(|error| {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                "could not bind the app tool listener"
            );
            match error {
                ToolServerListenerError::ReadPort { .. } => "The saved port could not be read.",
                ToolServerListenerError::Bind(cause)
                    if cause.kind() == io::ErrorKind::AddrInUse =>
                {
                    "Another program is using the port."
                }
                ToolServerListenerError::Bind(_) => "The local connection could not be opened.",
                ToolServerListenerError::KeepPort(_) => "The new port could not be saved.",
            }
        })
}

/// Reads or creates the tool-server key, returning only the cause the person can act on.
pub(crate) async fn read_tool_server_key(
    secret_items: Arc<SecretItems>,
) -> Result<ToolServerSecretKey, &'static str> {
    let keychain = secret_items.keychain(KeychainService::ToolServerKey);
    ToolServerSecretKey::read_or_create(&keychain)
        .await
        .map_err(|error| {
            tracing::error!(
                error = &error as &(dyn Error + 'static),
                "could not load the app tool key"
            );
            match error {
                ToolServerSecretKeyError::Keychain(refusal) => match refusal.cause() {
                    KeychainRefusalCause::Locked => "The credential store is locked.",
                    KeychainRefusalCause::Unavailable => "The credential store is unavailable.",
                },
                ToolServerSecretKeyError::Random(_) => {
                    "This computer could not create the app tool key."
                }
            }
        })
}

/// Builds the daemon's tool server over `start`, fixes the session tools every spawn offers and
/// registers the host, the in-process servers, the session directory and, where the listener bound
/// and the key was read, the route at the listener, then serves the listener. Answers the serving,
/// `None` with no listener. Fails when a port is registered already, which only a second call does.
pub(crate) fn register_tool_server(
    start: ToolServerStart<'_>,
) -> Result<Option<ToolServerServing>, PortRegistrationError> {
    let calls = Arc::new(start.actions.tasks.clone());
    let ToolServerStart {
        actions,
        mcp_client,
        mcp_dispatch,
        sign_ins,
        spawner,
        browser,
        settings,
        bridge,
        ports,
        providers,
        listener,
        listener_stop,
        key,
        offered,
        directory,
        pool,
        line_reads,
        index,
        related,
        branches,
        sessions,
        shells,
        workflows,
        approvals,
    } = start;
    let failure = match (&listener, &key) {
        (Ok(_), Ok(_)) => None,
        (Err(first), Err(second)) => Some(format!("{first} {second}")),
        (Err(reason), _) | (_, Err(reason)) => Some((*reason).to_owned()),
    };
    let key = key.ok();
    let session_tools = offered_session_tools(key.is_some());
    assert!(
        offered
            .set(SessionToolOffer {
                tools: session_tools,
                failure
            })
            .is_ok(),
        "the tool server is registered once"
    );
    let proxy = sidekicks_mcp::client::proxy::McpProxy::new(
        mcp_client,
        mcp_dispatch,
        sign_ins,
        spawner,
        Arc::clone(&ports.tool_call_statuses),
        calls,
    )?;
    let entries = Arc::new(
        ToolServerEntries::with_browser(settings, browser.clone()).with_proxy(Arc::new(proxy)),
    );
    let live = Arc::downgrade(&entries);
    let drivers = Arc::downgrade(&providers);
    browser.0.follow_tool_changes(Arc::new(move |session| {
        if let (Some(entries), Some(providers)) = (live.upgrade(), drivers.upgrade()) {
            entries.page_tools_changed(session, &providers);
        }
    }));
    let activity = CallbackToolActivityLog {
        writer: Arc::clone(&bridge.writer),
        ranking: Arc::clone(&related),
    };
    let executor = SessionToolExecutor {
        actions,
        browser,
        bridge,
        directory: Arc::clone(&directory),
        line_reads,
        providers: Arc::clone(&providers),
        pool,
        index,
        related,
        branches,
        sessions,
        shells,
        workflows,
        cursor_key: key.as_ref().map(LineCursorKey::of),
    };
    let executor = Arc::new(executor);
    if let Some(peers) = executor.actions.messages.peers.get() {
        peers.bind(&executor);
    }
    let host = Arc::new(CallbackToolHost::new(
        executor,
        Arc::new(activity),
        Some(approvals),
    ));
    let server = {
        let providers = Arc::clone(&providers);
        let (entries, host) = (Arc::clone(&entries), Arc::clone(&host));
        move || {
            AgentToolServer::new(
                Arc::clone(&entries),
                Arc::clone(&providers),
                Arc::clone(&host),
                session_tools,
            )
        }
    };
    // The host first, since a route a driver finds without it fails that driver's spawn.
    ports.callback_tool_host.register(host)?;
    ports
        .in_process_tool_servers
        .register(Arc::new(InProcessAgentToolServers::new(
            Arc::clone(&entries),
            server(),
        )))?;
    ports
        .session_directory_lookup
        .register(directory as Arc<dyn SessionDirectoryLookup>)?;
    let Ok(mut listener) = listener else {
        return Ok(None);
    };
    mount_telemetry(&mut listener, &providers, ports)?;
    if let Some(moved_from) = listener.moved_from() {
        tracing::warn!(
            moved_from,
            port = listener.port(),
            "another program held the tool servers' kept port, so they moved; each conversation \
             the last start left loaded is loaded again at the new port as its session resumes"
        );
    }
    if let Some(key) = key {
        ports
            .tool_server_route
            .register(Arc::new(AgentToolServerRoute::new(
                Arc::clone(&entries),
                listener.port(),
                Arc::new(key),
                session_tools,
            )))?;
        listener.mount_tool_servers(server, entries);
    }
    Ok(Some(ToolServerServing {
        stop: listener_stop,
        task: tokio::spawn(listener.serve()),
    }))
}

impl ToolServerServing {
    /// Ends serving, every call and every standing stream, and waits within `bound` for the
    /// listener to close, ending it past that. Answers how it failed, `None` for a clean end.
    pub(crate) async fn stop(self, bound: Duration) -> Option<DaemonStopFailure> {
        self.stop.cancel();
        let mut task = self.task;
        match tokio::time::timeout(bound, &mut task).await {
            Ok(Ok(Ok(()))) => None,
            Ok(Ok(Err(error))) => Some(DaemonStopFailure::ToolServerListener(error)),
            Ok(Err(error)) => Some(
                TaskStopFailure {
                    task: LISTENER_TASK,
                    error,
                }
                .into(),
            ),
            Err(_elapsed) => {
                task.abort();
                Some(DaemonStopFailure::StartTaskRunning(LISTENER_TASK))
            }
        }
    }
}
