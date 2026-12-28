//! An MCP server's reading as a driver reports it for its session leg, the bound every driver's
//! status reader puts a reported row through, and the leg-stamped update the daemon reads, keyed
//! per binding and server.

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::{BoxFuture, ready};
use serde_json::Value;
use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::{
    McpServerBindingRef, McpServerName, McpServerStatus, McpToolDescription, McpToolName,
    McpToolTitle,
};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{FreeFormText, is_ecmascript_whitespace};
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_std::keyed_lock::KeyHold;

use crate::driver::mcp_server::project_servers::ReportedToolServer;

pub use sidekicks_policy::tool_call_approval::{McpBindingLifetime, McpToolAnnotations};

/// The most code points of a provider's error text a reading keeps: room past the error-message
/// cap a notice applies when it sends the text.
pub const FAILURE_TEXT_MAX_CODE_POINTS: usize = 4 * ERROR_MESSAGE_MAX_LEN;

/// The same launch refusal for a session row and a direct resource request.
/// Callers supply a bounded, scrubbed cause.
pub fn sandbox_start_failure(cause: &str) -> String {
    format!("Couldn't start in the sandbox · {cause}")
}

/// What a provider reported about one MCP server for a session: a status it observed, or that it
/// switched the server off for this conversation or project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpServerReading {
    /// The server's connection status.
    Observed(McpServerStatus),
    /// The provider switched the server off for this conversation or project; it is not a status.
    SwitchedOff,
}

/// Stored settings keyed by the provider's effective server names for a single leg.
pub type McpToolOverrides = HashMap<McpServerName, Vec<McpToolOverride>>;

/// A leg's tool settings, each tied to the declaration read before fetching overrides.
#[derive(Clone, Debug, Default)]
pub struct McpToolSettings {
    /// The stored changes, only for servers with overrides.
    pub overrides: McpToolOverrides,
    /// The lifetime of each effective binding, including those using server defaults.
    pub lifetimes: HashMap<McpServerName, McpBindingLifetime>,
}

/// A server's listing keeps display text separate from the name used to call the tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpListedTool {
    /// The tool's name.
    pub name: McpToolName,
    /// The server's own title for this tool, when supplied.
    pub title: Option<McpToolTitle>,
    /// The server's description of the tool, as sent; `None` where it gives none.
    pub description: Option<McpToolDescription>,
    /// What the server says about the call for approval purposes.
    pub annotations: McpToolAnnotations,
}

/// What a driver reports for one MCP server: its name, bounded where the driver read it from
/// provider output, its reading, the provider's own error text and the server's tools where the
/// report lists them. It carries no leg identity:
/// the producer it goes to is bound to the leg at spawn, so a driver cannot report for another leg.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerStatusEmission {
    /// The server's name.
    pub server_name: McpServerName,
    /// What the provider reported.
    pub reading: McpServerReading,
    /// The provider's error text for the server, untrusted, sanitized before it was cut to a
    /// bound: its credentials, URL queries and paths outside a web address replaced.
    pub failure_text: Option<String>,
    /// The server's tools; `None` where the report carries no list, which is no claim that the
    /// server has none.
    pub tools: Option<Vec<McpListedTool>>,
}

/// One server's reading as the daemon reads it, stamped with the leg the producer was bound to.
/// A run has many bindings, so readings key per binding and server: a relaunched leg's census
/// replaces its predecessor's without touching a live leg's rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerStatusUpdate {
    /// The cause the daemon can identify from the server declaration and session place.
    pub failed_reason: Option<sidekicks_contracts::mcp::server::inventory::McpServerFailedReason>,
    /// The session.
    pub session_id: SessionId,
    /// The binding the producer was bound to.
    pub binding_id: RuntimeBindingId,
    /// The server's name.
    pub server_name: McpServerName,
    /// What the provider reported.
    pub reading: McpServerReading,
    /// The provider's error text for the server, untrusted, sanitized and cut to a bound.
    pub failure_text: Option<String>,
    /// The server's tools; `None` where the report carries no list.
    pub tools: Option<Vec<McpListedTool>>,
}

/// Which of the person's own servers a session's process starts switched off, for a provider whose
/// switch of a tool server is the project's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionSwitchOffs {
    /// The provider's own list for the session's project.
    Project,
    /// A chat's own, the servers the person switched off in it, as the chat's record keeps them.
    Chat(Vec<McpServerName>),
    /// A chat's own, whose record could not be read: the process starts with the list its home
    /// already holds.
    Unread,
}

/// The current owner of a verified declaration. Only a daemon route can reuse a connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum McpServerRoute {
    /// The provider must open this transport with its own authority.
    Native,
    /// The daemon can open this revision of the selected command or address.
    Fronted(blake3::Hash),
}

/// The status sink the daemon hands a driver, bound to the leg at spawn. Neither reporting method
/// returns anything or is awaited, so a slow reader cannot hold back the provider's status stream.
pub trait McpServerStatusSink: Send + Sync {
    /// The runtime binding whose process made this report.
    fn binding_id(&self) -> Option<RuntimeBindingId> {
        None
    }

    /// The project's attached root, including its place, when the session has one.
    fn project_root(&self) -> Option<PlacedPath> {
        None
    }

    /// Called before loading native declarations that remain fixed until process restart.
    fn begin_native_launch(&self) {}

    /// The declarations the provider resolves in this project before account overlays.
    fn resolved_server_bindings(&self) -> HashMap<McpServerName, McpServerBindingRef> {
        HashMap::new()
    }

    /// Replaces the bindings the provider itself reports for this leg.
    fn replace_reported_bindings(&self, _bindings: HashMap<McpServerName, McpServerBindingRef>) {}

    /// One approved declaration per server name. An opening supplies the session's
    /// saved switches. A live check uses the active conversation's own switches.
    fn configured_servers(
        &self,
        _account: sidekicks_contracts::provider::account::record::ProviderAccountId,
        _opening: Option<Vec<crate::driver::session_control::SessionToolServer>>,
    ) -> BoxFuture<'static, Result<Vec<super::read::McpConfiguredServer>, String>> {
        ready(Ok(Vec::new())).boxed()
    }

    /// A provider whose grants can change during a call checks its current table here.
    fn permits_binding(&self, _binding: &McpServerBindingRef) -> bool {
        true
    }

    /// Read the active selection. A withdrawn selection has no owner. An unreadable
    /// selection prevents reuse without retiring a previously admitted route.
    fn server_route(
        &self,
        _binding: McpServerBindingRef,
    ) -> BoxFuture<'static, Result<Option<McpServerRoute>, String>> {
        ready(Ok(None)).boxed()
    }

    /// Reads this leg's tool settings for exactly the effective bindings the provider named.
    fn read_tool_overrides(
        &self,
        _bindings: HashMap<McpServerName, McpServerBindingRef>,
    ) -> BoxFuture<'static, Result<McpToolSettings, String>> {
        ready(Ok(McpToolSettings::default())).boxed()
    }

    /// Reports what the provider said about one server on the sink's leg.
    fn report_status(&self, emission: McpServerStatusEmission);

    /// Ends the sink's leg: the driver calls it once, as the leg's provider process ends, and the
    /// daemon retires the leg's rows.
    fn end_leg(&self);

    /// Keeps `servers`, the whole list the leg's process last reported, for its session to list
    /// while no process runs; a driver whose switch of a tool server is the project's calls it as
    /// the list changes. A sink that keeps nothing drops it.
    fn keep_reported_servers(&self, _servers: Vec<ReportedToolServer>) {}

    /// Hold the session's own switch through the preference read and live application.
    /// A sink without a session record has no concurrent writer.
    fn hold_session_switch(&self) -> BoxFuture<'_, Option<KeyHold<'_, SessionId>>> {
        ready(None).boxed()
    }

    /// Which servers the leg's process starts switched off; a sink that keeps nothing answers the
    /// provider's own list for the project.
    fn read_switch_offs(&self) -> BoxFuture<'static, SessionSwitchOffs> {
        ready(SessionSwitchOffs::Project).boxed()
    }

    /// The person's servers whose `On for runs` is off, which no session of the app starts, by
    /// binding; a sink that keeps nothing answers none.
    fn read_servers_off_for_runs(
        &self,
    ) -> BoxFuture<'static, Result<Vec<McpServerBindingRef>, String>> {
        ready(Ok(Vec::new())).boxed()
    }
}

/// The status sink a driver's carriers hold, shared between the readers of one leg.
pub type McpServerStatusProducer = Arc<dyn McpServerStatusSink>;

/// A raw row, line or notification a driver's status reader could not turn into a bounded
/// emission. It is returned, never dropped, so a malformed row shows as a visible gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerStatusIngestRejection {
    /// Why the row was refused.
    pub reason: String,
}

/// What a driver's status reader made of one raw payload: the bounded emissions and the rows it
/// refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpServerStatusIngestResult {
    /// The rows that passed the bound.
    pub emissions: Vec<McpServerStatusEmission>,
    /// The rows refused, each with its reason.
    pub rejections: Vec<McpServerStatusIngestRejection>,
}

impl McpListedTool {
    /// Reject an invalid name. Keep the first usable title in MCP precedence order.
    pub fn bound(
        name: String,
        title: Option<&str>,
        annotation_title: Option<&str>,
        description: Option<&str>,
        annotations: McpToolAnnotations,
    ) -> Option<Self> {
        Some(Self {
            name: McpToolName::new(name).ok()?,
            title: title
                .and_then(tool_text)
                .or_else(|| annotation_title.and_then(tool_text)),
            description: description.and_then(tool_text),
            annotations,
        })
    }
}

// Leave out NULs and cut at a whole code point. A blank field leaves the listing intact.
fn tool_text<const MAX: usize>(text: &str) -> Option<FreeFormText<MAX>> {
    let bounded = text.chars().filter(|&c| c != '\0').take(MAX).collect();
    FreeFormText::new(bounded).ok()
}

impl McpServerStatusEmission {
    /// The server's name, which the daemon attributes to the binding a session serves it from.
    pub fn server_name(&self) -> &McpServerName {
        &self.server_name
    }

    /// An emission as a driver's status reader builds one, for the tests of the crates that
    /// apply emissions.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        server_name: McpServerName,
        reading: McpServerReading,
        failure_text: Option<String>,
        tools: Option<Vec<McpListedTool>>,
    ) -> Self {
        Self {
            server_name,
            reading,
            failure_text,
            tools,
        }
    }
}

impl McpServerStatusUpdate {
    /// Stamps a driver's emission with the session and binding of the leg its producer was bound
    /// to.
    pub fn new(
        session_id: SessionId,
        binding_id: RuntimeBindingId,
        emission: McpServerStatusEmission,
    ) -> Self {
        Self {
            session_id,
            binding_id,
            failed_reason: None,
            server_name: emission.server_name,
            reading: emission.reading,
            failure_text: emission.failure_text,
            tools: emission.tools,
        }
    }
}

/// Bounds one reported server: its name, its reading and its raw error text, carrying the tools
/// the report lists, `None` where it lists none. The name is untrusted provider output: one
/// that is not text, is blank, holds a NUL or passes its length bound comes back as a rejection
/// instead of reaching the leg's producer. The error text has its credentials scrubbed, its URL
/// queries stripped and its paths outside a web address redacted whole, so a cut cannot split one
/// past the sanitizer's reach, and is then capped in code points; one that is absent, not text or
/// blank after the cap reads `None`.
pub fn bound_mcp_server_status_emission(
    server_name: &Value,
    reading: McpServerReading,
    raw_failure_text: &Value,
    tools: Option<Vec<McpListedTool>>,
) -> Result<McpServerStatusEmission, McpServerStatusIngestRejection> {
    let Some(server_name) = server_name.as_str() else {
        return Err(McpServerStatusIngestRejection {
            reason: "MCP server-status emission rejected at the wire bound: the server name is \
                     not text"
                .to_owned(),
        });
    };
    let failure_text = raw_failure_text
        .as_str()
        .map(|text| sanitize_failure_reason(text, FAILURE_TEXT_MAX_CODE_POINTS))
        .filter(|text| !text.chars().all(is_ecmascript_whitespace));
    FreeFormText::new(server_name.to_owned())
        .map(|server_name| McpServerStatusEmission {
            server_name,
            reading,
            failure_text,
            tools,
        })
        .map_err(|text_failure| McpServerStatusIngestRejection {
            reason: format!(
                "MCP server-status emission rejected at the wire bound: the server name: \
                 {text_failure}"
            ),
        })
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use sidekicks_contracts::mcp::server::McpServerStatus;

    use super::{FAILURE_TEXT_MAX_CODE_POINTS, McpServerReading, bound_mcp_server_status_emission};

    // The error text leaves the bound with no credential, URL query or path: a token that straddles
    // the bound is scrubbed whole, since cut first its prefix would fall under the token pattern's
    // minimum length, and a program's path and a signed address's query are gone while the
    // address's host and path stay. Killed by the scrub, the query strip or the path redaction
    // dropped, and by the cut taken before them.
    #[test]
    fn a_failure_text_is_sanitized_whole_before_the_cut() {
        let bound = |raw: String| {
            bound_mcp_server_status_emission(
                &json!("github"),
                McpServerReading::Observed(McpServerStatus::Failed),
                &Value::String(raw),
                None,
            )
            .expect("the row passes the bound")
            .failure_text
            .expect("the error text is kept")
        };

        let straddling = bound(format!(
            "{} ghp_abcdefghijklmnop",
            "x".repeat(FAILURE_TEXT_MAX_CODE_POINTS - 8)
        ));
        assert!(!straddling.contains("ghp_"), "the token's prefix is kept");
        assert!(
            straddling.ends_with("***"),
            "{}",
            &straddling[straddling.len() - 16..]
        );

        let located = bound(
            "spawn /Users/alice/bin/notes-server ENOENT; SSE error at \
             https://mcp.example.com/sse?sig=signed-secret-value"
                .to_owned(),
        );
        for kept in [
            "/Users/alice",
            "notes-server",
            "sig=",
            "signed-secret-value",
        ] {
            assert!(!located.contains(kept), "{kept} is kept: {located}");
        }
        assert!(located.contains("https://mcp.example.com/sse"), "{located}");
    }
}
