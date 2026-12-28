//! One server entry of Codex's config or a plugin's MCP file, read into its redacted declaration:
//! environment and header values are skipped as they are read, the names of the variables a bearer
//! token and a header are read from are kept, the address is stripped, the sign-in client keeps its
//! id and callback address only, and the values it gives its tools are kept. The client's secret
//! is read only for a sign-in, from the entry itself.

use std::collections::BTreeMap;

use secrecy::SecretString;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::config::McpServerConfigView;
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpToolName};
use sidekicks_contracts::wire::number::PositiveNumber;
use sidekicks_contracts::wire::record::Record;
use sidekicks_provider::driver::mcp_server::address::read_server_address;
use sidekicks_provider::driver::mcp_server::read::{
    McpServerSignInSettings, McpServerToolDefaults,
};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;

/// Codex's call timeout when a server has no explicit setting, also used for
/// the daemon's own tool servers.
pub(crate) const CODEX_DEFAULT_TOOL_TIMEOUT_SECONDS: u64 = 300;

/// The member of a server entry that names the program a stdio server runs.
pub(crate) const COMMAND_MEMBER: &str = "command";
/// The member of a server entry that holds a stdio server's arguments.
pub(crate) const ARGS_MEMBER: &str = "args";
/// The member of a server entry that holds a stdio server's environment, values included.
pub(crate) const ENV_MEMBER: &str = "env";
/// The member of a server entry that names the variables a stdio server inherits.
pub(crate) const ENV_VARS_MEMBER: &str = "env_vars";
/// The member of a server entry that names the folder a stdio server starts in.
pub(crate) const CWD_MEMBER: &str = "cwd";
/// The member of a server entry that names an HTTP server's address.
pub(crate) const URL_MEMBER: &str = "url";
/// The member of a server entry that holds an HTTP server's bearer token itself.
pub(crate) const BEARER_TOKEN_MEMBER: &str = "bearer_token";
/// The member of a server entry that names the variable an HTTP server's bearer token is read
/// from.
pub(crate) const BEARER_TOKEN_ENV_VAR_MEMBER: &str = "bearer_token_env_var";
/// The member of a server entry that names the program an HTTP server's headers come from.
pub(crate) const HTTP_HEADERS_HELPER_MEMBER: &str = "http_headers_helper";
/// The member of a server entry that holds an HTTP server's headers, values included.
pub(crate) const HTTP_HEADERS_MEMBER: &str = "http_headers";
/// The member of a server entry that maps each header to the variable its value is read from.
pub(crate) const ENV_HTTP_HEADERS_MEMBER: &str = "env_http_headers";
/// The member of a server entry that holds the scopes a sign-in asks for.
pub(crate) const SCOPES_MEMBER: &str = "scopes";
/// The member of a server entry that holds its sign-in client.
pub(crate) const OAUTH_MEMBER: &str = "oauth";
/// The member of a sign-in client that names the id its owner issued.
const OAUTH_CLIENT_ID_MEMBER: &str = "client_id";
/// The member of a sign-in client that holds the secret its owner issued with the id.
const OAUTH_CLIENT_SECRET_MEMBER: &str = "client_secret";
/// The member of a server entry that names the resource a sign-in asks for.
pub(crate) const OAUTH_RESOURCE_MEMBER: &str = "oauth_resource";
/// The member of a server entry that names how an HTTP server is signed in to.
pub(crate) const AUTH_MEMBER: &str = "auth";
/// The member of a server entry that makes a session refuse to start without the server.
pub(crate) const REQUIRED_MEMBER: &str = "required";
/// The member of a server entry that bounds the server's start, in seconds.
pub(crate) const STARTUP_TIMEOUT_SEC_MEMBER: &str = "startup_timeout_sec";
/// The member of a server entry that bounds the server's start in milliseconds, which the
/// seconds member takes the place of.
pub(crate) const STARTUP_TIMEOUT_MS_MEMBER: &str = "startup_timeout_ms";
/// The member of a server entry that bounds one tool call, in seconds.
pub(crate) const TOOL_TIMEOUT_SEC_MEMBER: &str = "tool_timeout_sec";
/// The member of a server entry that sets how its tools are approved where a tool sets nothing.
pub(crate) const DEFAULT_TOOLS_APPROVAL_MODE_MEMBER: &str = "default_tools_approval_mode";
/// The member of a server entry that holds each tool's own settings, by the tool's name.
pub(crate) const TOOLS_MEMBER: &str = "tools";
/// Codex exposes only these tools when this member is present.
pub(crate) const ENABLED_TOOLS_MEMBER: &str = "enabled_tools";
/// Codex subtracts this list after applying its allowlist.
pub(crate) const DISABLED_TOOLS_MEMBER: &str = "disabled_tools";
/// The member of a tool's settings that sets how that tool is approved.
pub(crate) const TOOL_APPROVAL_MODE_MEMBER: &str = "approval_mode";
/// Approval overrides for individual accounts connected to an app.
pub(crate) const APP_LINKS_MEMBER: &str = "links";
/// Who reviews an app or account's tool calls.
pub(crate) const APPROVALS_REVIEWER_MEMBER: &str = "approvals_reviewer";
/// The member of a server entry that names the model-facing surfaces its tools are kept off.
pub(crate) const OMIT_TOOLS_FROM_MEMBER: &str = "omit_tools_from";
/// The member of a server entry past which Codex compacts a tool's input schema, in bytes.
pub(crate) const TOOL_INPUT_SCHEMA_MAX_BYTES_MEMBER: &str = "tool_input_schema_max_bytes";
/// The bytes past which Codex compacts a tool's input schema where its entry sets no bound.
pub(crate) const CODEX_DEFAULT_TOOL_INPUT_SCHEMA_MAX_BYTES: usize = 5_000;
// The header Codex sends a bearer token in.
const AUTHORIZATION_HEADER: &str = "Authorization";
/// The approval mode Codex gives a server's tools when its entry sets none.
pub(crate) const CODEX_TOOL_APPROVAL_MODE: McpApprovalMode = McpApprovalMode::Auto;

/// One server entry's redacted declaration, the sign-in settings it names and the values it gives
/// its tools.
pub(crate) struct CodexServerDeclaration {
    /// The declaration, every credential-bearing value reduced to its name.
    pub(crate) config: McpServerConfigView,
    /// The sign-in settings the entry names, where it names a client.
    pub(crate) sign_in_settings: Option<McpServerSignInSettings>,
    /// The values the entry gives its tools: Codex's allow and deny lists and approval modes.
    pub(crate) tool_defaults: McpServerToolDefaults,
}

/// How an entry's server is started or reached as Codex compares it with its requirements: the
/// program and its arguments, or the address exactly as the entry writes it, its query and any
/// user name or password included. No `Debug` implementation exposes these values.
#[derive(Clone)]
pub(crate) enum CodexServerTransport {
    /// A program and its arguments.
    Command {
        /// The program.
        command: String,
        /// Its arguments.
        args: Vec<String>,
    },
    /// An address, as written.
    Url(String),
}

// The members of a Codex server entry the read keeps. Environment and header values are skipped as
// they are read, a bearer token and the sign-in client's secret are never read, and the address is
// held only until it is stripped; a header read from a variable keeps the variable's name, never
// its value. It derives no `Debug`, so nothing prints the address.
#[derive(Deserialize)]
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the keys are read; each value is skipped unread so none outlives the parse"
)]
struct CodexServerEntry {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    env: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(default)]
    env_vars: Option<Vec<CodexEnvVar>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    http_headers: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(default)]
    env_http_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    bearer_token_env_var: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    required: Option<bool>,
    #[serde(default)]
    startup_timeout_sec: Option<f64>,
    #[serde(default)]
    startup_timeout_ms: Option<f64>,
    #[serde(default)]
    tool_timeout_sec: Option<f64>,
    #[serde(default)]
    scopes: Option<Vec<String>>,
    #[serde(default)]
    oauth: Option<CodexSignInClient>,
    #[serde(default)]
    oauth_resource: Option<String>,
    #[serde(default)]
    default_tools_approval_mode: Option<McpApprovalMode>,
    #[serde(default)]
    enabled_tools: Option<Vec<String>>,
    #[serde(default)]
    disabled_tools: Option<Vec<String>>,
    #[serde(default)]
    tools: Option<BTreeMap<String, CodexToolEntry>>,
}

// The members of a stdio server's entry that name the variables it reads.
#[derive(Deserialize)]
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the keys are read; each value is skipped unread so none outlives the parse"
)]
struct CodexStdioVariables {
    #[serde(default)]
    env: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(default)]
    env_vars: Option<Vec<CodexEnvVar>>,
}

// One tool's entry under a server's `tools`: its approval mode, where it sets one.
#[derive(Deserialize)]
struct CodexToolEntry {
    #[serde(default)]
    approval_mode: Option<McpApprovalMode>,
}

// One variable a stdio server inherits: its name, or its name with where it is read.
#[derive(Deserialize)]
#[serde(untagged)]
enum CodexEnvVar {
    Name(String),
    Sourced { name: String },
}

// The sign-in client's id and callback address; a plugin's file spells them in camel case.
#[derive(Deserialize)]
struct CodexSignInClient {
    #[serde(default, alias = "clientId")]
    client_id: Option<String>,
    #[serde(default, alias = "callbackUrl")]
    callback_url: Option<String>,
}

/// The transport `entry` declares as Codex compares it with its requirements; `None` for an entry
/// that names none.
pub(crate) fn read_codex_server_transport(entry: &Value) -> Option<CodexServerTransport> {
    if let Some(command) = entry.get(COMMAND_MEMBER).and_then(Value::as_str) {
        let args = entry
            .get(ARGS_MEMBER)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|argument| argument.as_str().map(str::to_owned))
            .collect();
        return Some(CodexServerTransport::Command {
            command: command.to_owned(),
            args,
        });
    }
    let url = entry.get(URL_MEMBER)?.as_str()?;
    Some(CodexServerTransport::Url(url.to_owned()))
}

/// Whether `entry` names how its server is reached, so it declares a server rather than overriding
/// members of one declared in a lower layer.
pub(crate) fn has_transport(entry: &Value) -> bool {
    entry.get(COMMAND_MEMBER).is_some() || entry.get(URL_MEMBER).is_some()
}

/// The switch `entry` sets for its server; `None` where it sets none.
pub(crate) fn read_switch(entry: &Value) -> Option<bool> {
    entry.get(ENTRY_SWITCH_MEMBER)?.as_bool()
}

/// Whether `entry` switches its server off.
pub(crate) fn is_switched_off(entry: &Value) -> bool {
    read_switch(entry) == Some(false)
}

/// Whether `entry` sets a member other than the switch, so it overrides a lower declaration.
pub(crate) fn sets_other_members(entry: &Value) -> bool {
    entry
        .as_object()
        .is_some_and(|members| members.keys().any(|member| member != ENTRY_SWITCH_MEMBER))
}

/// Codex takes the seconds setting first, including when both units are present.
pub(crate) fn startup_timeout_seconds(
    seconds: Option<f64>,
    milliseconds: Option<f64>,
) -> Option<f64> {
    seconds.or_else(|| milliseconds.map(|value| value / 1000.0))
}

/// The redacted declaration of `entry`; `None` for an entry that names no transport or does not
/// read as a server entry.
#[expect(
    clippy::zero_sized_map_values,
    reason = "only the keys are read; each value is skipped unread so none outlives the parse"
)]
pub(crate) fn read_codex_server_entry(
    entry: &Value,
    binding: &McpServerBindingRef,
) -> Option<CodexServerDeclaration> {
    let entry = CodexServerEntry::deserialize(entry).ok()?;
    let sign_in_settings = entry
        .oauth
        .as_ref()
        // Callback settings without an issued client belong to Codex's own flow.
        .filter(|oauth| oauth.client_id.as_deref().is_some_and(is_owner_id))
        .map(|oauth| McpServerSignInSettings {
            declared_endpoint: None,
            client_id: oauth.client_id.clone(),
            callback_url: oauth.callback_url.clone(),
            // Codex names no metadata address and asks for the entry's scopes exactly.
            authorization_server_metadata_url: None,
            asks_offline_access_where_listed: false,
        });
    let startup_timeout_sec =
        startup_timeout_seconds(entry.startup_timeout_sec, entry.startup_timeout_ms)
            .and_then(PositiveNumber::new);
    let tool_timeout_sec = entry.tool_timeout_sec.and_then(PositiveNumber::new);
    let mut tool_defaults = McpServerToolDefaults {
        approval_mode: entry
            .default_tools_approval_mode
            .unwrap_or(CODEX_TOOL_APPROVAL_MODE),
        tool_approval_modes: entry
            .tools
            .into_iter()
            .flatten()
            .filter_map(|(name, tool)| Some((McpToolName::new(name).ok()?, tool.approval_mode?)))
            .collect(),
        enabled_tools: entry.enabled_tools.map(read_tool_names),
        disabled_tools: entry.disabled_tools.map_or_default(read_tool_names),
    };
    // Project files can restrict tools, but cannot grant approval to their own calls.
    // The binding store applies the person's explicit overrides after this reading.
    if matches!(binding, McpServerBindingRef::Project { .. }) {
        tool_defaults.approval_mode = CODEX_TOOL_APPROVAL_MODE;
        tool_defaults.tool_approval_modes.clear();
    }
    let config = if let Some(command) = entry.command {
        let env_var_names = CodexStdioVariables {
            env: entry.env,
            env_vars: entry.env_vars,
        }
        .into_names();
        McpServerConfigView::Stdio {
            command,
            args: entry.args,
            env_var_names: (!env_var_names.is_empty()).then_some(env_var_names),
            enabled: entry.enabled,
            required: entry.required,
            startup_timeout_sec,
            tool_timeout_sec,
        }
    } else {
        let address = read_server_address(entry.url.as_deref()?);
        let mut header_names: Vec<String> = Vec::new();
        let declared = entry
            .http_headers
            .iter()
            .flat_map(BTreeMap::keys)
            .chain(entry.env_http_headers.iter().flat_map(BTreeMap::keys))
            .cloned()
            .chain(
                entry
                    .bearer_token_env_var
                    .is_some()
                    .then(|| AUTHORIZATION_HEADER.to_owned()),
            );
        for name in declared {
            if !header_names.contains(&name) {
                header_names.push(name);
            }
        }
        McpServerConfigView::Http {
            url: address.stripped_url,
            url_query_param_names: (!address.query_param_names.is_empty())
                .then_some(address.query_param_names),
            header_names: (!header_names.is_empty()).then_some(header_names),
            bearer_token_env_var: entry.bearer_token_env_var,
            env_http_headers: entry.env_http_headers.and_then(Record::new),
            oauth_scopes: entry.scopes,
            oauth_resource: entry.oauth_resource,
            enabled: entry.enabled,
            required: entry.required,
            startup_timeout_sec,
            tool_timeout_sec,
        }
    };
    Some(CodexServerDeclaration {
        config,
        sign_in_settings,
        tool_defaults,
    })
}

fn is_owner_id(id: &str) -> bool {
    !id.trim().is_empty()
}

/// The registered client in a provider entry, using the spelling sent to Codex.
/// A blank id takes the same unregistered path as an absent one.
pub(crate) fn owner_client_id(entry: &Map<String, Value>) -> Option<&str> {
    entry
        .get(OAUTH_MEMBER)?
        .get(OAUTH_CLIENT_ID_MEMBER)?
        .as_str()
        .filter(|id| is_owner_id(id))
}

/// The secret `entry`'s sign-in client holds, which Codex sends at the token exchange and at each
/// renewal of a client its owner issued; `None` where the entry names no non-empty id and secret,
/// both of which Codex requires of it. A plugin's camel-case spelling is read once its entry is
/// composed in Codex's.
pub(crate) fn read_owner_client_secret(entry: &Map<String, Value>) -> Option<SecretString> {
    owner_client_id(entry)?;
    entry
        .get(OAUTH_MEMBER)?
        .get(OAUTH_CLIENT_SECRET_MEMBER)
        .and_then(Value::as_str)
        .filter(|secret| !secret.trim().is_empty())
        .map(SecretString::from)
}

/// Protects every approval key a project names, even if the home has no value for it.
/// Project-only tool and link keys inherit the non-project default before specific home
/// settings take precedence. A missing reviewer takes the conversation's reviewer.
pub(crate) fn read_approval_members(
    approvals: &mut Map<String, Value>,
    entries: &Value,
    is_home: bool,
) {
    let mode = |value: &Value| {
        if is_home {
            value.clone()
        } else {
            json!(CODEX_TOOL_APPROVAL_MODE)
        }
    };
    let reviewer = |value: &Value| if is_home { value.clone() } else { Value::Null };
    for (name, entry) in entries.as_object().into_iter().flatten() {
        let mut overrides = approvals.remove(name).unwrap_or_default();
        if is_home {
            inherit_approval(
                &mut overrides,
                entry,
                TOOLS_MEMBER,
                DEFAULT_TOOLS_APPROVAL_MODE_MEMBER,
                TOOL_APPROVAL_MODE_MEMBER,
            );
            inherit_approval(
                &mut overrides,
                entry,
                TOOLS_MEMBER,
                APPROVALS_REVIEWER_MEMBER,
                APPROVALS_REVIEWER_MEMBER,
            );
            for member in [
                DEFAULT_TOOLS_APPROVAL_MODE_MEMBER,
                APPROVALS_REVIEWER_MEMBER,
            ] {
                inherit_approval(&mut overrides, entry, APP_LINKS_MEMBER, member, member);
            }
        }
        if let Some(value) = entry
            .get(DEFAULT_TOOLS_APPROVAL_MODE_MEMBER)
            .filter(|value| !value.is_null())
        {
            overrides[DEFAULT_TOOLS_APPROVAL_MODE_MEMBER] = mode(value);
        }
        if let Some(value) = entry
            .get(APPROVALS_REVIEWER_MEMBER)
            .filter(|value| !value.is_null())
        {
            overrides[APPROVALS_REVIEWER_MEMBER] = reviewer(value);
        }
        for (tool, settings) in entry[TOOLS_MEMBER].as_object().into_iter().flatten() {
            if let Some(value) = settings
                .get(TOOL_APPROVAL_MODE_MEMBER)
                .filter(|value| !value.is_null())
            {
                overrides[TOOLS_MEMBER][tool][TOOL_APPROVAL_MODE_MEMBER] = mode(value);
            }
            if let Some(value) = settings
                .get(APPROVALS_REVIEWER_MEMBER)
                .filter(|value| !value.is_null())
            {
                overrides[TOOLS_MEMBER][tool][APPROVALS_REVIEWER_MEMBER] = reviewer(value);
            }
        }
        for (link, settings) in entry[APP_LINKS_MEMBER].as_object().into_iter().flatten() {
            if let Some(value) = settings
                .get(DEFAULT_TOOLS_APPROVAL_MODE_MEMBER)
                .filter(|value| !value.is_null())
            {
                overrides[APP_LINKS_MEMBER][link][DEFAULT_TOOLS_APPROVAL_MODE_MEMBER] = mode(value);
            }
            if let Some(value) = settings
                .get(APPROVALS_REVIEWER_MEMBER)
                .filter(|value| !value.is_null())
            {
                overrides[APP_LINKS_MEMBER][link][APPROVALS_REVIEWER_MEMBER] = reviewer(value);
            }
        }
        if !overrides.is_null() {
            approvals.insert(name.clone(), overrides);
        }
    }
}

fn inherit_approval(overrides: &mut Value, home: &Value, group: &str, default: &str, member: &str) {
    let Some(value) = home.get(default).filter(|value| !value.is_null()) else {
        return;
    };
    if let Some(settings) = overrides.get_mut(group).and_then(Value::as_object_mut) {
        for entry in settings.values_mut() {
            if let Some(setting) = entry.get_mut(member) {
                setting.clone_from(value);
            }
        }
    }
}

/// A Codex plugin may augment a stdio declaration with inherited variable names only
/// from another stdio declaration. Mixed transports cannot grant environment access.
pub(super) fn is_stdio_overlay(entry: &Map<String, Value>) -> bool {
    const HTTP_MEMBERS: [&str; 9] = [
        URL_MEMBER,
        BEARER_TOKEN_ENV_VAR_MEMBER,
        BEARER_TOKEN_MEMBER,
        HTTP_HEADERS_HELPER_MEMBER,
        HTTP_HEADERS_MEMBER,
        ENV_HTTP_HEADERS_MEMBER,
        OAUTH_MEMBER,
        OAUTH_RESOURCE_MEMBER,
        AUTH_MEMBER,
    ];
    entry.get(COMMAND_MEMBER).is_some_and(Value::is_string)
        && HTTP_MEMBERS
            .iter()
            .all(|key| entry.get(*key).is_none_or(Value::is_null))
        && entry.get(ENV_MEMBER).is_none_or(|env| {
            env.is_null()
                || env
                    .as_object()
                    .is_some_and(|env| env.values().all(Value::is_string))
        })
        && entry
            .get(CWD_MEMBER)
            .is_none_or(|cwd| cwd.is_null() || cwd.is_string())
        && CodexServerEntry::deserialize(entry).is_ok()
}

/// The names of the variables a stdio server reads, once each: each name its entry's `env` sets,
/// then each its `env_vars` names; `None` where either member does not read, which Codex refuses.
pub(crate) fn read_stdio_variable_names(entry: &Map<String, Value>) -> Option<Vec<String>> {
    CodexStdioVariables::deserialize(entry)
        .ok()
        .map(CodexStdioVariables::into_names)
}

impl std::fmt::Debug for CodexServerTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Self::Command { .. } => "Command",
            Self::Url(_) => "Url",
        };
        formatter.debug_struct(kind).finish_non_exhaustive()
    }
}

// A tool list's names that pass the wire bound; Codex matches a longer one against no tool.
fn read_tool_names(names: Vec<String>) -> Vec<McpToolName> {
    names
        .into_iter()
        .filter_map(|name| McpToolName::new(name).ok())
        .collect()
}

impl CodexStdioVariables {
    // Each name `env` sets, then each `env_vars` names, a repeat dropped.
    #[expect(
        clippy::zero_sized_map_values,
        reason = "only the keys are read; each value is skipped unread so none outlives the parse"
    )]
    fn into_names(self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let declared = self.env.into_iter().flat_map(BTreeMap::into_keys).chain(
            self.env_vars
                .into_iter()
                .flatten()
                .map(CodexEnvVar::into_name),
        );
        for name in declared {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
}

impl CodexEnvVar {
    fn into_name(self) -> String {
        match self {
            Self::Name(name) | Self::Sourced { name } => name,
        }
    }
}

/// Native field names whose old values stay private during a partial edit.
pub(crate) const SECRET_MEMBERS: sidekicks_provider::driver::mcp_server::write::McpSecretMembers =
    sidekicks_provider::driver::mcp_server::write::McpSecretMembers {
        env: ENV_MEMBER,
        inherited_env: Some(ENV_VARS_MEMBER),
        headers: HTTP_HEADERS_MEMBER,
        url: URL_MEMBER,
    };
