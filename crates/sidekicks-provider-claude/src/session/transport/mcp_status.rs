//! The `mcp_status` answer: each MCP server's name, status, error text, scope, source, transport,
//! configuration and tools as a Claude Code process reports them, the configuration read
//! down to its transport, its stripped address and its program, and the error text's credentials
//! scrubbed.

use std::fmt;

use serde::de::IntoDeserializer;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::driver::mcp_server::address::{ServerAddressReading, read_server_address};
use sidekicks_provider::driver::mcp_server::status::McpListedTool;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;

use crate::mcp::config::STDIO_TYPE;

/// An `mcp_status` answer: one row per MCP server the process holds, under `mcpServers`. Each
/// member is read leniently, and a row's `config`, which can carry headers, addresses with their
/// credentials and sign-in settings, keeps no header and no address whole.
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
    /// The server's tools, each by name with its description; sent while it is connected.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) tools: Option<LenientList<ClaudeMcpServerTool>>,
}

/// One tool of an `mcp_status` row: its name and its server's description; its annotations and
/// metadata are left unread.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeMcpServerTool {
    /// The tool's name.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) name: Option<String>,
    /// The server's description of the tool, as sent.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) description: Option<String>,
}

/// A row's `config` as read: its transport word, a connector's id, a remote server's address
/// stripped and folded, and a program's command and arguments. Every header is left unread, the
/// whole address is dropped once folded, and its `Debug` prints the transport alone.
pub(crate) struct ClaudeMcpServerStatusConfig {
    /// The `type` as sent (`stdio`, `http`, `sse`, `claudeai-proxy`, …); absent for a program.
    pub(crate) transport: Option<String>,
    /// A connector's id, which its organization's connector list names it by.
    pub(crate) connector_id: Option<String>,
    /// A remote server's address, stripped, with its folded whole form held only in memory.
    pub(crate) address: Option<ServerAddressReading>,
    /// A program's command.
    pub(crate) command: Option<String>,
    /// A program's arguments.
    pub(crate) args: Option<Vec<String>>,
}

// The members of a row's `config` the read takes, the address whole only until it is folded.
#[derive(Deserialize)]
struct ClaudeMcpServerStatusConfigMembers {
    #[serde(rename = "type", default, deserialize_with = "read_lenient")]
    transport: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    url: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    command: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    args: Option<LenientList<String>>,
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

    /// The names of the servers Claude Code reports reaching over stdio, by the row's own
    /// `transport`.
    pub(crate) fn stdio_server_names(&self) -> impl Iterator<Item = &str> {
        self.servers
            .iter()
            .flat_map(|servers| &servers.0)
            .filter(|row| row.transport.as_deref() == Some(STDIO_TYPE))
            .filter_map(|row| row.name.as_deref())
    }
}

impl ClaudeMcpServerStatusRow {
    /// Where the server's definition came from: its `source`, or its `scope` where it sends none.
    pub(crate) fn origin(&self) -> Option<&str> {
        self.source.as_deref().or(self.scope.as_deref())
    }

    /// The row's tools whose names pass the wire bound, each with its description where it passes
    /// its own; empty where the row sends none.
    pub(crate) fn listed_tools(&self) -> Vec<McpListedTool> {
        self.tools
            .iter()
            .flat_map(|tools| &tools.0)
            .filter_map(|tool| McpListedTool::bound(tool.name.clone()?, tool.description.clone()))
            .collect()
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
                address: members.url.as_deref().map(read_server_address),
                command: members.command,
                args: members.args.map(|args| args.0),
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
