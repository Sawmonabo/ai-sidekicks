//! The daemon's own tool server as its start leaves it: the listener accepting before any driver is
//! built, and the session tools the daemon answers served on the in-process route a Claude Code
//! spawn reaches and on the listener a Codex spawn's route names.

use std::iter;
use std::net::{Ipv4Addr, TcpStream};
use std::path::Path;
use std::sync::{Arc, LazyLock, OnceLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use sidekicks_agent::tools::group::AgentTool;
use sidekicks_agent::tools::listener::port_file_path;
use sidekicks_agent::tools::{bridge, session, shell};
use sidekicks_contracts::provider::driver::tools::SessionCallbackTool;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::CAN_BIND_A_SOCKET_LISTENER;
use sidekicks_provider::callback_tools::host::{
    CallbackToolAdmission, CallbackToolHost, CallbackToolSpawnRequest,
};
use sidekicks_provider::callback_tools::spawn_binding::{
    CallbackToolSpawnBinding, bind_callback_tools_for_spawn,
};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_provider::driver::native_helpers::BridgeListing;
use sidekicks_provider::driver::test_registry::new_agent_id;
use sidekicks_provider::driver::{DriverServices, ProviderRegistration};
use sidekicks_provider::port::in_process_tool_servers::{
    InProcessToolServerError, InProcessToolServerOutbound, SpawnInProcessToolServers,
};
use sidekicks_provider::port::tool_server_route::{
    ToolServerConversation, ToolServerOpening, ToolServerOwner, ToolServerSpawn,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use tokio_util::sync::CancellationToken;

use super::TestHome;
use crate::agent_tools::executor::offered_session_tools;
use crate::daemon::process::stop::DaemonStopReason;
use crate::provider_table::PROVIDER_REGISTRATIONS;

/// The handshake revision both routes are spoken at.
const REVISION: &str = "2025-06-18";

// The tools the daemon answers before deferred tools, in listing order.
fn answered_tools() -> impl Iterator<Item = &'static str> {
    session::TOOLS
        .into_iter()
        .chain(bridge::TOOLS)
        .chain(shell::TOOLS)
        .map(|tool| tool.description.name)
}

/// Whether the tool servers' listener accepted a connection when the first driver was built.
static LISTENER_AT_FIRST_BUILD: OnceLock<bool> = OnceLock::new();

/// The table of providers, the first one's build checking the tool servers' listener first.
static LISTENER_CHECKED_PROVIDERS: LazyLock<Vec<ProviderRegistration>> = LazyLock::new(|| {
    let (first, rest) = PROVIDER_REGISTRATIONS
        .split_first()
        .expect("the table holds a provider");
    iter::once(ProviderRegistration {
        build: build_after_checking_listener,
        ..*first
    })
    .chain(
        rest.iter()
            .map(|registration| ProviderRegistration { ..*registration }),
    )
    .collect()
});

/// The provider's channel, which takes every message a server sends of its own.
struct Channel;

impl InProcessToolServerOutbound for Channel {
    fn send(
        &self,
        _server_name: String,
        _message: Box<RawValue>,
    ) -> BoxFuture<'_, Result<(), InProcessToolServerError>> {
        async { Ok(()) }.boxed()
    }
}

// A started daemon admits a Claude Code spawn's tools as its establishment binds them, and lists
// exactly the session tools it answers on the in-process route Claude Code reaches and on the
// listener a Codex spawn's route names. Killed by leaving the host unregistered, which fails each
// Claude Code establishment, by listing a tool no handler answers, and by a route at a listener
// that does not serve.
#[tokio::test(flavor = "multi_thread")]
async fn a_started_daemon_lists_the_tools_it_answers_on_both_routes() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new().with_provider_registrations(PROVIDER_REGISTRATIONS);
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");
    let ports = Arc::clone(
        &process
            .providers
            .as_ref()
            .expect("the start keeps the providers")
            .ports,
    );
    let host = ports
        .callback_tool_host
        .require_port()
        .expect("the start registers the host");

    let claude = bind_spawn(host, sidekicks_provider_claude::DESCRIPTOR.provider_id());
    let in_process = ports
        .in_process_tool_servers
        .require_port()
        .expect("the start registers the in-process servers")
        .open(claude.spawn())
        .expect("the spawn's secret is minted");
    let handshake = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": REVISION,
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1"},
        },
    });
    send_in_process(&in_process, &handshake).await;
    send_in_process(
        &in_process,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    let listed = send_in_process(
        &in_process,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await;
    // This route marks deferred tools instead of listing them on a separate server.
    let mut expected: Vec<_> = answered_tools()
        .filter(|name| *name != session::remind::DESCRIPTION.name)
        .collect();
    expected.extend(crate::agent_tools::workflow::tools().map(|tool| tool.description.name));
    assert_eq!(listed_names(&listed), expected);

    let codex = bind_spawn(host, sidekicks_provider_codex::DESCRIPTOR.provider_id());
    let generation = Arc::new(());
    let owner = ToolServerOwner {
        agent_id: new_agent_id(),
        generation: McpBindingLifetime::new(&generation),
        is_current: Arc::new(|_| true),
    };
    let opened = ports
        .tool_server_route
        .require_port()
        .expect("the start registers the route at the listener")
        .open(
            codex.spawn(),
            owner,
            &[DAEMON_TOOL_SERVER_NAME],
            ToolServerOpening::New,
        )
        .expect("the spawn opens its own listener route");
    let entry = opened
        .entry(DAEMON_TOOL_SERVER_NAME)
        .expect("the spawn opened the daemon's entry");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("the client builds");
    let post = |body: &Value, mcp_session: Option<&str>| {
        let mut request = client
            .post(&entry.url)
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        for (name, value) in &entry.http_headers {
            request = request.header(name, value);
        }
        if let Some(mcp_session) = mcp_session {
            request = request
                .header("Mcp-Session-Id", mcp_session)
                .header("Mcp-Protocol-Version", REVISION);
        }
        request.send()
    };
    let answered = post(&handshake, None).await.expect("the listener answers");
    let mcp_session = answered
        .headers()
        .get("Mcp-Session-Id")
        .expect("the route hands out a session id")
        .to_str()
        .expect("a session id is text")
        .to_owned();
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    post(&initialized, Some(&mcp_session))
        .await
        .expect("the listener takes the notice");
    let listed = post(
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        Some(&mcp_session),
    )
    .await
    .expect("the listener answers")
    .text()
    .await
    .expect("the answer reads");
    assert_eq!(
        listed_names(&reply_of(&listed)),
        answered_tools().collect::<Vec<_>>()
    );

    drop((opened, in_process, claude, codex));
    process
        .stop(DaemonStopReason::Stop)
        .await
        .expect("the stop fails nothing");
}

// The tool servers' listener accepts before the first driver is built, so no driver's first
// conversation reaches a closed port. Killed by binding it after the drivers are built.
#[tokio::test(flavor = "multi_thread")]
async fn the_tool_servers_listener_accepts_before_the_first_driver_is_built() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    let home = TestHome::new().with_provider_registrations(&LISTENER_CHECKED_PROVIDERS);
    let process = home
        .start(CancellationToken::new())
        .await
        .expect("the daemon starts");

    assert_eq!(LISTENER_AT_FIRST_BUILD.get(), Some(&true));
    process
        .stop(DaemonStopReason::Stop)
        .await
        .expect("the stop fails nothing");
}

/// One spawn of a new session on `provider`, its callback tools bound through `host` as a
/// driver's establishment binds the ones a session's opening offers.
struct BoundSpawn {
    session_id: SessionId,
    provider: ProviderId,
    binding: CallbackToolSpawnBinding,
}

impl BoundSpawn {
    /// The spawn as the routes open it.
    fn spawn(&self) -> ToolServerSpawn {
        ToolServerSpawn {
            session_id: self.session_id,
            conversation: ToolServerConversation::of_session(self.session_id),
            provider: self.provider.clone(),
            dispatcher: Arc::clone(self.binding.dispatcher()),
            bridge: BridgeListing::from_admission(self.binding.admission(), None),
            hook_tools: None,
        }
    }
}

// Binds a new session's spawn on `provider` through `host`, asserting the host admits every tool
// the daemon offers.
fn bind_spawn(host: &Arc<CallbackToolHost>, provider: ProviderId) -> BoundSpawn {
    let session_id = SessionId::new(&mint_uuid_v7().to_string()).expect("a UUID is a session id");
    let offered: Vec<SessionCallbackTool> = offered_session_tools(true)
        .iter()
        .map(AgentTool::callback_tool)
        .collect();
    let binding = bind_callback_tools_for_spawn(
        host,
        CallbackToolSpawnRequest {
            session_id,
            provider: provider.clone(),
            requested_tools: offered.clone(),
            provider_registration_unavailable: None,
        },
    );
    assert_eq!(
        binding.admission(),
        &CallbackToolAdmission::Admitted { tools: offered }
    );
    BoundSpawn {
        session_id,
        provider,
        binding,
    }
}

// Sends `message` to the daemon's in-process server and reads its reply, `Null` for none.
async fn send_in_process(servers: &Arc<dyn SpawnInProcessToolServers>, message: &Value) -> Value {
    let raw = RawValue::from_string(message.to_string()).expect("the message is JSON");
    let reply = servers
        .handle(
            DAEMON_TOOL_SERVER_NAME.to_owned(),
            raw,
            None,
            Arc::new(Channel),
        )
        .await
        .expect("the server takes the message");
    reply.map_or(Value::Null, |reply| {
        serde_json::from_str(reply.get()).expect("the reply is JSON")
    })
}

// The reply in an answer's body, sent as JSON or as the event stream's one data line.
fn reply_of(body: &str) -> Value {
    let json = body
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(body);
    serde_json::from_str(json.trim()).expect("the reply is JSON")
}

// The tool names a `tools/list` reply lists, in its order.
fn listed_names(reply: &Value) -> Vec<&str> {
    reply["result"]["tools"]
        .as_array()
        .expect("the reply lists tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("each tool has a name"))
        .collect()
}

// Records whether the listener accepts at the port the data folder keeps, then builds the table's
// first driver.
fn build_after_checking_listener(services: &DriverServices) -> Arc<dyn ProviderDriver> {
    LISTENER_AT_FIRST_BUILD.get_or_init(|| accepts_at_kept_port(&services.data_folder));
    (PROVIDER_REGISTRATIONS[0].build)(services)
}

// Whether a listener accepts on loopback at the port kept in `data_folder`.
fn accepts_at_kept_port(data_folder: &Path) -> bool {
    std::fs::read_to_string(port_file_path(data_folder))
        .ok()
        .and_then(|port| port.trim().parse::<u16>().ok())
        .is_some_and(|port| TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok())
}
