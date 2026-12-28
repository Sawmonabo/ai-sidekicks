//! What one working server of a session offers to attach, and a resource's content: the list or
//! the read its provider made for the daemon, or how the daemon reaches the server to make it
//! itself. A reach holds the server's values, so it lives only in memory, and its `Debug` prints
//! none of them.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use serde_with::base64::Base64;
use serde_with::serde_as;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::McpConnectionOrigin;
use sidekicks_contracts::session::controls::methods::SessionMcpResource;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_ipc::domain_error::DomainError;

use crate::driver::child_records::DaemonChildRecords;
use crate::driver::command_sandbox::stdio::StdioSandbox;
use crate::driver::contract::error::DriverError;
use crate::port::agent_hook::HookDispatch;
use crate::port::tool_server_route::FrontedConnection;

/// The provider process and declaration that authorize a resource read.
#[derive(Clone)]
pub struct McpResourceTarget {
    /// The binding the session serves this name from.
    pub binding: McpServerBindingRef,
    /// The transport and values selected for this read.
    pub reach: McpServerReach,
    /// Which server can supply the resource.
    pub access: McpResourceAccess,
}

/// The driver selects the route. A missing shared connection cannot open a private copy.
#[derive(Clone)]
pub enum McpResourceAccess {
    /// The registration held by this specific provider process.
    Shared(Arc<dyn FrontedConnection>),
    /// A one-shot connection under the provider registration that supplied the listing.
    Private(McpPrivateResource),
}

/// The original provider admission, retained only for a private connection.
#[derive(Clone)]
pub struct McpPrivateResource {
    /// The native connection and its owning process.
    pub origin: McpConnectionOrigin,
    /// Recheck that registration at launch and through the last reply.
    pub current: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// The sandbox and child registry for a workflow's local tool server.
#[derive(Clone)]
pub struct McpProgramSandbox {
    /// The provider's complete sandbox in the server's own place.
    pub command: StdioSandbox,
    /// Native process tracking for recovery and shutdown.
    pub records: Arc<dyn DaemonChildRecords>,
}

/// Authority to start a new transport after waiting for a worker or distribution.
#[derive(Clone)]
pub enum McpServerOpening {
    /// The hook's original handler, account and deadline.
    Hook(HookDispatch),
    /// The provider's live permission for a private resource connection.
    Resource(McpPrivateResource),
}

impl McpServerOpening {
    /// Check live evidence immediately before sending the command.
    pub fn check(&self) -> Result<(), &'static str> {
        match self {
            Self::Hook(hook) => hook.check(),
            Self::Resource(grant) if (grant.current)() => Ok(()),
            Self::Resource(_) => Err("The tool server changed before startup."),
        }
    }

    /// Recheck any stored authority after an asynchronous wait.
    pub async fn verify(&self) -> Result<(), DriverError> {
        match self {
            Self::Hook(hook) => hook.verify().await,
            Self::Resource(_) => self
                .check()
                .map_err(|error| DriverError::Internal(error.into())),
        }
    }

    /// Hook deadlines can end a blocked guest launch. Resource calls own their outer cancellation.
    pub(crate) async fn cancelled_or_expired(&self) {
        match self {
            Self::Hook(hook) => hook.cancelled_or_expired().await,
            Self::Resource(_) => std::future::pending().await,
        }
    }
}

impl fmt::Debug for McpResourceTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.reach.fmt(formatter)
    }
}

/// Where a session's server's resources come from, as its driver answers.
#[derive(Clone, Debug)]
pub enum McpResourceSource {
    /// The provider listed them itself.
    Listed {
        /// The resources it listed.
        resources: Vec<SessionMcpResource>,
        /// Whether every page was read; `false` where a page cap stopped the read.
        complete: bool,
    },
    /// The daemon reads them itself, reaching the server as the provider does.
    Reach(Box<McpResourceTarget>),
    /// The provider holds the server's sign-in or makes its credentials itself, which the daemon
    /// never reads, so the daemon cannot reach it.
    SignedInByProvider,
}

/// One content a server's `resources/read` answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpResourceContent {
    /// A text content as the server sent it.
    Text {
        /// The content's own address.
        uri: String,
        /// The media type the server declared, advisory only.
        mime_type: Option<String>,
        /// The text.
        text: String,
    },
    /// A blob content, decoded from its base64.
    Blob {
        /// The content's own address.
        uri: String,
        /// The media type the server declared, advisory only.
        mime_type: Option<String>,
        /// The decoded bytes.
        bytes: Vec<u8>,
    },
}

/// A provider reads its own URI or resolves the registration behind a daemon listing.
pub enum McpResourceRead {
    /// A resource on the provider's own conversation.
    Native(String),
    /// A listing on a shared connection or a private copy of a native server.
    Listed(McpConnectionOrigin),
}

/// Where a session's server's resource content comes from, as its driver answers.
#[derive(Clone, Debug)]
pub enum McpResourceReadSource {
    /// The provider read it itself.
    Read(Vec<McpResourceContent>),
    /// The daemon reads it itself over the same reach the list uses.
    Reach(Box<McpResourceTarget>),
    /// The provider holds the server's sign-in; the daemon never reads it.
    SignedInByProvider,
}

/// The context for a driver to resolve one granted server, including its provider environment.
/// The environment stays in memory, never in the inventory, command receipt or logs.
pub struct McpServerLaunch {
    /// Whether the workflow needs the driver's own sandbox settings for a local server.
    pub sandboxed: bool,
    /// The Linux home and placement for a session or workflow running in a distribution.
    pub guest: Option<std::sync::Arc<crate::wsl::GuestHome>>,
    /// The exact provider, scope and name selected for this call.
    pub binding: McpServerBindingRef,
    /// The account whose policy and declarations authorized this launch.
    pub provider_account_id: Option<ProviderAccountId>,
    /// The declaration's root, or the project whose config selected the plugin.
    pub root_folder: Option<PathBuf>,
    /// The complete provider entry or installed plugin selected for a workflow.
    pub entry_revision: Option<blake3::Hash>,
    /// The directory where this conversation runs.
    pub working_folder: PathBuf,
    /// The conversation command environment with the driver's withheld variables removed.
    pub environment: Vec<(String, String)>,
}

/// The driver's effective time limits for a tool call, including its input rounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpToolTimeout {
    /// Count time spent executing, pausing for questions. Each accepted task request
    /// gets the full limit again.
    Active(Duration),
    /// A hard deadline even during questions, with an optional shorter silence limit.
    WallClock {
        /// Maximum duration regardless of progress.
        limit: Duration,
        /// Time without an answer or progress. Absent when idle checks are disabled.
        idle: Option<Duration>,
    },
}

/// How the daemon reaches a server as its provider would. It holds values, so its `Debug` prints
/// only which kind of reach it is.
#[derive(Clone, PartialEq)]
pub enum McpServerReach {
    /// A program the daemon starts and talks to over its standard input and output.
    Stdio {
        /// The provider's configured budget for launch, initialization and discovery.
        startup_timeout: Option<Duration>,
        /// Time allowed for a call on this transport.
        tool_timeout: McpToolTimeout,
        /// Personal sandbox profiles the driver applies at launch, in inheritance order.
        sandbox_profiles: Vec<Value>,
        /// The distribution that owns the child's paths and process group, if any.
        distribution: Option<WslPlace>,
        /// The program, as the server's entry names it.
        program: String,
        /// Its arguments.
        arguments: Vec<String>,
        /// The environment of the provider's process, which the provider starts it in.
        process_environment: Vec<(String, String)>,
        /// The entry's own values, laid over the process's.
        server_environment: Vec<(String, String)>,
        /// The folder it starts in.
        working_folder: Option<PathBuf>,
    },
    /// A server at an address.
    Address {
        /// The provider's configured budget for connection, initialization and discovery.
        startup_timeout: Option<Duration>,
        /// Time allowed for a call on this transport.
        tool_timeout: McpToolTimeout,
        /// The distribution whose loopback this address refers to, if any.
        distribution: Option<WslPlace>,
        /// The address.
        address: McpServerAddress,
        /// A private connection to this OAuth server requires an active app grant.
        requires_sign_in: bool,
        /// The headers each request carries, values included.
        headers: Vec<(String, String)>,
    },
}

// One resource as MCP's `Resource` writes it; members the list does not show are ignored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListedResource {
    uri: String,
    name: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    mime_type: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

// One content as MCP's `TextResourceContents` or `BlobResourceContents` writes it.
#[serde_as]
#[derive(Deserialize)]
#[serde(untagged)]
enum ReadContent {
    Text {
        uri: String,
        #[serde(default, rename = "mimeType")]
        mime_type: Option<String>,
        text: String,
    },
    Blob {
        uri: String,
        #[serde(default, rename = "mimeType")]
        mime_type: Option<String>,
        #[serde_as(as = "Base64")]
        blob: Vec<u8>,
    },
}

/// The refusal of `server_name`, which is not one of the session's tool servers:
/// `mcp.server.notRunning`.
pub fn not_a_session_server(server_name: &McpServerName) -> DomainError {
    DomainError::new(
        format!(
            "{} is not one of this session's tool servers",
            server_name.as_str()
        ),
        RefusalCode::McpServerNotRunning,
    )
}

/// `resource`, one resource as MCP's `Resource` writes it, as the attachment list shows it;
/// `None` for one that does not read as a resource or whose address or name is blank, which the
/// list leaves out. A blank title, description or media type, or a size past the safe integers,
/// is left off alone.
pub fn read_listed_mcp_resource(resource: Value) -> Option<SessionMcpResource> {
    let listed: ListedResource = serde_json::from_value(resource).ok()?;
    Some(SessionMcpResource {
        origin: None,
        uri: ComposedText::new(listed.uri)?,
        name: ComposedText::new(listed.name)?,
        title: listed.title.and_then(ComposedText::new),
        description: listed.description.and_then(ComposedText::new),
        mime_type: listed.mime_type.and_then(ComposedText::new),
        size: listed.size.and_then(SafeInt::new),
    })
}

/// `content`, one content as MCP's `resources/read` writes it, text or a base64 blob decoded to
/// its bytes; `None` for one that is neither or whose blob is not base64, which fails the read.
pub fn read_mcp_resource_content(content: Value) -> Option<McpResourceContent> {
    Some(match serde_json::from_value::<ReadContent>(content).ok()? {
        ReadContent::Text {
            uri,
            mime_type,
            text,
        } => McpResourceContent::Text {
            uri,
            mime_type,
            text,
        },
        ReadContent::Blob {
            uri,
            mime_type,
            blob,
        } => McpResourceContent::Blob {
            uri,
            mime_type,
            bytes: blob,
        },
    })
}

impl McpServerReach {
    /// The current call budget can change independently of the open transport.
    pub fn tool_timeout(&self) -> McpToolTimeout {
        match self {
            Self::Stdio { tool_timeout, .. } | Self::Address { tool_timeout, .. } => *tool_timeout,
        }
    }
}

impl fmt::Debug for McpServerReach {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio { .. } => formatter.write_str("McpServerReach::Stdio(..)"),
            Self::Address { .. } => formatter.write_str("McpServerReach::Address(..)"),
        }
    }
}
