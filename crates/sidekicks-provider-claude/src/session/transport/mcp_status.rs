//! The `mcp_status` answer: each MCP server's name, status, error text, scope, source, transport,
//! configuration and tools as a Claude Code process reports them, the configuration read
//! down to its transport, its stripped address and its program, and the error text's credentials
//! scrubbed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::driver::mcp_server::address::{ServerAddressReading, read_server_address};
use sidekicks_provider::driver::mcp_server::resources::McpServerReach;
use sidekicks_provider::driver::mcp_server::status::{McpListedTool, McpToolAnnotations};
use sidekicks_provider::lenient_json::{Lenient, LenientElement, LenientList, read_lenient};
use sidekicks_provider::lenient_object;

use crate::mcp::config::{HTTP_TYPE, SSE_TYPE, STDIO_TYPE, normalize_transport_type};
use crate::mcp::timeouts::ClaudeMcpTimeouts;

/// An `mcp_status` answer: one row per MCP server the process holds, under `mcpServers`. Each
/// member is read leniently. A row's private transport stays in memory for this process alone.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ClaudeMcpStatusReply {
    /// The servers' rows; absent from an answer that carries no list.
    #[serde(rename = "mcpServers", default, deserialize_with = "read_lenient")]
    pub(crate) servers: Option<LenientList<ClaudeMcpServerStatusRow>>,
}

/// One MCP server's row in an `mcp_status` answer: its name, status, error text, scope, source,
/// transport, stripped configuration and tools; every other member is left unread.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeMcpServerStatusRow {
    /// The server's name as configured.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) name: Option<String>,
    /// The server's status; absent when it is none of the five words Claude Code sends.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) status: Option<ClaudeMcpServerStatus>,
    /// The server's error text, its credentials scrubbed as it is read.
    #[serde(default, deserialize_with = "read_scrubbed_text")]
    pub(crate) error: Option<String>,
    /// Where the server is configured (`user`, `project`, `local`, `claudeai`, `managed`, …), as
    /// sent.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) scope: Option<String>,
    /// Where the server's definition came from, as sent: `sdk`, `plugin`, or its scope. Claude
    /// Code keys trust on it rather than on the name; absent from a build that predates it.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) source: Option<String>,
    /// How Claude Code reaches the server, as sent (`stdio`, `http`, `sse`, `sdk`,
    /// `claudeai-proxy`, …).
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) transport: Option<String>,
    /// The server's configuration, its address stripped and folded as it is read.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) config: Option<ClaudeMcpServerStatusConfig>,
    /// The server's tools, sent while it is connected.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) tools: Option<LenientList<ClaudeMcpServerTool>>,
}

/// A tool's own name, display text and safety hints.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeMcpServerTool {
    /// The tool's name.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) name: Option<String>,
    // Claude does not guarantee a title in its status response.
    #[serde(default, deserialize_with = "read_lenient")]
    title: Option<String>,
    /// The server's description of the tool, as sent.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) description: Option<String>,
    #[serde(default)]
    annotations: Option<Box<RawValue>>,
}

// The annotation title is a display fallback. Only the safety fields go to policy.
#[derive(Default, Deserialize)]
struct ClaudeToolAnnotations {
    #[serde(default, deserialize_with = "read_lenient")]
    title: Option<String>,
    #[serde(flatten)]
    safety: Option<McpToolAnnotations>,
}

/// A row's `config` as read: its transport word, a connector's id, a remote server's address
/// stripped and folded, and a program's command and arguments. The private connection details
/// never leave the session. Its `Debug` prints the transport alone.
pub(crate) struct ClaudeMcpServerStatusConfig {
    /// The `type` as sent (`stdio`, `http`, `sse`, `claudeai-proxy`, …); absent for a program.
    pub(crate) transport: Option<String>,
    /// A connector's id, which its organization's connector list names it by.
    pub(crate) connector_id: Option<String>,
    /// A remote server's address, stripped, with its folded whole form held only in memory.
    pub(crate) address: Option<ServerAddressReading>,
    timeout: Option<u64>,
    url: Option<String>,
    headers: Option<Box<RawValue>>,
    has_headers_helper: bool,
    /// A program's command.
    pub(crate) command: Option<String>,
    /// A program's arguments.
    pub(crate) args: Option<Vec<String>>,
}

/// The exact command of a connected server. Arguments can contain credentials.
pub(crate) struct ClaudeMcpProgram {
    command: String,
    arguments: Vec<String>,
}

impl ClaudeMcpProgram {
    /// Compare after expansion, preserving argument boundaries and order.
    pub(crate) fn matches(&self, command: &str, arguments: &[String]) -> bool {
        self.command == command && self.arguments == arguments
    }
}

impl fmt::Debug for ClaudeMcpProgram {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaudeMcpProgram")
            .finish_non_exhaustive()
    }
}

type ProgramArguments = LenientList<LenientElement<String>>;

// The members of a row's `config` the read takes.
#[derive(Deserialize)]
struct ClaudeMcpServerStatusConfigMembers {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    transport: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    timeout: Option<u64>,
    #[serde(default, deserialize_with = "read_lenient")]
    url: Option<String>,
    #[serde(default)]
    headers: Option<Box<RawValue>>,
    #[serde(rename = "headersHelper", default)]
    headers_helper: Option<serde::de::IgnoredAny>,
    #[serde(default, deserialize_with = "read_lenient")]
    command: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    args: Option<LenientElement<ProgramArguments>>,
}

/// An MCP server's status as an `mcp_status` row sends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ClaudeMcpServerStatus {
    /// Connected.
    Connected,
    /// Could not start or broke.
    Failed,
    /// Waits for a sign-in.
    NeedsAuth,
    /// Starting.
    Pending,
    /// Switched off for the project.
    Disabled,
}

impl ClaudeMcpStatusReply {
    /// Reads an `mcp_status` answer; an absent one, or one that is no object, carries no list.
    pub(crate) fn read(reply: Option<&RawValue>) -> Self {
        reply
            .and_then(|reply| {
                let mut deserializer = serde_json::Deserializer::from_str(reply.get());
                <Self as Lenient>::read(&mut deserializer).ok().flatten()
            })
            .unwrap_or_default()
    }

    /// Only one connected native row can authorize a copy. Keep a queued read's identity
    /// through unchanged status refreshes, never through replacement or disconnection.
    pub(crate) fn update_programs(&self, programs: &mut HashMap<String, Arc<ClaudeMcpProgram>>) {
        let mut previous = std::mem::take(programs);
        let mut seen = HashSet::new();
        for row in self.servers.iter().flat_map(|servers| &servers.0) {
            let Some(name) = row.name.as_deref() else {
                continue;
            };
            if !seen.insert(name) {
                programs.remove(name);
                continue;
            }
            let Some(config) = &row.config else { continue };
            if row.status != Some(ClaudeMcpServerStatus::Connected)
                || row.transport.as_deref() != Some(STDIO_TYPE)
                || config
                    .transport
                    .as_deref()
                    .is_some_and(|kind| kind != STDIO_TYPE)
            {
                continue;
            }
            let (Some(command), Some(arguments)) = (&config.command, &config.args) else {
                continue;
            };
            let program = previous
                .remove(name)
                .filter(|previous| previous.matches(command, arguments))
                .unwrap_or_else(|| {
                    Arc::new(ClaudeMcpProgram {
                        command: command.clone(),
                        arguments: arguments.clone(),
                    })
                });
            programs.insert(name.to_owned(), program);
        }
    }
}

impl ClaudeMcpServerStatusRow {
    /// An in-process server has no independent declaration for a session to front.
    pub(crate) fn is_sdk(&self) -> bool {
        self.origin() == Some("sdk")
            || self.transport.as_deref() == Some("sdk")
            || self
                .config
                .as_ref()
                .is_some_and(|config| config.transport.as_deref() == Some("sdk"))
    }

    /// Where the server's definition came from: its `source`, or its `scope` where it sends none.
    pub(crate) fn origin(&self) -> Option<&str> {
        self.source.as_deref().or(self.scope.as_deref())
    }

    /// Only a bad name excludes a tool. Optional display text cannot change approval hints.
    pub(crate) fn listed_tools(&self) -> Vec<McpListedTool> {
        self.tools
            .iter()
            .flat_map(|tools| &tools.0)
            .filter_map(|tool| {
                let annotations = tool
                    .annotations
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<ClaudeToolAnnotations>(raw.get()).ok())
                    .unwrap_or_default();
                McpListedTool::bound(
                    tool.name.clone()?,
                    tool.title.as_deref(),
                    annotations.title.as_deref(),
                    tool.description.as_deref(),
                    annotations.safety.unwrap_or_default(),
                )
            })
            .collect()
    }
}

impl ClaudeMcpServerStatusConfig {
    /// The unredacted entry in the running process's own effective managed settings.
    pub(crate) fn read_managed(entry: serde_json::Value) -> Option<Self> {
        Self::read(entry).ok().flatten()
    }

    /// The private address and headers Claude Code reports for this sign-in only.
    /// Preserve header order for matching its own stored client. Never log either value.
    pub(crate) fn sign_in_endpoint(&self) -> Option<(McpServerAddress, Option<&RawValue>)> {
        if !matches!(
            normalize_transport_type(self.transport.as_deref()),
            Some(HTTP_TYPE | SSE_TYPE)
        ) {
            return None;
        }
        let url = self.url.as_deref()?;
        if url.contains("${") {
            return None;
        }
        Some((McpServerAddress::new(url)?, self.headers.as_deref()))
    }

    fn http_url(&self) -> Option<&str> {
        if self.has_headers_helper
            || normalize_transport_type(self.transport.as_deref()) != Some(HTTP_TYPE)
        {
            return None;
        }
        self.url.as_deref()
    }

    /// A declaration may only supply a missing timeout for this exact address.
    pub(crate) fn timeout_lookup_url(&self) -> Option<&str> {
        self.http_url().filter(|_| self.timeout.is_none())
    }

    /// The effective HTTP transport Claude Code loaded, with the provider's own expansion.
    pub(crate) fn http_reach(
        &self,
        distribution: Option<WslPlace>,
        timeouts: ClaudeMcpTimeouts,
        declared_timeout: Option<u64>,
    ) -> Option<McpServerReach> {
        let address = McpServerAddress::new(self.http_url()?)?;
        let headers = match &self.headers {
            Some(headers) => {
                serde_json::from_str::<BTreeMap<String, String>>(headers.get()).ok()?
            }
            None => BTreeMap::new(),
        };
        Some(McpServerReach::Address {
            startup_timeout: timeouts.startup,
            tool_timeout: timeouts.http(self.timeout.or(declared_timeout)),
            distribution,
            address,
            headers: headers.into_iter().collect(),
        })
    }
}

impl fmt::Debug for ClaudeMcpServerStatusConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClaudeMcpServerStatusConfig")
            .field("transport", &self.transport)
            .finish_non_exhaustive()
    }
}

impl Lenient for ClaudeMcpServerStatusConfig {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Self>, D::Error> {
        Ok(
            ClaudeMcpServerStatusConfigMembers::read(deserializer)?.map(|members| Self {
                transport: members.transport,
                connector_id: members.id,
                timeout: members.timeout,
                address: members.url.as_deref().map(read_server_address),
                url: members.url,
                headers: members.headers,
                has_headers_helper: members.headers_helper.is_some(),
                command: members.command,
                // Missing means no arguments. Never silently omit a malformed element
                // when comparing the provider's command with a private resource copy.
                args: match members.args {
                    None => Some(Vec::new()),
                    Some(list) => list
                        .0
                        .and_then(|args| args.0.into_iter().map(|arg| arg.0).collect()),
                },
            }),
        )
    }
}

impl ClaudeMcpServerStatus {
    /// Reads one status word, trimmed and lower-cased, as both the `system/init` list and the
    /// `mcp_status` answer send it; `None` for any other word.
    pub(crate) fn from_word(word: &str) -> Option<Self> {
        let word = word.trim_matches(is_ecmascript_whitespace).to_lowercase();
        Self::deserialize(
            IntoDeserializer::<serde::de::value::Error>::into_deserializer(word.as_str()),
        )
        .ok()
    }
}

impl Lenient for ClaudeMcpServerStatus {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Self>, D::Error> {
        Ok(String::read(deserializer)?.and_then(|word| Self::from_word(&word)))
    }
}

// A text member read leniently with its credentials scrubbed, so the raw text is never kept.
fn read_scrubbed_text<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(String::read(deserializer)?.map(|text| scrub_credentials(&text)))
}

lenient_object!(
    ClaudeMcpStatusReply,
    ClaudeMcpServerStatusRow,
    ClaudeMcpServerStatusConfigMembers,
    ClaudeMcpServerTool,
);
