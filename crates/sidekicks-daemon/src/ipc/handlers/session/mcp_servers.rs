//! A session's own tool servers: `session.mcpServer.subscribe`, the live list of its servers, each
//! with its status and whether it is on, sent whole on every change, with whom a switch reaches;
//! `session.mcpServer.enabled.update`, the switch of one of them; and
//! `mcp.resource.list`, what one working server offers to attach: the list its provider reads for
//! the daemon, or the daemon's own read over a connection made for the call, a second copy of a
//! program server or the server at its address. A server the session does not read as working is
//! refused before the provider is asked anything. Where the session's driver lists and switches the
//! person's own servers for the project, the list is the driver's, from the provider's own report,
//! and a switch is the driver's, which the provider applies at once, for the project or, in a
//! chat, for the chat alone; where the driver starts each session with a set of its own, the list
//! is that stored set, and a switch is kept with the session's stored leg and carried to its live
//! conversation by the driver. A driver that does neither lists its stored set and switches none
//! of it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::{SubscribeAcknowledgmentResponse, SubscriptionId};
use sidekicks_contracts::mcp::event::McpSubscribeEmission;
use sidekicks_contracts::mcp::governance::McpServerStatusChangedNotice;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::methods::{
    McpResourceList, McpResourceListRequest, McpResourceListResponse, McpServerSwitchScope,
    SessionAddressedRequest, SessionMcpPromptRead, SessionMcpPromptReadRequest,
    SessionMcpPromptReadResponse, SessionMcpServer, SessionMcpServerEnabledUpdate,
    SessionMcpServerEnabledUpdateRequest, SessionMcpServerEnabledUpdateResponse,
    SessionMcpServerList, SessionMcpServerSubscribe,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_ipc::stream::feed::{Feed, SendGate};
use sidekicks_mcp::binding::session_tool_servers::McpSessionToolServers;
use sidekicks_mcp::client::McpClient;
use sidekicks_mcp::client::resources::McpServerResources;
use sidekicks_mcp::status::notices::McpNoticeFeed;
use sidekicks_mcp::status::{McpServerStatusTracker, McpSessionServerReading};
use sidekicks_platforms::Spawner;
use sidekicks_provider::driver::mcp_server::project_servers::{
    ProjectMcpServers, SessionToolServerFolder,
};
use sidekicks_provider::driver::mcp_server::resources::{McpResourceSource, not_a_session_server};
use sidekicks_provider::driver::mcp_server::session_switch::McpSessionSwitch;
use sidekicks_provider::driver::mcp_server::status::McpServerReading;
use sidekicks_provider::driver::session_control::SessionToolServer;
use sidekicks_session::run::stored_leg::{read_lead_leg, read_session_reported_tool_servers};
use sidekicks_session::tool_server_switch_offs::{keep_session_switch, read_session_switch_offs};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadError, ReadLength};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_workspace::working_folder::read_working_folder;
use tokio::sync::{broadcast, watch};

use crate::ipc::handlers::driver::DriverMethodSources;

/// What the session's server methods read and act through.
pub(crate) struct McpServerMethods {
    /// The reads that resolve a session's driver, and the drivers.
    pub(crate) sources: Arc<DriverMethodSources>,
    /// What each live leg of a session last saw of its servers.
    pub(crate) statuses: Arc<McpServerStatusTracker>,
    /// The tool servers' client, which reads a server the provider lists to no one.
    pub(crate) client: Arc<McpClient>,
    /// The thread a second copy of a program server starts on.
    pub(crate) spawner: Spawner,
    /// The event log's followers, on which a session's close drops its switch state.
    pub(crate) followers: Arc<SessionEventFollowers>,
    /// The sets of tool servers sessions open with, which name the servers off for the app's
    /// runs.
    pub(crate) tool_servers: Arc<McpSessionToolServers>,
    /// The writer a chat's own switch is kept through.
    pub(crate) writer: Arc<DatabaseWriter>,
}

/// What the session's switches answered and who follows them, by session: one switch at a time
/// per session, so no switch writes over another's set; whether the driver's last answer left the
/// switch waiting for the session's next turn or start; and the signal each open feed of the
/// session recomposes on. A session's state goes once nothing waits and no feed follows it, or
/// once the session closes.
struct SessionMcpSwitches {
    turns: KeyedLock<SessionId>,
    /// Never held across an await.
    sessions: Mutex<HashMap<SessionId, SessionMcpSwitchState>>,
    /// Drops a closed session's state, which ends its open feeds; detached when the switches go.
    _closes: FollowerAttachment,
}

/// One session's switch state.
struct SessionMcpSwitchState {
    /// Whether the driver's last answer was that the switch waits for a next turn or start.
    is_waiting: bool,
    /// Sent once per switch; each open feed holds a receiver.
    switched: watch::Sender<()>,
}

/// One open `session.mcpServer.subscribe`: the session's list, sent first and again after each
/// status notice of one of the session's legs, each changed list its process reports and each
/// switch of the session.
struct SessionMcpServerFeed {
    session_id: SessionId,
    /// The session's provider, whose servers' config changes move the list.
    provider: ProviderId,
    methods: Arc<McpServerMethods>,
    switches: Arc<SessionMcpSwitches>,
    notices: McpNoticeFeed,
    /// Each session whose process reported a changed list.
    reported: broadcast::Receiver<SessionId>,
    /// `None` only once the feed dropped.
    switched: Option<watch::Receiver<()>>,
    /// Whether a list is owed: at the start and after each change.
    is_list_owed: bool,
}

/// What woke a session's feed: a notice from the status board, whether it names the session, or
/// `None` once the board stopped; a changed list a process reported, whether it is the session's
/// or some were missed, or `None` once the tracker stopped; or a switch, `false` once the switches
/// stopped.
enum SessionMcpChange {
    Notice(Option<bool>),
    Reported(Option<bool>),
    Switched(bool),
}

/// Registers `session.mcpServer.subscribe`, `session.mcpServer.enabled.update` and
/// `mcp.resource.list` over `methods`, with the switches the first two share. Fails the start when
/// one is already registered.
pub(crate) fn register_mcp_servers(
    registry: &mut MethodRegistryBuilder,
    methods: Arc<McpServerMethods>,
) -> Result<(), RegistrationError> {
    let switches = SessionMcpSwitches::new(&methods.followers);
    let following = (Arc::clone(&methods), Arc::clone(&switches));
    registry.register_subscription::<SessionMcpServerSubscribe, _>(
        move |request: SessionAddressedRequest,
              _context: HandlerContext,
              subscription_id: SubscriptionId| {
            let (methods, switches) = (Arc::clone(&following.0), Arc::clone(&following.1));
            async move {
                let feed: Box<dyn Feed<Emission = SessionMcpServerList>> =
                    Box::new(follow_session_servers(methods, switches, request.session_id).await?);
                Ok((SubscribeAcknowledgmentResponse { subscription_id }, feed))
            }
            .boxed()
        },
    )?;
    let switching = Arc::clone(&methods);
    registry.register::<SessionMcpServerEnabledUpdate, _>(
        move |request: SessionMcpServerEnabledUpdateRequest, _context: HandlerContext| {
            let (methods, switches) = (Arc::clone(&switching), Arc::clone(&switches));
            async move { switch_session_server(&methods, &switches, request).await }.boxed()
        },
    )?;
    let prompts = Arc::clone(&methods);
    registry.register::<SessionMcpPromptRead, _>(
        move |request: SessionMcpPromptReadRequest, _context: HandlerContext| {
            let methods = Arc::clone(&prompts);
            async move {
                methods.sources.resolve_driver(request.session_id).await?;
                require_working_server(
                    &methods.statuses,
                    request.session_id,
                    &request.server_name,
                )?;
                let text = methods.client.read_prompt(request).await.map_err(|error| {
                    let code = if error.is::<tokio::time::error::Elapsed>() {
                        RefusalCode::ProviderTimeout
                    } else {
                        RefusalCode::ProviderUnavailable
                    };
                    DomainError::new(format!("Couldn't load prompt · {error}"), code)
                })?;
                Ok(SessionMcpPromptReadResponse { text })
            }
            .boxed()
        },
    )?;
    registry.register::<McpResourceList, _>(
        move |request: McpResourceListRequest, _context: HandlerContext| {
            let methods = Arc::clone(&methods);
            async move { list_resources(&methods, request).await }.boxed()
        },
    )
}

/// Opens the session's server feed: refused `session.notFound` for a session the daemon does not
/// hold, with nothing open; its place on the status board and among the session's switches are
/// taken before the first list is composed, so no change falls between.
async fn follow_session_servers(
    methods: Arc<McpServerMethods>,
    switches: Arc<SessionMcpSwitches>,
    session_id: SessionId,
) -> Result<SessionMcpServerFeed, HandlerError> {
    let (provider, _driver) = methods.sources.resolve_driver(session_id).await?;
    let notices = methods.statuses.notice_board().follow().await?;
    let reported = methods.statuses.follow_reported_lists();
    let switched = Some(switches.follow(session_id));
    Ok(SessionMcpServerFeed {
        session_id,
        provider,
        methods,
        switches,
        notices,
        reported,
        switched,
        is_list_owed: true,
    })
}

// Switches `server_name` on or off: refused `session.notFound` for a session the daemon does not
// hold. Where the driver switches the person's own servers for the project, refused
// `mcp.server.notRunning` for a server off for the app's runs or a session with no folder in place,
// and in a chat for a server its list does not hold; a chat's switch is kept in its record first,
// refused as that write fails and put back where the driver then fails; the switch goes to the
// driver with the session's folder, a project's or a chat's, and the session's feeds send again.
// Otherwise it is the session's alone:
// refused `mcp.server.notRunning` for a server its stored set does not hold, or where the driver
// switches no session's own set; the state the row shows changes nothing; another goes to the
// driver with the whole set and the stored leg's run, and the session's feeds send again.
async fn switch_session_server(
    methods: &McpServerMethods,
    switches: &SessionMcpSwitches,
    request: SessionMcpServerEnabledUpdateRequest,
) -> Result<SessionMcpServerEnabledUpdateResponse, HandlerError> {
    let SessionMcpServerEnabledUpdateRequest {
        session_id,
        server_name,
        enabled,
    } = request;
    let (provider, driver) = methods.sources.resolve_driver(session_id).await?;
    let _turn = switches.turns.acquire(session_id).await;
    if let Some(project_servers) = driver.project_mcp_servers() {
        let off_for_runs = read_off_for_runs(methods, &provider).await?;
        let folder = read_tool_server_folder(methods, session_id)
            .await?
            .ok_or_else(|| not_a_session_server(&server_name))?;
        // Chats switch only listed rows. A matching off switch also needs a report to
        // distinguish a different declaration with the same name.
        if matches!(folder, SessionToolServerFolder::Chat(_))
            || off_for_runs.iter().any(|binding| {
                project_servers.reported_server_name(binding) == server_name.as_str()
            })
        {
            let list = compose_project_servers(
                methods,
                &*project_servers,
                &provider,
                session_id,
                Some(folder.clone()),
                &off_for_runs,
            )
            .await?;
            if !list
                .servers
                .iter()
                .any(|server| server.server_name == server_name)
            {
                return Err(not_a_session_server(&server_name).into());
            }
        }
        // A chat's record changes only where the click changes it.
        let changes_record = matches!(
            &folder,
            SessionToolServerFolder::Chat(switch_offs)
                if switch_offs.contains(&server_name) == enabled
        );
        if changes_record {
            keep_session_switch(&methods.writer, session_id, &server_name, enabled)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        }
        let answer = project_servers
            .switch(session_id, folder, server_name.clone(), enabled)
            .await;
        // The provider's refusal is the answer; a put-back that fails too is logged beside it.
        if changes_record
            && answer.is_err()
            && let Err(error) =
                keep_session_switch(&methods.writer, session_id, &server_name, !enabled).await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                server_name = server_name.as_str(),
                "a chat's switch the provider refused could not be put back in its record"
            );
        }
        // A switch the live process took and the config write then put back reads again either way.
        switches.note_project_switched(session_id);
        answer?;
        return Ok(SessionMcpServerEnabledUpdateResponse {
            session_id,
            server_name,
            enabled,
        });
    }
    let session_servers = driver
        .session_mcp_servers()
        .ok_or_else(|| not_a_session_server(&server_name))?;
    let (run_id, mut tool_servers) =
        read_session_tool_servers(methods, session_id, enabled.then_some(&server_name))
            .await?
            .ok_or_else(|| not_a_session_server(&server_name))?;
    let switched = tool_servers
        .iter_mut()
        .find(|tool_server| tool_server.binding.server_name() == &server_name)
        .ok_or_else(|| not_a_session_server(&server_name))?;
    let legs: Vec<McpServerReading> = methods
        .statuses
        .session_server_readings(session_id)
        .into_iter()
        .filter(|read| read.is_for(&switched.binding))
        .map(|read| read.reading)
        .collect();
    if is_shown_enabled(switched, &legs) != enabled {
        switched.is_enabled = enabled;
        let answer = session_servers
            .switch(session_id, run_id, tool_servers)
            .await;
        // A failed apply may follow a stored write, so the feeds read the set again either way.
        switches.note_switched(session_id, answer.as_ref().ok().copied());
        answer?;
    }
    Ok(SessionMcpServerEnabledUpdateResponse {
        session_id,
        server_name,
        enabled,
    })
}

// The server's resources: refused `session.notFound` for a session the daemon does not hold,
// `mcp.server.notRunning` for a server no live leg of the session reads as connected or whose
// sign-in the provider holds, and `provider.unavailable` where the daemon's own read fails.
async fn list_resources(
    methods: &McpServerMethods,
    request: McpResourceListRequest,
) -> Result<McpResourceListResponse, HandlerError> {
    let McpResourceListRequest {
        session_id,
        server_name,
    } = request;
    let (provider, driver) = methods.sources.resolve_driver(session_id).await?;
    require_working_server(&methods.statuses, session_id, &server_name)?;
    let McpServerResources {
        mut resources,
        complete,
    } = match driver
        .list_mcp_resources(session_id, server_name.clone())
        .await
        .map_err(|error| {
            let (code, cause) = super::attachments::resource::driver_failure(&error);
            DomainError::new(cause, code)
        })? {
        McpResourceSource::Listed {
            resources,
            complete,
        } => McpServerResources {
            resources,
            complete,
        },
        McpResourceSource::Reach { binding, reach } => methods
            .client
            .list_server_resources(session_id, &binding, *reach, &methods.spawner)
            .await
            .map_err(|error| {
                // Provider transport errors can contain credential-bearing addresses.
                let message = match error {
                    sidekicks_mcp::client::resources::McpResourceListError::Reach(_) => {
                        "Server unreachable"
                    }
                    sidekicks_mcp::client::resources::McpResourceListError::List(_) => {
                        "Read failed"
                    }
                };
                DomainError::new(message, RefusalCode::ProviderUnavailable)
            })?,
        McpResourceSource::SignedInByProvider => {
            let name = methods.sources.providers.descriptor(&provider)?.name;
            return Err(DomainError::new(
                super::attachments::resource::provider_sign_in(name),
                RefusalCode::McpServerNotRunning,
            )
            .into());
        }
    };
    for resource in &mut resources {
        resource.name = super::attachments::resource::listed_name(&resource.name, &server_name);
    }
    Ok(McpResourceListResponse {
        session_id,
        server_name,
        resources,
        complete,
    })
}

fn require_working_server(
    statuses: &McpServerStatusTracker,
    session_id: SessionId,
    server_name: &McpServerName,
) -> Result<(), HandlerError> {
    if !is_server_working(statuses, session_id, server_name) {
        return Err(DomainError::new(
            super::attachments::resource::SERVER_NOT_CONNECTED,
            RefusalCode::McpServerNotRunning,
        )
        .into());
    }
    Ok(())
}

/// Whether a live leg of `session_id` reads `server_name` as connected, the check before anything
/// of the server's is read.
pub(crate) fn is_server_working(
    statuses: &McpServerStatusTracker,
    session_id: SessionId,
    server_name: &McpServerName,
) -> bool {
    statuses
        .session_server_readings(session_id)
        .iter()
        .any(|read| {
            read.server_name == *server_name
                && read.reading == McpServerReading::Observed(McpServerStatus::Connected)
        })
}

impl SessionMcpSwitches {
    /// The switches, following `followers` for each session's close.
    fn new(followers: &Arc<SessionEventFollowers>) -> Arc<Self> {
        Arc::new_cyclic(|this: &Weak<Self>| {
            let this = this.clone();
            Self {
                turns: KeyedLock::default(),
                sessions: Mutex::default(),
                // Runs on the log writer's pump, so it only drops the entry.
                _closes: followers.follow_all(move |event| {
                    if event.envelope.event_type() == SessionEventType::SessionClosed
                        && let Some(switches) = this.upgrade()
                    {
                        lock(&switches.sessions).remove(&event.envelope.session_id());
                    }
                    Ok(())
                }),
            }
        })
    }

    /// A receiver that wakes once per switch of `session_id` made from now on.
    fn follow(&self, session_id: SessionId) -> watch::Receiver<()> {
        lock(&self.sessions)
            .entry(session_id)
            .or_insert_with(|| SessionMcpSwitchState {
                is_waiting: false,
                switched: watch::Sender::new(()),
            })
            .switched
            .subscribe()
    }

    /// Notes a switch of `session_id` and wakes its feeds: `answer` the driver's, `None` when the
    /// driver failed, which leaves whether a switch waits as it was.
    fn note_switched(&self, session_id: SessionId, answer: Option<McpSessionSwitch>) {
        let mut sessions = lock(&self.sessions);
        let state = sessions
            .entry(session_id)
            .or_insert_with(|| SessionMcpSwitchState {
                is_waiting: false,
                switched: watch::Sender::new(()),
            });
        match answer {
            Some(McpSessionSwitch::Applied) => state.is_waiting = false,
            Some(McpSessionSwitch::AtNextTurn | McpSessionSwitch::AtNextStart) => {
                state.is_waiting = true;
            }
            None => {}
        }
        state.switched.send_replace(());
        Self::forget_idle(&mut sessions, session_id);
    }

    /// Wakes `session_id`'s feeds after a switch of the project's, which never waits for a turn.
    fn note_project_switched(&self, session_id: SessionId) {
        let mut sessions = lock(&self.sessions);
        if let Some(state) = sessions.get(&session_id) {
            state.switched.send_replace(());
        }
        Self::forget_idle(&mut sessions, session_id);
    }

    /// Whether the driver's last answer for `session_id` left its switch waiting.
    fn is_waiting(&self, session_id: SessionId) -> bool {
        lock(&self.sessions)
            .get(&session_id)
            .is_some_and(|state| state.is_waiting)
    }

    /// Notes that `session_id`'s legs run every server as its switches say, so no row waits.
    fn note_agreed(&self, session_id: SessionId) {
        let mut sessions = lock(&self.sessions);
        if let Some(state) = sessions.get_mut(&session_id) {
            state.is_waiting = false;
        }
        Self::forget_idle(&mut sessions, session_id);
    }

    /// Drops a feed's receiver of `session_id`'s switches, then the session's state once nothing
    /// waits and no feed follows it.
    fn unfollow(&self, session_id: SessionId, receiver: watch::Receiver<()>) {
        let mut sessions = lock(&self.sessions);
        drop(receiver);
        Self::forget_idle(&mut sessions, session_id);
    }

    fn forget_idle(
        sessions: &mut HashMap<SessionId, SessionMcpSwitchState>,
        session_id: SessionId,
    ) {
        if sessions
            .get(&session_id)
            .is_some_and(|state| !state.is_waiting && state.switched.receiver_count() == 0)
        {
            sessions.remove(&session_id);
        }
    }
}

impl Feed for SessionMcpServerFeed {
    type Emission = SessionMcpServerList;

    fn next<'a>(
        &'a mut self,
        gate: &'a dyn SendGate,
    ) -> BoxFuture<'a, Result<Option<SessionMcpServerList>, HandlerError>> {
        async move {
            let session_id = self.session_id;
            while !self.is_list_owed {
                let switched = self
                    .switched
                    .as_mut()
                    .expect("the receiver is held until the feed drops");
                let change = tokio::select! {
                    notice = self.notices.recv() => SessionMcpChange::Notice(
                        notice?.map(|notice| concerns_session(&notice, session_id, &self.provider)),
                    ),
                    reported = self.reported.recv() => SessionMcpChange::Reported(match reported {
                        Ok(reported) => Some(reported == session_id),
                        Err(broadcast::error::RecvError::Lagged(_missed)) => Some(true),
                        Err(broadcast::error::RecvError::Closed) => None,
                    }),
                    is_open = switched.changed() => SessionMcpChange::Switched(is_open.is_ok()),
                };
                match change {
                    SessionMcpChange::Notice(None)
                    | SessionMcpChange::Reported(None)
                    | SessionMcpChange::Switched(false) => {
                        return Ok(None);
                    }
                    SessionMcpChange::Notice(Some(is_this_session))
                    | SessionMcpChange::Reported(Some(is_this_session)) => {
                        self.is_list_owed = is_this_session;
                    }
                    SessionMcpChange::Switched(true) => self.is_list_owed = true,
                }
            }
            if gate.ready().await.is_err() {
                return Ok(None);
            }
            let list =
                compose_session_servers(&self.methods, &self.switches, self.session_id).await?;
            self.is_list_owed = false;
            Ok(Some(list))
        }
        .boxed()
    }
}

impl Drop for SessionMcpServerFeed {
    fn drop(&mut self) {
        if let Some(switched) = self.switched.take() {
            self.switches.unfollow(self.session_id, switched);
        }
    }
}

/// The session's list. Where its driver lists the person's own servers for the project, the
/// driver's rows, none for a session with no folder in place, none waiting. Otherwise one row per
/// server of its stored set, its status folded over the legs that report it by severity, `unknown`
/// where none does; off where the session's switch is off or every live leg reporting it switched
/// it off; and waiting while the driver's last answer left the switch for a next turn or start and
/// the legs still disagree with it. Fails `session.notFound` for a session the daemon does not
/// hold, and as the stored reads or the driver's list fail.
async fn compose_session_servers(
    methods: &McpServerMethods,
    switches: &SessionMcpSwitches,
    session_id: SessionId,
) -> Result<SessionMcpServerList, HandlerError> {
    let (provider, driver) = methods.sources.resolve_driver(session_id).await?;
    if let Some(project_servers) = driver.project_mcp_servers() {
        let folder = read_tool_server_folder(methods, session_id).await?;
        let off_for_runs = read_off_for_runs(methods, &provider).await?;
        return compose_project_servers(
            methods,
            &*project_servers,
            &provider,
            session_id,
            folder,
            &off_for_runs,
        )
        .await;
    }
    let tool_servers = read_session_tool_servers(methods, session_id, None)
        .await?
        .map_or_default(|(_, tool_servers)| tool_servers);
    let readings = methods.statuses.session_server_readings(session_id);
    let is_waiting = switches.is_waiting(session_id);
    let servers: Vec<SessionMcpServer> = tool_servers
        .iter()
        .map(|tool_server| {
            let server_name = tool_server.binding.server_name();
            let reads: Vec<&McpSessionServerReading> = readings
                .iter()
                .filter(|read| read.is_for(&tool_server.binding))
                .collect();
            let legs: Vec<McpServerReading> = reads.iter().map(|read| read.reading).collect();
            // A leg reports a status only while the server runs on it.
            let statuses = legs.iter().filter_map(|reading| match reading {
                McpServerReading::Observed(status) => Some(*status),
                McpServerReading::SwitchedOff => None,
            });
            let is_running = statuses.clone().next().is_some();
            let status = McpServerStatus::most_severe(statuses).unwrap_or(McpServerStatus::Unknown);
            let enabled = is_shown_enabled(tool_server, &legs);
            // The words of a leg whose reading decides the row's status.
            let reason = reads
                .iter()
                .filter(|read| read.reading == McpServerReading::Observed(status))
                .find_map(|read| read.failure_reason.clone())
                .and_then(ComposedText::new);
            SessionMcpServer {
                server_name: server_name.clone(),
                status,
                reason,
                enabled,
                pending_until_next_turn: is_waiting && is_running != enabled,
            }
        })
        .collect();
    if is_waiting && !servers.iter().any(|server| server.pending_until_next_turn) {
        switches.note_agreed(session_id);
    }
    Ok(SessionMcpServerList {
        session_id,
        servers,
        switch_scope: McpServerSwitchScope::Session,
        // The stored set is the answer.
        has_provider_reported: true,
    })
}

// The rows `project_servers` lists for `session_id` from its live process or the report its
// binding kept, none with no folder in place and none for a server of `provider` off for the app's
// runs, which `Manage in Settings` turns back on; a provider's switch applies at once, so none
// waits. Fails as the reads fail.
async fn compose_project_servers(
    methods: &McpServerMethods,
    project_servers: &dyn ProjectMcpServers,
    provider: &ProviderId,
    session_id: SessionId,
    folder: Option<SessionToolServerFolder>,
    off_for_runs: &[McpServerBindingRef],
) -> Result<SessionMcpServerList, HandlerError> {
    let kept = read_session_reported_tool_servers(
        &methods.sources.pool,
        methods.sources.read_damaged_from_sequence.as_ref(),
        session_id,
        provider.clone(),
    )
    .await
    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    // A kept report counts as reported even where no folder is in place to list it.
    let is_kept = kept.is_some();
    let listed = project_servers.read(session_id, folder, kept).await?;
    let has_provider_reported = is_kept || listed.is_some();
    // No report yet reads as none, and says so; the list moves once the process reports.
    let servers: Vec<SessionMcpServer> = listed
        .unwrap_or_default()
        .into_iter()
        .filter(|server| {
            !off_for_runs.iter().any(|binding| {
                server.binding.as_ref().map_or_else(
                    || project_servers.reported_server_name(binding) == server.server_name.as_str(),
                    |loaded| loaded == binding,
                )
            })
        })
        .map(|server| SessionMcpServer {
            server_name: server.server_name,
            status: server.status,
            reason: server.reason,
            enabled: server.enabled,
            pending_until_next_turn: false,
        })
        .collect();
    Ok(SessionMcpServerList {
        session_id,
        servers,
        switch_scope: McpServerSwitchScope::Project,
        has_provider_reported,
    })
}

async fn read_off_for_runs(
    methods: &McpServerMethods,
    provider: &ProviderId,
) -> Result<Vec<McpServerBindingRef>, HandlerError> {
    methods
        .tool_servers
        .read_off_for_runs(provider)
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))
}

// Where `session_id`'s switch of a tool server is kept: the project's of the folder it works in,
// or its own in a chat, with the servers its record holds off; `None` while no folder is in
// place. Fails as the reads fail.
async fn read_tool_server_folder(
    methods: &McpServerMethods,
    session_id: SessionId,
) -> Result<Option<SessionToolServerFolder>, HandlerError> {
    let folder = methods
        .sources
        .pool
        .read(ReadLength::Short, move |reader| {
            Ok::<_, DatabaseReadError>(read_working_folder(reader, &session_id))
        })
        .await
        .map_err(|error| HandlerError::Internal(Box::new(error)))?
        .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    let Some(working_folder) = folder.working_folder else {
        return Ok(None);
    };
    Ok(Some(match folder.shape {
        SessionShape::Project => {
            SessionToolServerFolder::Project(sidekicks_platforms::wsl::host_path(
                sidekicks_workspace::wsl::distribution_place(folder.place.as_ref()),
                &working_folder,
            ))
        }
        SessionShape::Chat => SessionToolServerFolder::Chat(
            read_session_switch_offs(&methods.sources.pool, session_id)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?,
        ),
    }))
}

/// The tool servers the lead's own leg on its provider holds, each with its switch, with the
/// leg's run, so the list is the session's next process's; `None` for a session whose lead never
/// ran there. Fails as the read fails.
async fn read_session_tool_servers(
    methods: &McpServerMethods,
    session_id: SessionId,
    enabling: Option<&McpServerName>,
) -> Result<Option<(RunId, Vec<SessionToolServer>)>, HandlerError> {
    let leg = read_lead_leg(
        &methods.sources.pool,
        methods.sources.read_damaged_from_sequence.as_ref(),
        session_id,
        None,
    )
    .await
    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
    let Some(leg) = leg else {
        return Ok(None);
    };
    let mut servers = leg.spawn_config.tool_servers.unwrap_or_default();
    if methods
        .sources
        .providers
        .descriptor(&leg.provider_name)
        .is_ok_and(|driver| driver.takes_session_tool_servers)
    {
        let project = methods
            .tool_servers
            .project_root(session_id)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        let mut current = methods
            .tool_servers
            .compose(
                &leg.provider_name,
                &leg.spawn_config.provider_account_id,
                project.as_ref(),
                &[],
            )
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))?;
        if let Some(name) = enabling
            && current
                .iter()
                .any(|server| !server.is_enabled && server.binding.server_name() == name)
        {
            return Err(not_a_session_server(name).into());
        }
        McpSessionToolServers::apply_saved_switches(&mut current, &servers);
        servers = current;
    }
    Ok(Some((leg.run_id, servers)))
}

// Whether `tool_server`'s row reads on: the session's switch is on and not every leg of `legs`
// reporting it has its provider switch it off.
fn is_shown_enabled(tool_server: &SessionToolServer, legs: &[McpServerReading]) -> bool {
    tool_server.is_enabled
        && (legs.is_empty()
            || !legs
                .iter()
                .all(|reading| *reading == McpServerReading::SwitchedOff))
}

// Whether `notice` is a status change of one of `session_id`'s legs, a leg of it leaving, or a
// change of the config of one of `provider`'s servers.
fn concerns_session(
    notice: &McpSubscribeEmission,
    session_id: SessionId,
    provider: &ProviderId,
) -> bool {
    match notice {
        McpSubscribeEmission::StatusChanged(
            McpServerStatusChangedNotice::SessionFeed {
                session_id: noticed,
                ..
            }
            | McpServerStatusChangedNotice::SessionEnded {
                session_id: noticed,
                ..
            },
        ) => *noticed == session_id,
        McpSubscribeEmission::StatusChanged(McpServerStatusChangedNotice::MachineProbe {
            ..
        })
        | McpSubscribeEmission::GovernanceEvent(_) => false,
        // A change of a server's config or its switch for runs can change any list of its provider.
        McpSubscribeEmission::ConfigChanged(changed) => changed.binding().provider() == provider,
    }
}

#[cfg(test)]
mod tests;
