//! Where a provider reaches the daemon's tool servers for one spawn: the address and headers of
//! each server's entry, which the daemon's tool-server front opens with a secret of the spawn's
//! own and keeps admitted while the spawn holds it.

use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use rmcp::ErrorData;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientRequest, InitializeResult, ServerResult,
};
use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::machine::settings::MachineSettings;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use subtle::ConstantTimeEq as _;
use tokio::sync::watch;
use uuid::Uuid;

use crate::driver::agent_tools::AgentToolCaller;
use crate::driver::callback_tool::CallbackToolDispatcher;
use crate::driver::mcp_server::resources::McpServerReach;
use crate::driver::mcp_server::status::{McpBindingLifetime, McpServerStatusProducer};
use crate::port::hook_tool_server::HookToolServer;

/// One server the provider is allowed to reach on this conversation, after the driver's
/// policy and sandbox have been applied. Only the daemon's client sees the actual transport.
#[derive(Clone)]
pub struct FrontedServer {
    /// The provider's name for this server, including a plugin namespace where present.
    pub provider_name: McpServerName,
    /// The declaration selected for this session.
    pub binding: McpServerBindingRef,
    /// The effective entry before applying this session's overrides and sandbox.
    /// A reconnect must re-establish the grant if the provider reports a different entry.
    pub launch_revision: Option<blake3::Hash>,
    /// Private identity of the effective grant a retained client may continue to use.
    /// The listener must key this value before putting it in an address. In-process
    /// clients never adopt a previous spawn's credentials.
    pub adoption_receipt: Option<blake3::Hash>,
    /// Caller of an in-process route. Allows task recovery on an equivalent
    /// registration without authorizing reuse of the previous spawn's credentials.
    pub in_process_caller: Option<blake3::Hash>,
    /// The declaration's lifetime at the time the driver read its grants.
    pub lifetime: Option<McpBindingLifetime>,
    /// The settings enforced by the daemon on this route. Native settings keep their
    /// provider-defined lifetime instead.
    pub live_overrides: Option<Arc<[McpToolOverride]>>,
    /// The provider's effective transport, including any sandbox around a local command.
    pub reach: McpServerReach,
    /// The status leg of this conversation.
    pub status: Option<McpServerStatusProducer>,
    /// The tools granted to the conversation. An empty grant allows none.
    pub enabled_tools: Option<Vec<String>>,
    /// Tools excluded even from an explicit grant.
    pub disabled_tools: Vec<String>,
}

/// The connection opened for one admitted server on a spawn's route.
pub trait FrontedConnection: Send + Sync {
    /// The original declaration, independent of aliases and the entry's route name.
    fn binding(&self) -> &McpServerBindingRef;

    /// Whether the driver's latest reading still names this exact transport and tool grant.
    fn matches(&self, server: &FrontedServer) -> bool;

    /// Withdraws the registration without stopping a task already in the background.
    fn retire(&self);

    /// The most recent observation of the real connection.
    fn status(&self) -> crate::driver::mcp_server::status::McpServerStatusEmission;

    /// Opens the server on demand and reads its capabilities and instructions.
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeResult, ErrorData>>;

    /// Relays discovery and reads on that same connection.
    fn read(&self, request: ClientRequest) -> BoxFuture<'_, Result<ServerResult, ErrorData>>;

    /// Sends one tool call attributed to its actual calling run.
    fn call(
        self: Arc<Self>,
        caller: AgentToolCaller,
        tool_call_id: ToolCallId,
        request: CallToolRequestParams,
        progress: watch::Sender<Option<rmcp::model::ProgressNotificationParam>>,
    ) -> BoxFuture<'static, Result<CallToolResult, ErrorData>>;
}

/// The owner of the client's real connections. An in-process server uses the provider's
/// background handling. An address entry uses the daemon's.
pub trait ToolServerProxy: Send + Sync {
    /// Whether this server needs the daemon to use its own sign-in for the provider.
    fn signed_in<'a>(&'a self, server: &'a FrontedServer) -> BoxFuture<'a, bool>;

    /// Binds a server to one spawn, with its tool-list change notifier.
    fn bind(
        &self,
        session_id: SessionId,
        server: FrontedServer,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Arc<dyn FrontedConnection>;
}

/// One external server on the authenticated listener. A hook can use only this admission
/// and cannot keep the server alive after the conversation releases its route.
pub struct FrontedToolServer {
    /// Address and headers for the provider.
    pub entry: ToolServerRouteEntry,
    /// The same grant used by the listener.
    pub connection: Weak<dyn FrontedConnection>,
}

/// Registers the conversation's external servers on the same authenticated listener.
pub type RegisterServers = dyn Fn(Vec<FrontedServer>, u16) -> Vec<FrontedToolServer> + Send + Sync;

/// A listener address. Independent conversations use separate nonces and an
/// exact rejoin retains the nonce the provider already knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ToolServerConversation(Uuid);

/// One spawn as the daemon's tool servers admit it: the session and conversation it runs, its
/// provider, the dispatcher bound to its own callback-tool installation, and the tools of its
/// hooks entry where its driver gave it hook rows.
pub struct ToolServerSpawn {
    /// The session.
    pub session_id: SessionId,
    /// The conversation of the session the spawn runs.
    pub conversation: ToolServerConversation,
    /// The provider the spawn runs.
    pub provider: ProviderId,
    /// The bridge tools and per-conversation agent list the spawn is allowed to use.
    pub bridge: crate::driver::native_helpers::BridgeListing,
    /// Answers the spawn's tool calls.
    pub dispatcher: CallbackToolDispatcher,
    /// Lists and answers the tools its hook rows call, on its hooks entry; `None` for a spawn
    /// given no hook rows.
    pub hook_tools: Option<Arc<dyn HookToolServer>>,
}

/// One server's entry as a spawn's configuration carries it. Its headers hold the spawn's secret,
/// so it is written only into that configuration, never logged.
pub struct ToolServerRouteEntry {
    /// The server's name on the route.
    pub server_name: String,
    /// The address the provider reaches the server at, which holds no secret.
    pub url: String,
    /// The headers every request to the server carries, the secret's among them.
    pub http_headers: Vec<(String, String)>,
    /// The bytes of the largest session tool's input schema plus a margin for the provider's own
    /// count of it, which the provider is told to keep every schema within whole.
    pub tool_input_schema_max_bytes: usize,
}

/// Identity supplied at registration by the driver that owns the conversation.
#[derive(Clone)]
pub struct ToolServerOwner {
    /// The session's lead or the agent working independently of it.
    pub agent_id: AgentId,
    /// The exact conversation's tool table, replaced even on a same-agent fork.
    pub generation: McpBindingLifetime,
    /// Whether this entry still belongs to the service that installed it.
    pub is_current: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

/// Where the provider will look for this conversation's entries.
#[derive(Clone, Copy)]
pub enum ToolServerOpening<'a> {
    /// A new conversation or one being loaded from disk.
    New,
    /// A conversation that survived an earlier daemon startup.
    Adopt(ToolServerConversation),
    /// A loaded conversation on a service that reconnected in this daemon.
    Rejoin(&'a OpenedToolServerRoute),
}

/// Recheck a callback on the listener and loading group the provider actually uses.
pub type CallbackCheck =
    Arc<dyn Fn(&crate::driver::ProviderDescriptor, &str) -> bool + Send + Sync>;

/// The entries one spawn opened, admitted until this is dropped.
pub struct OpenedToolServerRoute {
    /// The opaque listener nonce issued to this conversation.
    pub conversation: ToolServerConversation,
    /// The earlier client still attached to this daemon's authorized conversation.
    pub adopted: Option<ToolServerConversation>,
    /// Publish a staged handoff only after the provider accepts it.
    pub activate: Option<Box<dyn FnOnce() -> bool + Send + Sync>>,
    accepted: bool,
    /// Only callbacks admitted on a current server of this spawn.
    pub callback: Option<CallbackCheck>,
    /// This conversation's browser setting, advanced only between turns.
    pub browser: Option<Arc<BrowserToolSwitch>>,
    /// Guidance for this spawn's admitted session callbacks. A driver that supplies it on
    /// the conversation must first confirm that the session entry survived provider policy.
    pub session_instructions: Option<&'static str>,
    /// Each server's entry.
    entries: Vec<ToolServerRouteEntry>,
    /// The listener's port and the admission table this conversation writes.
    pub registration: Option<(u16, Box<RegisterServers>)>,
    /// Keeps the entries admitted.
    _hold: Box<dyn Send + Sync>,
    /// Holds the loopback listener in a distribution for exactly the spawn's admission.
    listener: Option<Arc<crate::wsl::ProviderLoopback>>,
}

/// The daemon's tool servers at an address, registered through a `PortRegistration`. Until it is
/// registered, a session starts with no daemon tool server entry.
pub trait ToolServerRoute: Send + Sync {
    /// Opens the servers for the trusted owner. Refuses a handoff whose earlier
    /// entry is no longer held by this conversation.
    fn open(
        &self,
        spawn: ToolServerSpawn,
        owner: ToolServerOwner,
        server_names: &[&'static str],
        opening: ToolServerOpening<'_>,
    ) -> Option<OpenedToolServerRoute>;

    /// Current local port. A persisted client on another port cannot be admitted.
    fn listen_port(&self) -> u16;
}

impl OpenedToolServerRoute {
    /// The opened `entries`, admitted while `hold` is kept.
    pub fn new(
        conversation: ToolServerConversation,
        entries: Vec<ToolServerRouteEntry>,
        hold: Box<dyn Send + Sync>,
    ) -> Self {
        Self {
            conversation,
            adopted: None,
            activate: None,
            accepted: true,
            callback: None,
            browser: None,
            session_instructions: None,
            registration: None,
            entries,
            _hold: hold,
            listener: None,
        }
    }

    /// Commit a staged registration after its conversation is accepted. Returns
    /// false if the owner of the earlier address changed during the handoff.
    pub fn accept(&mut self) -> bool {
        if let Some(activate) = self.activate.take() {
            self.accepted = activate();
        }
        self.accepted
    }

    /// Preserve the loaded client's exact guest port until the old route is released.
    /// Returns false if the addresses or authentication belong to a different client.
    pub fn retain_listener(&mut self, previous: &Self) -> bool {
        if self.conversation != previous.conversation
            || self.entries.len() != previous.entries.len()
        {
            return false;
        }
        for entry in &mut self.entries {
            let Some(held) = previous.entry(&entry.server_name) else {
                return false;
            };
            if entry.http_headers.len() != held.http_headers.len()
                || !entry.http_headers.iter().zip(&held.http_headers).all(
                    |((key, value), (prior_key, prior_value))| {
                        key == prior_key
                            && bool::from(value.as_bytes().ct_eq(prior_value.as_bytes()))
                    },
                )
            {
                return false;
            }
            entry.url.clone_from(&held.url);
        }
        self.adopted = previous.adopted;
        self.listener.clone_from(&previous.listener);
        true
    }

    /// Forwards the conversation's authenticated tools to one guest loopback port. Only the
    /// route minted by the daemon itself supplies the destination.
    pub async fn forward_to(
        &mut self,
        spawner: &sidekicks_platforms::Spawner,
        guest: &crate::wsl::GuestHome,
    ) -> std::io::Result<()> {
        let Some(first) = self.entries.first() else {
            if let Some((port, _)) = &self.registration {
                let listener =
                    crate::wsl::ProviderLoopback::open(spawner, &guest.place, *port).await?;
                self.listener = Some(Arc::new(listener));
            }
            return Ok(());
        };
        let invalid_route = || std::io::Error::other("the daemon's tool route is not on loopback");
        let address = url::Url::parse(&first.url).map_err(std::io::Error::other)?;
        let port = address.port_or_known_default().ok_or_else(invalid_route)?;
        if address.scheme() != "http" || address.host_str() != Some("127.0.0.1") {
            return Err(invalid_route());
        }
        let listener = crate::wsl::ProviderLoopback::open(spawner, &guest.place, port).await?;
        for entry in &mut self.entries {
            let mut url = url::Url::parse(&entry.url).map_err(std::io::Error::other)?;
            if url.origin() != address.origin() || entry.http_headers.is_empty() {
                return Err(invalid_route());
            }
            url.set_port(Some(listener.port()))
                .map_err(|()| invalid_route())?;
            entry.url = url.into();
        }
        self.listener = Some(Arc::new(listener));
        Ok(())
    }

    /// Replaces the external servers admitted on this conversation. Returned in declaration
    /// order, with the original names and the listener address usable from this conversation.
    pub fn front(&self, servers: Vec<FrontedServer>) -> Vec<FrontedToolServer> {
        let Some((port, register)) = &self.registration else {
            return Vec::new();
        };
        register(
            servers,
            self.listener
                .as_deref()
                .map_or(*port, crate::wsl::ProviderLoopback::port),
        )
    }

    /// The entry of `server_name`, when the spawn opened one.
    pub fn entry(&self, server_name: &str) -> Option<&ToolServerRouteEntry> {
        self.entries
            .iter()
            .find(|entry| entry.server_name == server_name)
    }
}

impl ToolServerConversation {
    /// The session's own conversation.
    pub fn of_session(session_id: SessionId) -> Self {
        Self(session_id.into())
    }

    /// A key of its own, for a conversation that runs beside another of the session's: a copy, or
    /// a spawn whose entry is admitted beside the one it follows until its owner lets that go.
    pub fn mint() -> Self {
        Self(mint_uuid_v7())
    }
}

impl fmt::Display for ToolServerConversation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(formatter)
    }
}

impl FromStr for ToolServerConversation {
    type Err = uuid::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(text).map(Self)
    }
}

/// The view of the browser switch one conversation's current turn started with. A failed
/// reopen leaves the conversation owing a retry even if the person switches back meanwhile.
pub struct BrowserToolSwitch {
    settings: watch::Receiver<MachineSettings>,
    enabled: watch::Sender<bool>,
    reopening: AtomicBool,
}

impl BrowserToolSwitch {
    /// Reads the switch once when opening the conversation's entries.
    pub fn new(settings: &watch::Receiver<MachineSettings>) -> Self {
        Self {
            settings: settings.clone(),
            enabled: watch::Sender::new(settings.borrow().browser_tools_for_agents),
            reopening: AtomicBool::new(false),
        }
    }

    /// Whether the current turn can list and call browser tools.
    pub fn is_enabled(&self) -> bool {
        *self.enabled.borrow()
    }

    /// A callback keeps only one uninterrupted interval with the browser enabled.
    pub fn admission(&self) -> Option<watch::Receiver<bool>> {
        let current = self.enabled.subscribe();
        let enabled = *current.borrow();
        enabled.then_some(current)
    }

    /// Whether the next turn must wait for a conversation to reopen.
    pub fn needs_reopen(&self) -> bool {
        self.reopening.load(Ordering::Acquire)
            || self.is_enabled() != self.settings.borrow().browser_tools_for_agents
    }

    /// Applies the latest value when the driver can notify a live client.
    pub fn apply(&self) -> bool {
        let enabled = self.settings.borrow().browser_tools_for_agents;
        self.enabled
            .send_if_modified(|prior| std::mem::replace(prior, enabled) != enabled)
    }

    /// Selects the value that the provider's next listing sees, until the following turn ends.
    pub fn begin_reopen(&self) {
        self.reopening.store(true, Ordering::Release);
        self.apply();
    }

    /// Marks the new list loaded. A change during reopen can still require another.
    pub fn finish_reopen(&self) {
        self.reopening.store(false, Ordering::Release);
    }
}
