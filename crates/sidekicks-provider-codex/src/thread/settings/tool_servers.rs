//! The entries a Codex conversation's `mcp_servers` table carries for the daemon's own tool
//! servers, each at its address on the daemon's route with the spawn's secret in its headers: the
//! up-front tools' entry, the deferred tools' entry, and the hooks entry whose tools only the
//! conversation's hook rows call.

use std::sync::{Arc, Mutex, Weak};

use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::callback_tools::host::{CallbackToolHost, CallbackToolSpawnRequest};
use sidekicks_provider::callback_tools::spawn_binding::{
    CallbackToolSpawnBinding, bind_callback_tools_for_spawn,
};
use sidekicks_provider::driver::agent_tools::{
    AgentToolInstructions, AgentToolTarget, SHELL_ANSWER_CHARACTERS, SHELL_READ, SHELL_RUN,
    SHELL_WAIT,
};
use sidekicks_provider::driver::callback_tool::BridgeGrant;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::driver::native_helpers::{BridgeListing, PeerToolCheck};
use sidekicks_provider::port::tool_server_route::{
    FrontedConnection, FrontedServer, FrontedToolServer, OpenedToolServerRoute,
    ToolServerConversation, ToolServerOpening, ToolServerOwner, ToolServerRoute, ToolServerSpawn,
};
use sidekicks_provider::tool_server_name::{
    DAEMON_HOOKS_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAMES,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use crate::DESCRIPTOR;
use crate::agent_list::CodexCallbackTools;
use crate::hooks::tools::CodexHookTools;
use crate::mcp::config::server_entry::{
    CODEX_DEFAULT_TOOL_INPUT_SCHEMA_MAX_BYTES, DEFAULT_TOOLS_APPROVAL_MODE_MEMBER,
    HTTP_HEADERS_MEMBER, OMIT_TOOLS_FROM_MEMBER, REQUIRED_MEMBER,
    TOOL_INPUT_SCHEMA_MAX_BYTES_MEMBER, TOOL_TIMEOUT_SEC_MEMBER, TOOLS_MEMBER, URL_MEMBER,
};
use crate::service::command_line::CODEX_HOOK_TIMEOUT;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

pub(crate) mod recovery;

/// Seconds Codex waits on one call to the daemon's tool server: Codex's own default, above the
/// 120 s a session ask is held and the route's own bound, so the route answers first.
const CODEX_DAEMON_TOOL_TIMEOUT_SECONDS: u64 = 300;

/// The surface the up-front entry's tools are kept off, so they load at once and never wait
/// behind Codex's tool search.
const DEFERRED_SURFACE: &str = "deferred";

/// Every surface the model reads tools from, all of which the hooks entry's tools are kept off.
const MODEL_SURFACES: [&str; 3] = ["direct", DEFERRED_SURFACE, "code_mode"];

/// One spawn's hold on the daemon's tool servers: its own callback-tool installation and the
/// entries opened on the route under the secrets derived for their addresses, admitted while
/// this is kept.
pub(crate) struct CodexDaemonToolServers {
    /// The callback tools the session asked for, which every later spawn installs again.
    pub(crate) callback_tools: CodexCallbackTools,
    /// Service that owns the hooks and the external routes together.
    pub(crate) service: Weak<CodexService>,
    /// The spawn's entries.
    route: OpenedToolServerRoute,
    port: u16,
    admitted: Arc<Mutex<Admission>>,
    /// Exact external grants already installed on this spawn's authenticated route.
    pub(crate) external: Arc<ExternalServers>,
    /// The spawn's installation, whose dispatcher the entries answer calls through.
    binding: Option<CallbackToolSpawnBinding>,
    accepted: bool,
}

#[derive(Clone, Default, PartialEq)]
struct Admission {
    names: Vec<&'static str>,
    daemon_only: bool,
    session_instructions: Option<&'static str>,
}

/// The route's installed addresses and grants. Only its owner can replace them.
#[derive(Default)]
pub(crate) struct ExternalServers(Mutex<Option<Arc<[FrontedToolServer]>>>);

impl ExternalServers {
    /// The grant for the original server name, before Codex's collision aliases.
    pub(crate) fn connection(&self, name: &str) -> Option<Weak<dyn FrontedConnection>> {
        let held = lock(&self.0);
        let server = held
            .as_ref()?
            .iter()
            .find(|server| server.entry.server_name == name)?;
        Some(server.connection.clone())
    }
}

/// The daemon's registered listener, dispatcher and hook handler.
pub(crate) struct CodexToolHost<'a> {
    /// The authenticated listener.
    pub(crate) route: &'a PortRegistration<Arc<dyn ToolServerRoute>>,
    /// The callback dispatcher for one spawn.
    pub(crate) host: &'a PortRegistration<Arc<CallbackToolHost>>,
    /// The hook handlers for this service.
    pub(crate) hooks: &'a Arc<CodexHookTools>,
}

impl crate::session::state::CodexSessionRecord {
    /// Keep only this final thread's admitted listener and tool policy.
    pub(crate) fn bridge_recipient(&self) -> impl Fn(&BridgeGrant) -> bool + Send + Sync + use<> {
        BridgeGrant::recipient(
            self.lead_agent_id,
            &DESCRIPTOR,
            self.thread_settings.agent_settings.as_ref(),
            self.daemon_tool_servers
                .as_ref()
                .and_then(CodexDaemonToolServers::peer_tools),
        )
    }
}

impl CodexDaemonToolServers {
    /// The unfiltered callback catalog is only for name collisions. Check the
    /// accepted entry instead, including its provider switch and host admission.
    pub(crate) fn peer_tools(&self) -> Option<PeerToolCheck> {
        if !self.accepted {
            return None;
        }
        let proxy = Arc::downgrade(&self.callback_tools.proxy);
        let callback = self.route.callback.clone();
        Some(Arc::new(move |target| match target {
            AgentToolTarget::Server(binding) => proxy.upgrade().is_some_and(|proxy| {
                proxy.is_server_name(binding.server_name().as_str())
                    && proxy.current_registration(binding)
            }),
            AgentToolTarget::Callback(name) => callback
                .as_ref()
                .is_some_and(|callback| callback(&DESCRIPTOR, name)),
            AgentToolTarget::Page => false,
        }))
    }

    /// Prepare the entries of this agent's conversation. A held thread keeps the
    /// same nonce and forwarded port until the checked registration takes over.
    /// Returns none without a listener and fails when its host or route is unavailable.
    pub(crate) async fn open(
        ports: CodexToolHost<'_>,
        service: &Arc<CodexService>,
        session_id: SessionId,
        agent_id: AgentId,
        callback_tools: CodexCallbackTools,
        opening: ToolServerOpening<'_>,
    ) -> Result<Option<Self>, CodexError> {
        let Some(route) = ports.route.port() else {
            return Ok(None);
        };
        let host = ports
            .host
            .require_port()
            .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
        let binding = bind_callback_tools_for_spawn(
            host,
            CallbackToolSpawnRequest {
                session_id,
                provider: DESCRIPTOR.provider_id(),
                requested_tools: callback_tools.tools.clone(),
                provider_registration_unavailable: None,
            },
        );
        let mut bridge =
            BridgeListing::from_admission(binding.admission(), callback_tools.agents.clone());
        bridge.allows_page_tools &= callback_tools.allows_page_tools;
        let hooks = ports.hooks.for_session(
            session_id,
            service,
            Arc::clone(&callback_tools.agent_hooks),
            Arc::clone(&callback_tools.proxy),
        );
        let port = route.listen_port();
        let admitted = Arc::new(Mutex::new(Admission::default()));
        let entries = Arc::clone(&admitted);
        let proxy = Arc::downgrade(&callback_tools.proxy);
        let owner = ToolServerOwner {
            agent_id,
            generation: callback_tools.proxy.generation(),
            is_current: Arc::new(move |server| {
                if DAEMON_TOOL_SERVER_NAMES.contains(&server)
                    && !lock(&entries).names.contains(&server)
                {
                    return false;
                }
                proxy.upgrade().is_some_and(|proxy| {
                    if server == DAEMON_HOOKS_TOOL_SERVER_NAME {
                        proxy.is_connected()
                    } else {
                        proxy.is_live()
                    }
                })
            }),
        };
        let conversation = match opening {
            ToolServerOpening::Rejoin(previous) => previous.conversation,
            ToolServerOpening::New | ToolServerOpening::Adopt(_) => ToolServerConversation::mint(),
        };
        let spawn = ToolServerSpawn {
            session_id,
            conversation,
            provider: DESCRIPTOR.provider_id(),
            dispatcher: Arc::clone(binding.dispatcher()),
            bridge,
            hook_tools: Some(hooks),
        };
        let Some(route) = route.open(spawn, owner, DAEMON_TOOL_SERVER_NAMES, opening) else {
            binding.rollback();
            return Err(changed_route());
        };
        // Keep rollback armed through the guest listener wait, including cancellation.
        let mut opened = Self {
            callback_tools,
            port,
            admitted,
            service: Arc::downgrade(service),
            route,
            external: Arc::default(),
            binding: Some(binding),
            accepted: false,
        };
        if !matches!(opening, ToolServerOpening::Rejoin(_))
            && let Some(guest) = &service.dependencies().guest
        {
            opened
                .route
                .forward_to(&service.dependencies().spawner, guest)
                .await
                .map_err(|error| CodexError::Transport {
                    detail: "The daemon's tools could not open in the distribution.".to_owned(),
                    cause: Some(Box::new(error)),
                })?;
        }
        Ok(Some(opened))
    }

    /// Commit once the provider confirms the staged conversation.
    /// Reject a stale owner without displacing its replacement.
    pub(crate) fn accept(&mut self, control_only: bool) -> Result<(), CodexError> {
        let proxy = &self.callback_tools.proxy;
        if !proxy.is_live() {
            return Err(changed_route());
        }
        if control_only {
            proxy.keep_control_only();
        }
        if !self.route.accept() {
            return Err(changed_route());
        }
        self.accepted = true;
        Ok(())
    }

    /// Remember only the daemon entries the provider permitted. A retained grant
    /// cannot be changed by a helper reopen or a read of another thread. Return the
    /// conversation guidance only for the session callbacks on the surviving route.
    pub(crate) fn admit_entries(
        &self,
        table: &Map<String, Value>,
        retained: bool,
    ) -> Result<Option<&'static str>, CodexError> {
        let names = DAEMON_TOOL_SERVER_NAMES
            .iter()
            .copied()
            .filter(|name| {
                table
                    .get(*name)
                    .and_then(|row| row.get(ENTRY_SWITCH_MEMBER))
                    == Some(&Value::Bool(true))
            })
            .collect::<Vec<_>>();
        let session_instructions = if DESCRIPTOR.agent_tool_instructions
            == AgentToolInstructions::OnConversation
            && names.contains(&DAEMON_TOOL_SERVER_NAME)
        {
            self.route.session_instructions
        } else {
            None
        };
        let accepted = Admission {
            names,
            session_instructions,
            daemon_only: table.iter().all(|(name, server)| {
                DAEMON_TOOL_SERVER_NAMES.contains(&name.as_str())
                    || server.get(ENTRY_SWITCH_MEMBER) == Some(&Value::Bool(false))
            }),
        };
        let mut held = lock(&self.admitted);
        if retained && *held != accepted {
            return Err(changed_route());
        }
        *held = accepted;
        Ok(session_instructions)
    }

    /// Compare the listener's keyed evidence, including transport, policy and alias.
    pub(crate) fn same_addresses(&self, other: &Self) -> bool {
        let admitted = lock(&other.admitted).clone();
        if *lock(&self.admitted) != admitted
            || !self
                .callback_tools
                .proxy
                .same_table(&other.callback_tools.proxy)
        {
            return false;
        }
        let left = lock(&self.external.0).clone();
        let right = lock(&other.external.0).clone();
        match (left, right) {
            (Some(left), Some(right)) => {
                // Native servers have no daemon receipt. Their loaded transport
                // cannot be compared, so they need a fork before further work.
                left.len() == lock(&self.callback_tools.proxy.bindings).len()
                    && left.len() == right.len()
                    && left.iter().zip(right.iter()).all(|(a, b)| {
                        a.entry.server_name == b.entry.server_name && a.entry.url == b.entry.url
                    })
            }
            _ => false,
        }
    }

    /// The spawn's entries.
    pub(crate) fn route(&self) -> &OpenedToolServerRoute {
        &self.route
    }

    /// Even a route that admitted no external servers must preserve that decision on reuse.
    pub(crate) fn has_installed_servers(&self) -> bool {
        lock(&self.external.0).is_some()
    }

    /// Install a new spawn's servers. A helper or lookup shares the live route, so it may
    /// only reuse the original addresses with the exact same transports and tool grants.
    /// Fails before any mutation on a changed route or an incomplete registration.
    pub(crate) fn front(
        &self,
        servers: Vec<FrontedServer>,
        retained: bool,
    ) -> Result<Arc<[FrontedToolServer]>, CodexError> {
        let mut external = lock(&self.external.0);
        let entries = if retained {
            external.as_ref().cloned().ok_or_else(changed_route)?
        } else {
            self.route.front(servers.clone()).into()
        };
        if entries.len() != servers.len()
            || entries.iter().zip(&servers).any(|(registration, server)| {
                registration.entry.server_name != server.provider_name.as_str()
                    || !registration
                        .connection
                        .upgrade()
                        .is_some_and(|grant| grant.matches(server))
            })
        {
            return Err(changed_route());
        }
        if !retained {
            *external = Some(Arc::clone(&entries));
        }
        Ok(entries)
    }

    /// Lets go of a spawn that never established: its entries leave and the installation it
    /// replaced answers again.
    pub(crate) fn rollback(mut self) {
        self.accepted = false;
    }
}

impl Drop for CodexDaemonToolServers {
    fn drop(&mut self) {
        if !self.accepted
            && let Some(binding) = self.binding.take()
        {
            binding.rollback();
        }
    }
}

/// The live route can be replaced only by a separately checked spawn.
#[derive(Debug, thiserror::Error)]
#[error("The tool servers changed. Codex needs to reopen this conversation.")]
pub(crate) struct ChangedToolRoute;

/// Preserve the refusal so an unloaded lead can move to a checked fork.
pub(crate) fn changed_route() -> CodexError {
    CodexError::Transport {
        detail: ChangedToolRoute.to_string(),
        cause: Some(Box::new(ChangedToolRoute)),
    }
}

/// Inserts into `servers` each of the daemon's own entries `route` opened for the spawn, switched
/// on at its address and sending its headers, replacing any entry of the same name; the up-front
/// entry's tools are kept off the deferred surface, the deferred entry's stay behind Codex's tool
/// search, and the hooks entry's are kept off every surface the model reads, which the
/// conversation does not start without and whose calls wait as long as a hook row does.
pub(crate) fn insert_codex_daemon_tool_servers(
    servers: &mut Map<String, Value>,
    route: &OpenedToolServerRoute,
) {
    for entry in DAEMON_TOOL_SERVER_NAMES
        .iter()
        .filter_map(|server_name| route.entry(server_name))
    {
        let http_headers: Map<String, Value> = entry
            .http_headers
            .iter()
            .map(|(name, value)| (name.clone(), Value::String(value.clone())))
            .collect();
        let mut members = json!({
            URL_MEMBER: entry.url,
            HTTP_HEADERS_MEMBER: http_headers,
            ENTRY_SWITCH_MEMBER: true,
            // The daemon judges each of its own calls itself, so Codex asks nothing first.
            DEFAULT_TOOLS_APPROVAL_MODE_MEMBER: "approve",
            TOOL_TIMEOUT_SEC_MEMBER: CODEX_DAEMON_TOOL_TIMEOUT_SECONDS,
            // Codex compacts a schema past this, its field descriptions first, so the route's
            // bound keeps every one whole for the model, never under Codex's own default.
            TOOL_INPUT_SCHEMA_MAX_BYTES_MEMBER: entry
                .tool_input_schema_max_bytes
                .max(CODEX_DEFAULT_TOOL_INPUT_SCHEMA_MAX_BYTES),
        });
        if entry.server_name == DAEMON_TOOL_SERVER_NAME {
            members[OMIT_TOOLS_FROM_MEMBER] = json!([DEFERRED_SURFACE]);
            // Codex budgets four bytes per token. Allow four UTF-8 bytes per rendered
            // character, even for output made entirely of supplementary characters.
            for tool in [SHELL_READ, SHELL_RUN, SHELL_WAIT] {
                members[TOOLS_MEMBER][tool] =
                    json!({"output_token_limit": SHELL_ANSWER_CHARACTERS});
            }
        }
        if entry.server_name == DAEMON_HOOKS_TOOL_SERVER_NAME {
            // A hook that cannot reach the daemon lets its call through, so none starts without.
            members[REQUIRED_MEMBER] = json!(true);
            members[OMIT_TOOLS_FROM_MEMBER] = json!(MODEL_SURFACES);
            members[TOOL_TIMEOUT_SEC_MEMBER] = json!(CODEX_HOOK_TIMEOUT.as_secs());
        }
        servers.insert(entry.server_name.clone(), members);
    }
}
