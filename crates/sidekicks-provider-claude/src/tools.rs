//! Claude Code's tools: the catalog the driver reports with each tool's idempotency class (whether
//! a call may safely be repeated, shown on Settings › MCP servers), the built-in tools a person
//! picks for an agent, and the MCP server readings `system/init` and the `mcp_status` answer
//! report.
//!
//! Only pure reads of local state are `idempotent`; a wrongly permissive class tells the person a
//! repeat is safe when it is not. No entry is `compensable` (no built-in tool accepts a dedupe key)
//! or carries a description (that column holds the provider's own).

use std::collections::HashMap;

use serde_json::Value;
use sidekicks_contracts::agent::definition::{AgentNativeAccess, ToolName};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpServerStatus};
use sidekicks_contracts::provider::driver::tools::{
    IdempotencyClass, ProviderToolMetadata, SessionCallbackTool,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::mcp_server::status::{
    McpServerReading, McpServerStatusIngestRejection, McpServerStatusIngestResult,
    bound_mcp_server_status_emission,
};
use sidekicks_provider::driver::session_control::SubagentDefinition;
use sidekicks_provider::mcp::tool_name::{TOOL_SERVER_TOOL_PREFIX, compose_tool_server_tool_name};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;

use crate::hooks::registration::CLAUDE_HELPER_TOOL_NAME;
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::rules::{compose_claude_tool_server_name, is_claude_tool_server_rule};
use crate::session::transport::mcp_status::{ClaudeMcpServerStatus, ClaudeMcpStatusReply};
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;

/// The tools Claude Code adds to a helper whenever native memory is enabled.
pub(super) const MEMORY_TOOLS: [&str; 3] = ["Read", "Edit", "Write"];

/// The tools Claude Code carries itself, in its own names, each with the shared word for the tool
/// that the allowlist picker draws. Apart from the catalog, which names what a transcript reports.
pub(super) const CLAUDE_BUILT_IN_TOOLS: [(&str, &str); 13] = [
    ("MultiEdit", "Edit"),
    ("NotebookEdit", "Edit"),
    ("PowerShell", "Command"),
    (MEMORY_TOOLS[0], "Read"),
    (MEMORY_TOOLS[1], "Edit"),
    (MEMORY_TOOLS[2], "Write"),
    ("Bash", "Command"),
    (
        crate::hooks::command_capture::CLAUDE_MONITOR_TOOL_NAME,
        "Command",
    ),
    ("Glob", "ListFiles"),
    ("Grep", "Search"),
    ("WebFetch", "WebFetch"),
    ("WebSearch", "WebSearch"),
    (CLAUDE_HELPER_TOOL_NAME, "Agent"),
];

/// A bare picker name has exactly one meaning at registration and at dispatch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PortableTool {
    /// A tool Claude Code provides itself.
    Builtin,
    /// A callback on the in-process daemon server.
    Callback,
    /// A configured external server.
    Server,
}

/// Use Claude Code's own tools first, then the callbacks offered on this process.
pub(crate) fn portable_tool<'a>(
    name: &str,
    mut callbacks: impl Iterator<Item = &'a str>,
) -> PortableTool {
    if CLAUDE_BUILT_IN_TOOLS.iter().any(|&(own, _)| own == name) {
        PortableTool::Builtin
    } else if callbacks.any(|own| own == name) {
        PortableTool::Callback
    } else {
        PortableTool::Server
    }
}

/// Resolve the provider's actual registration. A portable name also needs a
/// unique bare label, even if plugin names have distinct provider prefixes.
pub(crate) fn server_name(
    bindings: &HashMap<McpServerName, McpServerBindingRef>,
    binding: &McpServerBindingRef,
    portable: bool,
) -> Option<McpServerName> {
    let name = McpServerName::new(claude_reported_server_name(binding)).ok()?;
    let selector = compose_claude_tool_server_name(name.as_str());
    (bindings.get(&name) == Some(binding)
        && selector != DAEMON_TOOL_SERVER_NAME
        && !bindings.iter().any(|(other, candidate)| {
            other != &name
                && ((portable && candidate.server_name() == binding.server_name())
                    || compose_claude_tool_server_name(other.as_str()) == selector)
        }))
    .then_some(name)
}

fn restricted(has_list: bool, access: Option<&AgentNativeAccess>) -> bool {
    has_list
        || access
            .and_then(|access| access.disallowed_tools.as_ref())
            .is_some_and(|rules| !rules.is_empty())
}

/// A native selector is meaningful only on the provider that read the source.
pub(crate) fn native_access(agent: &AgentSettings) -> Option<&AgentNativeAccess> {
    agent
        .native_access
        .as_ref()
        .filter(|access| access.provider_name.as_str() == crate::DESCRIPTOR.id)
}

fn selects(rule: &str, name: &str) -> bool {
    if rule == name || rule == "*" {
        return true;
    }
    if !name.starts_with(TOOL_SERVER_TOOL_PREFIX) {
        return false;
    }
    let Some(rule) = rule.strip_prefix(TOOL_SERVER_TOOL_PREFIX) else {
        return false;
    };
    if rule == "*" {
        return true;
    }
    let server = match rule.strip_suffix("__*") {
        Some(server) => server,
        None if !rule.contains("__") => rule,
        None => return false,
    };
    is_claude_tool_server_rule(name, server)
}

fn excluded(access: &AgentNativeAccess, name: &str) -> bool {
    access
        .disallowed_tools
        .iter()
        .flatten()
        .any(|rule| selects(rule.as_str(), name))
}

/// Match a real callback's qualified name. A bare native tool cannot grant an application tool.
pub(crate) fn native_callback(
    access: &AgentNativeAccess,
    tools: Option<&[ToolName]>,
    name: &str,
) -> Option<String> {
    let wire = compose_tool_server_tool_name(DAEMON_TOOL_SERVER_NAME, name);
    (!excluded(access, &wire)
        && tools.is_none_or(|list| list.iter().any(|rule| selects(rule.as_str(), &wire))))
    .then_some(wire)
}

/// The explicit list one agent runs under, with the callback tools admitted for this process.
pub(crate) struct ClaudeAgentTools<'a> {
    agent: &'a AgentSettings,
    callbacks: &'a [SessionCallbackTool],
}

impl<'a> ClaudeAgentTools<'a> {
    /// No list or exclusions leaves the provider's default tools intact.
    pub(crate) fn of(legs: &'a ClaudeSpawnBoundLegs) -> Option<Self> {
        let agent = legs.agent_settings.as_ref()?;
        if !restricted(agent.tool_allowlist.is_some(), native_access(agent)) {
            return None;
        }
        Some(Self {
            agent,
            callbacks: legs.callback_tools.as_deref().unwrap_or_default(),
        })
    }

    fn selection(&self, name: &str) -> PortableTool {
        portable_tool(name, self.callbacks.iter().map(|tool| tool.name.as_str()))
    }

    fn selected_servers(&self) -> impl Iterator<Item = &str> {
        self.agent
            .tool_allowlist
            .iter()
            .flatten()
            .map(ToolName::as_str)
            .filter(|name| self.selection(name) == PortableTool::Server)
    }

    /// Whether to consult this process's existing server sources.
    pub(crate) fn loads_servers(&self) -> bool {
        if let Some(access) = native_access(self.agent) {
            return !excluded(access, "mcp__*")
                && self
                    .agent
                    .tool_allowlist
                    .as_ref()
                    .is_none_or(|tools| tools.iter().any(|name| native_mcp(name.as_str())));
        }
        self.selected_servers().next().is_some()
    }

    /// Native selectors name individual tools or server groups. An application list
    /// names a whole configured server. Check the individual call again in the hook.
    pub(crate) fn allows_server(&self, name: &str) -> bool {
        if let Some(access) = native_access(self.agent) {
            let server = compose_claude_tool_server_name(name);
            return !excluded(access, &compose_tool_server_tool_name(&server, "*"))
                && self.agent.tool_allowlist.as_ref().is_none_or(|tools| {
                    tools.iter().any(|tool| {
                        matches!(tool.as_str(), "*" | "mcp__*")
                            || is_claude_tool_server_rule(tool.as_str(), &server)
                    })
                });
        }
        self.selected_servers().any(|server| server == name)
    }

    /// Portable lists use the selected declaration's short name. Native rules
    /// use the name including any plugin prefix from Claude Code's status.
    pub(crate) fn allows_binding(
        &self,
        bindings: &HashMap<McpServerName, McpServerBindingRef>,
        binding: &McpServerBindingRef,
    ) -> bool {
        let portable = native_access(self.agent).is_none();
        server_name(bindings, binding, portable).is_some_and(|reported| {
            self.allows_server(if portable {
                binding.server_name().as_str()
            } else {
                reported.as_str()
            })
        })
    }

    /// Managed servers and connectors can load independently of the process's command line.
    pub(crate) fn allows(&self, name: &str) -> bool {
        if let Some(access) = native_access(self.agent) {
            if excluded(access, name) {
                return false;
            }
            return self
                .agent
                .tool_allowlist
                .as_ref()
                .is_none_or(|tools| tools.iter().any(|rule| selects(rule.as_str(), name)));
        }
        if !name.starts_with(TOOL_SERVER_TOOL_PREFIX) {
            return self.agent.allows_tool(name);
        }
        self.callbacks.iter().any(|tool| {
            compose_tool_server_tool_name(DAEMON_TOOL_SERVER_NAME, &tool.name) == name
                && self.selection(&tool.name) == PortableTool::Callback
                && self.agent.allows_callback(&tool.name)
        })
    }
}

/// A helper can only narrow its conversation's selection. The native role
/// uses qualified selectors, while the shared picker names each callback.
pub(crate) struct BridgeTools<'a> {
    conversation: Option<ClaudeAgentTools<'a>>,
    helper: Option<&'a SubagentDefinition>,
    callbacks: Vec<String>,
}

impl<'a> BridgeTools<'a> {
    /// Borrow the exact role admitted at launch, even after a library edit.
    pub(crate) fn for_call(
        legs: &'a ClaudeSpawnBoundLegs,
        helper: Option<&'a SubagentDefinition>,
    ) -> Self {
        Self {
            conversation: ClaudeAgentTools::of(legs),
            helper,
            callbacks: crate::agent_list::bridge_listing(legs, None).callbacks,
        }
    }

    /// Default access imposes no further restrictions on an approved destination.
    pub(crate) fn restricted(&self) -> bool {
        self.conversation.is_some()
            || self.helper.is_some_and(|role| {
                restricted(
                    role.tools.is_some(),
                    role.native.as_ref().map(|native| &native.access),
                )
            })
    }

    fn helper_allows(&self, kind: PortableTool, shared: &str, wire: &str) -> bool {
        self.helper.is_none_or(|role| match &role.native {
            Some(native) => {
                !excluded(&native.access, wire)
                    && role
                        .tools
                        .as_ref()
                        .is_none_or(|rules| rules.iter().any(|rule| selects(rule, wire)))
            }
            None => role.tools.as_ref().is_none_or(|tools| {
                portable_tool(shared, self.callbacks.iter().map(String::as_str)) == kind
                    && tools.iter().any(|tool| tool == shared)
            }),
        })
    }

    /// The daemon's own registration, distinct from a similarly named external tool.
    pub(crate) fn allows_callback(&self, name: &str) -> bool {
        let wire = compose_tool_server_tool_name(DAEMON_TOOL_SERVER_NAME, name);
        self.callbacks.iter().any(|callback| callback == name)
            && self.helper_allows(PortableTool::Callback, name, &wire)
            && self
                .conversation
                .as_ref()
                .is_none_or(|tools| tools.allows(&wire))
    }

    fn exclusions(&self) -> impl Iterator<Item = &str> {
        let caller = self
            .conversation
            .as_ref()
            .and_then(|tools| native_access(tools.agent));
        let role = self
            .helper
            .and_then(|role| role.native.as_ref())
            .map(|native| &native.access);
        caller
            .into_iter()
            .chain(role)
            .flat_map(|access| access.disallowed_tools.iter().flatten())
            .map(|rule| rule.as_str())
    }

    /// A scoped native exclusion cannot become an unrestricted effect on a
    /// different provider, including through another tool with the same effect.
    pub(crate) fn allows_builtin(&self, name: &str) -> bool {
        let effect = |tool: &str| {
            CLAUDE_BUILT_IN_TOOLS
                .iter()
                .find_map(|&(own, effect)| (own == tool).then_some(effect))
        };
        self.helper_allows(PortableTool::Builtin, name, name)
            && self
                .conversation
                .as_ref()
                .is_none_or(|tools| tools.allows(name))
            && !self.exclusions().any(|rule| {
                effect(rule.split_once('(').map_or(rule, |(tool, _)| tool)) == effect(name)
            })
    }

    /// A hook consumes one qualified tool. A bridge grants a whole server, so
    /// any partial exclusion also rules out that broader delegation.
    pub(crate) fn allows_server(&self, binding: &McpServerBindingRef, tool: Option<&str>) -> bool {
        let reported = claude_reported_server_name(binding);
        let server = compose_claude_tool_server_name(&reported);
        let wire = compose_tool_server_tool_name(&server, tool.unwrap_or("*"));
        let name = binding.server_name().as_str();
        server != DAEMON_TOOL_SERVER_NAME
            && is_claude_tool_server_rule(&wire, &server)
            && self.helper_allows(PortableTool::Server, name, &wire)
            && self.conversation.as_ref().is_none_or(|tools| {
                if native_access(tools.agent).is_some() {
                    tools.allows(&wire)
                } else {
                    tools.allows_server(name)
                }
            })
            && (tool.is_some()
                || !self
                    .exclusions()
                    .any(|rule| is_claude_tool_server_rule(rule, &server)))
    }

    /// Portable roles identify servers by their unqualified picker name.
    pub(crate) fn needs_unique_name(&self) -> bool {
        self.helper
            .is_some_and(|role| role.native.is_none() && role.tools.is_some())
            || self
                .conversation
                .as_ref()
                .is_some_and(|tools| native_access(tools.agent).is_none())
    }
}

/// The native list uses qualified MCP names rather than bare server labels.
pub(crate) fn native_mcp(name: &str) -> bool {
    name == "*" || name.starts_with(TOOL_SERVER_TOOL_PREFIX)
}

// Each tool a transcript reports and its class. A tool the daemon cannot establish a repeat is
// safe for takes the default class, `manualReconcileOnly`.
const CLAUDE_TOOL_DECLARATIONS: [(&str, IdempotencyClass); 11] = [
    // Pure local reads: nothing observable changes, so a repeated call is safe.
    ("Read", IdempotencyClass::Idempotent),
    ("Glob", IdempotencyClass::Idempotent),
    ("Grep", IdempotencyClass::Idempotent),
    ("Bash", IdempotencyClass::ManualReconcileOnly),
    ("Write", IdempotencyClass::ManualReconcileOnly),
    ("Edit", IdempotencyClass::ManualReconcileOnly),
    ("NotebookEdit", IdempotencyClass::ManualReconcileOnly),
    ("WebFetch", IdempotencyClass::ManualReconcileOnly),
    ("WebSearch", IdempotencyClass::ManualReconcileOnly),
    ("TodoWrite", IdempotencyClass::ManualReconcileOnly),
    ("Agent", IdempotencyClass::ManualReconcileOnly),
];

/// The tool catalog the driver's capabilities report, each tool with its idempotency class.
pub(crate) fn claude_tool_metadata() -> Vec<ProviderToolMetadata> {
    CLAUDE_TOOL_DECLARATIONS
        .iter()
        .map(|&(name, idempotency_class)| ProviderToolMetadata {
            name: FreeFormText::new(name.to_owned())
                .expect("a catalog tool name is short, non-blank text"),
            idempotency_class,
            description: None,
        })
        .collect()
}

/// Reads the `system/init` frame's `mcp_servers` list as one reading per server, each with the
/// row's `error` text where it has one. A list that is not an array is one rejection with no
/// emissions, and a row that is not an object, or whose name fails the wire bound, is one
/// rejection; the rest are emitted.
pub(crate) fn normalize_claude_mcp_server_init_census(
    raw_servers: &Value,
) -> McpServerStatusIngestResult {
    let Some(raw_servers) = raw_servers.as_array() else {
        return McpServerStatusIngestResult {
            emissions: Vec::new(),
            rejections: vec![McpServerStatusIngestRejection {
                reason: "Claude Code's MCP server list is not an array; census skipped for this \
                         session."
                    .to_owned(),
            }],
        };
    };
    let mut result = McpServerStatusIngestResult::default();
    for raw_server in raw_servers {
        let Some(row) = raw_server.as_object() else {
            result.rejections.push(McpServerStatusIngestRejection {
                reason: "Claude Code's MCP server row is not an object; row skipped.".to_owned(),
            });
            continue;
        };
        let reading = map_claude_status_token(row.get("status").unwrap_or(&Value::Null));
        match bound_mcp_server_status_emission(
            row.get("name").unwrap_or(&Value::Null),
            reading,
            row.get("error").unwrap_or(&Value::Null),
            // The list names no tools.
            None,
        ) {
            Ok(emission) => result.emissions.push(emission),
            Err(rejection) => result.rejections.push(rejection),
        }
    }
    result
}

/// Reads an `mcp_status` answer's rows as one reading per server, each with its sanitized error
/// text and its tools, with their descriptions, where the row lists them; `None` for an answer
/// that carries no list. A row whose name fails the wire bound is one rejection; the rest are
/// emitted.
pub(crate) fn normalize_claude_mcp_status_reply(
    reply: &ClaudeMcpStatusReply,
) -> Option<McpServerStatusIngestResult> {
    let rows = &reply.servers.as_ref()?.0;
    let mut result = McpServerStatusIngestResult::default();
    for row in rows {
        let text_of = |text: &Option<String>| text.clone().map_or(Value::Null, Value::String);
        match bound_mcp_server_status_emission(
            &text_of(&row.name),
            claude_mcp_server_reading(row.status),
            &text_of(&row.error),
            row.tools.is_some().then(|| row.listed_tools()),
        ) {
            Ok(emission) => result.emissions.push(emission),
            Err(rejection) => result.rejections.push(rejection),
        }
    }
    Some(result)
}
// The reading of one status Claude Code sent for a server, the one map the `system/init` list and
// the `mcp_status` answer share: `disabled` is the server switched off for the project, not a
// status, and a status that is none of the five words (`None`) reads as `unknown`.
fn claude_mcp_server_reading(status: Option<ClaudeMcpServerStatus>) -> McpServerReading {
    match status {
        Some(ClaudeMcpServerStatus::Connected) => {
            McpServerReading::Observed(McpServerStatus::Connected)
        }
        Some(ClaudeMcpServerStatus::Failed) => McpServerReading::Observed(McpServerStatus::Failed),
        Some(ClaudeMcpServerStatus::NeedsAuth) => {
            McpServerReading::Observed(McpServerStatus::NeedsAuth)
        }
        Some(ClaudeMcpServerStatus::Pending) => {
            McpServerReading::Observed(McpServerStatus::Starting)
        }
        Some(ClaudeMcpServerStatus::Disabled) => McpServerReading::SwitchedOff,
        None => McpServerReading::Observed(McpServerStatus::Unknown),
    }
}

// A raw status word's reading; a value that is not text reads as `unknown`.
fn map_claude_status_token(raw_token: &Value) -> McpServerReading {
    claude_mcp_server_reading(
        raw_token
            .as_str()
            .and_then(ClaudeMcpServerStatus::from_word),
    )
}
