//! The control requests the daemon sends a Claude Code process, in their wire shape, and the
//! members they carry: the hooks, helpers and dialogs `initialize` declares, the flag settings a
//! live process takes, the permission modes and the tool servers it is sent. The set is closed,
//! so no unrouted subtype can be written.

use std::collections::BTreeMap;
use std::fmt;

use serde::ser::SerializeStruct as _;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_provider::lenient_json::{LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use strum::{EnumString, IntoStaticStr};

/// One control request, tagged on the wire by its `subtype`.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
pub(crate) enum ClaudeControlRequest {
    /// Brings the process up with the daemon's hooks, the session's helpers and the dialogs the
    /// console draws, or re-sent on a live process, carrying no hooks, to read what it still holds.
    Initialize {
        /// The hooks answered over this channel; absent on a re-sent `initialize`, since a re-send
        /// carrying hooks resolves every callback still held.
        #[serde(skip_serializing_if = "Option::is_none")]
        hooks: Option<ClaudeHooks>,
        /// Restrictions sent over stdin when requested by `--initialize-fields`.
        #[serde(rename = "disallowedTools", skip_serializing_if = "Option::is_none")]
        disallowed_tools: Option<Vec<String>>,
        /// The session's helper definitions by name; absent when it declares none.
        #[serde(skip_serializing_if = "Option::is_none")]
        agents: Option<BTreeMap<String, ClaudeAgentDefinition>>,
        /// The dialog kinds the console draws; absent on a re-send, which changes none.
        #[serde(
            rename = "supportedDialogKinds",
            skip_serializing_if = "Option::is_none"
        )]
        supported_dialog_kinds: Option<Vec<&'static str>>,
        /// Whether the console offers a stop on each background task; absent on a re-send.
        #[serde(
            rename = "perTaskStopAffordance",
            skip_serializing_if = "Option::is_none"
        )]
        per_task_stop_affordance: Option<bool>,
        /// The tool servers the daemon hosts in-process, answered through `mcp_message`; absent on
        /// a re-send.
        #[serde(rename = "sdkMcpServers", skip_serializing_if = "Option::is_none")]
        sdk_mcp_servers: Option<Vec<String>>,
        /// The settings of in-process tool servers named in `sdkMcpServers`, by name; absent on a
        /// re-send, since Claude Code applies them only as it first registers a server.
        #[serde(
            rename = "sdkMcpServerConfigs",
            skip_serializing_if = "Option::is_none"
        )]
        sdk_mcp_server_configs: Option<BTreeMap<String, ClaudeSdkMcpServerConfig>>,
    },
    /// Stops the running turn; with `cancel_queued` it also drops what is queued behind it.
    Interrupt {
        /// Whether the messages queued behind the turn are dropped too.
        #[serde(skip_serializing_if = "is_false")]
        cancel_queued: bool,
    },
    /// Changes the flag settings layer of a live process.
    ApplyFlagSettings {
        /// The keys changed, each merged whole.
        settings: ClaudeFlagSettings,
    },
    /// Moves a live process to another permission mode.
    SetPermissionMode {
        /// The mode.
        mode: ClaudePermissionMode,
    },
    /// Asks for summarized thinking blocks.
    SetMaxThinkingTokens {
        /// Always `summarized`.
        thinking_display: ClaudeThinkingDisplay,
    },
    /// Installs the process's tool servers, replacing the set, answered by a
    /// [`ClaudeMcpSetServersReply`].
    McpSetServers {
        /// Each route by its server name.
        servers: BTreeMap<String, ClaudeToolServerEntry>,
    },
    /// Delivers one MCP JSON-RPC message from a tool server the daemon hosts in-process.
    McpMessage {
        /// The server, as `initialize` or `mcp_set_servers` named it.
        server_name: String,
        /// The JSON-RPC message, relayed as the server wrote it.
        message: Box<RawValue>,
    },
    /// Moves running foreground work (a command, a helper) to the background, answered by a
    /// [`ClaudeBackgroundTasksReply`].
    BackgroundTasks {
        /// The one tool call whose work moves; absent, all of it.
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_use_id: Option<String>,
    },
    /// Asks Claude Code for a session title, answered by a [`ClaudeSessionTitleReply`].
    GenerateSessionTitle {
        /// What the session is about.
        description: String,
        /// Whether Claude Code keeps the title as the session's own.
        persist: bool,
    },
    /// Sets the session's title as the person chose it in the app.
    RenameSession {
        /// The title.
        title: String,
        /// Always `host`: the person renamed it here, which Claude Code counts as their rename.
        source: ClaudeTitleSource,
        /// The session the title is for, so a process that moved to another session refuses it.
        session_id: String,
    },
    /// Reads the settings that took effect.
    GetSettings {},
    /// Reads the full model list for this account, including models unavailable on its plan.
    ListModels {},
    /// Reads the active permission rules and their settings sources.
    ListPermissionRules {},
    /// Reads the hooks the process loaded as its `/hooks` menu lists them, with the settings files
    /// it skipped and what managed settings do to them.
    GetHooksListing {},
    /// Reads the rows and switches of the process's `/memory` dialog, its `Auto memory` switch
    /// among them.
    GetMemoryDialog {},
    /// Reads the status of each MCP server the process holds, answered by a
    /// [`ClaudeMcpStatusReply`](super::mcp_status::ClaudeMcpStatusReply).
    McpStatus {},
    /// Reopens one native MCP connection without repeating a call.
    McpReconnect {
        /// The server, as the process names it.
        #[serde(rename = "serverName")]
        server_name: String,
    },
    /// Switches one of the person's servers on or off for the project, in the process and in the
    /// project's `disabledMcpServers` list of the config the process runs on.
    McpToggle {
        /// The server, named as `mcp_status` names it.
        #[serde(rename = "serverName")]
        server_name: String,
        /// Whether it is on.
        enabled: bool,
    },
    /// Reloads the process's plugins from disk, answered with the plugins it loaded.
    ReloadPlugins {},
    /// Cuts the conversation back to before one message.
    RewindConversation {
        /// The message the cut removes, with all after it.
        target_message_uuid: String,
        /// The last message the daemon saw, so a message it never saw is not cut blind.
        #[serde(skip_serializing_if = "Option::is_none")]
        last_seen_user_message_uuid: Option<String>,
        /// Always `true`: a running turn is stopped first.
        interrupt_if_running: bool,
    },
    /// Takes back a message the running turn has not read yet.
    CancelAsyncMessage {
        /// The message's uuid.
        message_uuid: String,
    },
    /// Reads the context usage of the running model.
    GetContextUsage {
        /// How the categories are counted.
        detail: ClaudeContextUsageDetail,
    },
    /// Stops one running background task (a command, a helper), answered once Claude Code has
    /// stopped it.
    StopTask {
        /// The task, as its `task_started` named it.
        task_id: String,
    },
    /// Moves a live process to another model.
    SetModel {
        /// The model, as Claude Code takes `--model`.
        model: String,
    },
    /// Reads the build's version.
    GetBinaryVersion {},
    /// Reads the account's plan limits and the session's spend; the local scan for the reply's
    /// `behaviors` is skipped, since no reader takes it.
    GetUsage {
        /// Always `true`.
        skip_behaviors: bool,
    },
    /// Starts Claude Code's own sign-in to one of its MCP servers, answered once the authorization
    /// address is built, with the address and how the browser's return reaches Claude Code.
    McpAuthenticate {
        /// The server, as Claude Code's config names it.
        #[serde(rename = "serverName")]
        server_name: String,
        /// Where the browser returns, used where the authorization server takes it; Claude Code
        /// runs its own loopback listener otherwise.
        #[serde(rename = "redirectUri")]
        redirect_uri: String,
    },
    /// Hands Claude Code the whole address the browser returned to, answered once the sign-in it
    /// completes is saved, or refused as it fails.
    McpOauthCallbackUrl {
        /// The server, as `mcp_authenticate` named it.
        #[serde(rename = "serverName")]
        server_name: String,
        /// The address the browser returned to, its code and state included.
        #[serde(rename = "callbackUrl")]
        callback_url: String,
    },
    /// A subtype Claude Code knows nothing of, which the capability probe sends to check that an
    /// unknown subtype is refused.
    #[serde(rename = "zzq_nonexistent_subtype")]
    NegativeControl {},
}

/// One in-process tool server's settings in `initialize`. Claude Code decides which calls
/// qualify for automatic backgrounding under the user's settings and policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ClaudeSdkMcpServerConfig {
    /// How long one call may run, in milliseconds.
    pub(crate) timeout: u64,
}

/// Which control request a refusal or a lost answer is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeControlSubtype {
    /// `initialize`.
    Initialize,
    /// `interrupt`.
    Interrupt,
    /// `apply_flag_settings`.
    ApplyFlagSettings,
    /// `set_permission_mode`.
    SetPermissionMode,
    /// `set_max_thinking_tokens`.
    SetMaxThinkingTokens,
    /// `mcp_set_servers`.
    McpSetServers,
    /// `get_settings`.
    GetSettings,
    /// `list_models`.
    ListModels,
    /// `list_permission_rules`.
    ListPermissionRules,
    /// `get_hooks_listing`.
    GetHooksListing,
    /// `get_memory_dialog`.
    GetMemoryDialog,
    /// `mcp_status`.
    McpStatus,
    /// `mcp_reconnect`.
    McpReconnect,
    /// `mcp_toggle`.
    McpToggle,
    /// `reload_plugins`.
    ReloadPlugins,
    /// `rewind_conversation`.
    RewindConversation,
    /// `cancel_async_message`.
    CancelAsyncMessage,
    /// `get_context_usage`.
    GetContextUsage,
    /// `stop_task`.
    StopTask,
    /// `set_model`.
    SetModel,
    /// `get_binary_version`.
    GetBinaryVersion,
    /// `get_usage`, sent by the daemon; the stream's `ControlRequestGetUsage` frame kind is the
    /// same request seen from the stream.
    GetUsage,
    /// `mcp_authenticate`.
    McpAuthenticate,
    /// `mcp_oauth_callback_url`.
    McpOauthCallbackUrl,
    /// `mcp_message`.
    McpMessage,
    /// `background_tasks`.
    BackgroundTasks,
    /// `generate_session_title`.
    GenerateSessionTitle,
    /// `rename_session`.
    RenameSession,
    /// The capability probe's negative control.
    NegativeControl,
}

/// How `get_context_usage` counts its categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClaudeContextUsageDetail {
    /// From the last response's usage and local estimates, with no token-count call per
    /// category.
    Summary,
}

/// The thinking display `set_max_thinking_tokens` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClaudeThinkingDisplay {
    /// A summary of each thinking block.
    Summarized,
}

/// The hooks `initialize` registers, by the event each runs on; an event with none is left out.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct ClaudeHooks {
    /// When Claude Code starts a context, matched by its source.
    #[serde(rename = "SessionStart", skip_serializing_if = "Vec::is_empty")]
    pub(crate) session_start: Vec<ClaudeHookMatcher>,
    /// When the session submits its next prompt.
    #[serde(rename = "UserPromptSubmit", skip_serializing_if = "Vec::is_empty")]
    pub(crate) user_prompt_submit: Vec<ClaudeHookMatcher>,
    /// Before each tool call.
    #[serde(rename = "PreToolUse", skip_serializing_if = "Vec::is_empty")]
    pub(crate) pre_tool_use: Vec<ClaudeHookMatcher>,
    /// After each tool call.
    #[serde(rename = "PostToolUse", skip_serializing_if = "Vec::is_empty")]
    pub(crate) post_tool_use: Vec<ClaudeHookMatcher>,
    /// After a tool call fails.
    #[serde(rename = "PostToolUseFailure", skip_serializing_if = "Vec::is_empty")]
    pub(crate) post_tool_use_failure: Vec<ClaudeHookMatcher>,
    /// After each batch of tool calls.
    #[serde(rename = "PostToolBatch", skip_serializing_if = "Vec::is_empty")]
    pub(crate) post_tool_batch: Vec<ClaudeHookMatcher>,
    /// As a helper finishes.
    #[serde(rename = "SubagentStop", skip_serializing_if = "Vec::is_empty")]
    pub(crate) subagent_stop: Vec<ClaudeHookMatcher>,
    /// When a tool call is denied.
    #[serde(rename = "PermissionDenied", skip_serializing_if = "Vec::is_empty")]
    pub(crate) permission_denied: Vec<ClaudeHookMatcher>,
    /// When a settings file changes, before Claude Code loads it again.
    #[serde(rename = "ConfigChange", skip_serializing_if = "Vec::is_empty")]
    pub(crate) config_change: Vec<ClaudeHookMatcher>,
    /// As the session's turn ends.
    #[serde(rename = "Stop", skip_serializing_if = "Vec::is_empty")]
    pub(crate) stop: Vec<ClaudeHookMatcher>,
}

/// One hook matcher: which tool names it runs on, the callbacks it calls and how long Claude Code
/// waits on an unanswered one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeHookMatcher {
    /// A regular expression on the event's tool name or source. Absent matches every one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) matcher: Option<String>,
    /// The callback ids the hook calls, each answered over this channel.
    pub(crate) hook_callback_ids: Vec<&'static str>,
    /// How long Claude Code waits on an unanswered callback, in seconds; absent, its own default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) timeout: Option<u64>,
}

/// One helper as `initialize` declares it under `agents`. Claude Code requires the description and
/// prompt; no permission mode is sent, so a helper runs at its session's level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeAgentDefinition {
    /// When the lead should use the helper.
    pub(crate) description: String,
    /// The helper's instructions.
    pub(crate) prompt: String,
    /// The helper's own hooks run only in its conversation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hooks: Option<sidekicks_contracts::agent::definition::AgentHooks>,
    /// The helper's native memory scope when automatic memory is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) memory: Option<sidekicks_contracts::agent::definition::AgentMemoryScope>,
    /// The helper's model; absent, the lead's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    /// The tools the helper may use; absent, every tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tools: Option<Vec<String>>,
    /// The helper's effort; absent, the lead's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<String>,
}

/// A tool server `mcp_set_servers` installs: a server the person declared, sent with its values,
/// a route on the daemon's tool server, or a server the daemon hosts in-process. Its `Debug` names
/// the transport alone, since a declaration's environment and headers carry credentials.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClaudeToolServerEntry {
    /// A program Claude Code starts and talks to over its standard input and output.
    Stdio {
        /// The program.
        command: String,
        /// Its arguments.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        /// The environment it starts with, values included.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Reached over HTTP at `url`.
    Http {
        /// The server's address.
        url: String,
        /// The headers each request carries, values included.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
    /// Reached over server-sent events at `url`.
    Sse {
        /// The server's address.
        url: String,
        /// The headers each request carries, values included.
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
    /// Hosted in-process, its messages carried by `mcp_message`.
    Sdk {
        /// The server's name.
        name: String,
    },
}

/// An `mcp_set_servers` answer: the error text of each server that failed to start, by the name
/// it was sent under; every other member is left unread. The text can echo a header, so it
/// derives no `Debug`.
#[derive(Deserialize)]
pub(crate) struct ClaudeMcpSetServersReply {
    /// Each failed server's error text, as sent, untrusted.
    pub(crate) errors: serde_json::Map<String, Value>,
}

/// Who chose a session's title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClaudeTitleSource {
    /// The person, in the app.
    Host,
}

/// An `interrupt`'s receipt: the messages the interrupt dropped, where it dropped them; read
/// leniently, a member of another shape as none.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ClaudeInterruptReceipt {
    /// The messages the interrupt dropped, by uuid; sent only for `cancel_queued`.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) cancelled: Option<LenientList<String>>,
}

/// Claude Code can omit the result flag on a successful `background_tasks` reply.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeBackgroundTasksReply {
    /// Only an explicit false indicates that no task matched.
    #[serde(default)]
    pub(crate) backgrounded: Option<bool>,
}

/// A `generate_session_title` answer or the name on a `session_title_changed` frame.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ClaudeSessionTitleReply {
    /// The conversation the frame names.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) session_id: Option<String>,
    /// The title Claude Code wrote.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) title: Option<String>,
}

/// The source Claude Code names the person's own user settings by, in a `get_settings` answer and
/// as a listed hook's `source`.
pub(crate) const USER_SETTINGS_SOURCE: &str = "userSettings";

/// The source Claude Code names a project's shared settings by.
pub(crate) const PROJECT_SETTINGS_SOURCE: &str = "projectSettings";

/// The source Claude Code names a project's local settings by.
pub(crate) const LOCAL_SETTINGS_SOURCE: &str = "localSettings";

/// The source Claude Code names the administrator's managed settings by, the one that outranks the
/// daemon's.
pub(crate) const POLICY_SETTINGS_SOURCE: &str = "policySettings";

/// The source Claude Code names the settings the daemon passes with `--settings` by.
pub(crate) const FLAG_SETTINGS_SOURCE: &str = "flagSettings";

/// A `get_settings` answer: the settings merged from every source, each source's own, what took
/// effect for the session and the settings Claude Code dropped, each read by the member its reader
/// needs; every other member is left unread.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ClaudeSettingsReply {
    /// The settings merged from every source.
    #[serde(default)]
    pub(crate) effective: Option<Value>,
    /// Each settings source's own settings, as `{ source, settings }` in Claude Code's merge
    /// order, the last deciding; a source that sets nothing, or whose file was dropped, is absent.
    #[serde(default)]
    pub(crate) sources: Option<Value>,
    /// What took effect for the session.
    #[serde(default)]
    pub(crate) applied: Option<Value>,
    /// The settings Claude Code dropped as it loaded them; absent where it dropped none.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) errors: Option<LenientList<ClaudeSettingsErrorRow>>,
}

/// One settings file Claude Code dropped, whole or by one key, as `get_settings` and
/// `get_hooks_listing` report it.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeSettingsErrorRow {
    /// The file.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) file: Option<String>,
    /// The key with the bad value, dotted; empty where the whole file failed to parse.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) path: Option<String>,
    /// Claude Code's own words for what is wrong.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) message: Option<String>,
}

lenient_object!(
    ClaudeInterruptReceipt,
    ClaudeBackgroundTasksReply,
    ClaudeSessionTitleReply,
    ClaudeSettingsErrorRow,
);

/// Claude Code's permission modes, as `--permission-mode` and `set_permission_mode` take them.
/// Two namings with one spelling: serde's is the word a control request's JSON carries, strum's
/// the word the command-line flag and a reported mode use, where `manual` is read as `default`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, IntoStaticStr, EnumString)]
#[serde(rename_all = "camelCase")]
#[strum(serialize_all = "camelCase")]
pub(crate) enum ClaudePermissionMode {
    /// Asks before each change.
    #[strum(to_string = "default", serialize = "manual")]
    Default,
    /// Takes file changes unasked.
    AcceptEdits,
    /// Claude Code's own reviewer decides.
    Auto,
    /// Refuses whatever would ask.
    DontAsk,
    /// Asks nothing.
    BypassPermissions,
    /// Plans without changing anything.
    Plan,
}

/// The `permissions` document of a session's settings: the whole list of each kind the daemon
/// writes, which holds no ask rule, and at Sandboxed the file tools held to the working
/// directories.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudePermissionsDocument {
    /// The rules that allow unasked.
    pub(crate) allow: Vec<String>,
    /// The rules that refuse.
    pub(crate) deny: Vec<String>,
    /// The folders beside the working folder the file tools may write, absolute; empty below
    /// Sandboxed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) additional_directories: Vec<String>,
    /// At Sandboxed, the file tools refuse every path outside the working directories, in every
    /// mode; a running process keeps it until it ends. Absent below Sandboxed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) block_writes_outside_working_directories: Option<ClaudeFixedSwitch<true>>,
}

/// The command sandbox at Sandboxed: on, failing closed where it cannot run, running each command
/// it wraps unasked, with no escape from it, writable in the listed folders alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeSandboxSettings {
    /// On.
    pub(crate) enabled: ClaudeFixedSwitch<true>,
    /// A command the sandbox cannot run is refused, never run outside it.
    pub(crate) fail_if_unavailable: ClaudeFixedSwitch<true>,
    /// A command the sandbox wraps runs unasked, where Claude Code's `dontAsk` would otherwise
    /// refuse every command that asks before the sandbox sees it.
    pub(crate) auto_allow_bash_if_sandboxed: ClaudeFixedSwitch<true>,
    /// No command is retried outside the sandbox, and Claude Code then takes the settings that
    /// loosen the sandbox only from the person's own user settings, the managed settings and the
    /// app's, never from a repository's own settings files.
    pub(crate) allow_unsandboxed_commands: ClaudeFixedSwitch<false>,
    /// No command runs outside the sandbox.
    pub(crate) excluded_commands: Vec<String>,
    /// The folders commands may write in.
    pub(crate) filesystem: ClaudeSandboxFilesystem,
}

/// A Claude Code setting the daemon always sends as `VALUE`, written as that boolean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeFixedSwitch<const VALUE: bool>;

impl<const VALUE: bool> Serialize for ClaudeFixedSwitch<VALUE> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(VALUE)
    }
}

/// The sandbox's file-system grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeSandboxFilesystem {
    /// The folders commands may write in, absolute.
    pub(crate) allow_write: Vec<String>,
    /// The folders inside those that commands may not write in, absolute.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) deny_write: Vec<String>,
}

/// The command sandbox a flag-settings send carries. A send stacks over a sandbox given at launch,
/// so only `Off` turns that one off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeSandboxSend {
    /// `null`: the sent sandbox goes, so one given at launch or by the person's settings decides.
    Removed,
    /// `{"enabled": false}`: off, one given at launch included.
    Off,
    /// On, with these settings.
    On(ClaudeSandboxSettings),
}

/// Claude Code's own `allowedMcpServers` letting in only the servers at an address, each of which
/// `serverUrl` `*` matches and no stdio server does, so every stdio server is kept out from any
/// source, until the session's sandbox wraps them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeServersAtAnAddressOnly;

/// What a flag-settings send says of `allowedMcpServers`, for a process that keeps its stdio
/// servers out in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeStdioKeepOutSend {
    /// `null`: the list a previous send gave goes, so the stdio servers are let in again.
    Lifted,
    /// Only the servers at an address.
    KeptOut,
}

// One `allowedMcpServers` entry, which lets in the servers whose address matches it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAllowedMcpServer {
    server_url: &'static str,
}

/// The flag settings sent to a process right after its `initialize` and at each later change.
/// Each top-level key replaces the one sent before it whole, so `permissions` always carries the
/// session's whole document; an absent key is unchanged.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClaudeFlagSettings {
    /// Replaces the session's native overrides, an empty map to restore the provider's defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skill_overrides: Option<BTreeMap<String, &'static str>>,
    /// Omit to keep the current override, send null to restore the provider's own setting.
    #[expect(
        clippy::option_option,
        reason = "the wire distinguishes omission from null"
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fast_mode: Option<Option<bool>>,
    /// The session's whole permissions document.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) permissions: Option<ClaudePermissionsDocument>,
    /// One of the output styles the `initialize` reply offered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output_style: Option<String>,
    /// The command sandbox: on at Sandboxed, removed or turned off at every other level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sandbox: Option<ClaudeSandboxSend>,
    /// The stdio servers kept out, or let in again, in a process launched without keeping them
    /// out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) allowed_mcp_servers: Option<ClaudeStdioKeepOutSend>,
    /// The session's advisor model, `""` for none, which outranks the person's own advisor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) advisor_model: Option<String>,
    /// Environment keys the process reads from its next request on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) env: Option<BTreeMap<String, String>>,
    /// Whether Ultracode is on for the session alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ultracode: Option<bool>,
    /// The effort level: `null` returns the session to the model's own default, a value sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[expect(
        clippy::option_option,
        reason = "absent, `null` and a level are three meanings the wire keeps apart"
    )]
    pub(crate) effort_level: Option<Option<String>>,
}

impl Serialize for ClaudeSandboxSend {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Removed => serializer.serialize_none(),
            Self::Off => {
                let mut off = serializer.serialize_struct("ClaudeSandboxOff", 1)?;
                off.serialize_field("enabled", &false)?;
                off.end()
            }
            Self::On(settings) => settings.serialize(serializer),
        }
    }
}

impl Serialize for ClaudeServersAtAnAddressOnly {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        [ClaudeAllowedMcpServer { server_url: "*" }].serialize(serializer)
    }
}

impl Serialize for ClaudeStdioKeepOutSend {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Lifted => serializer.serialize_none(),
            Self::KeptOut => ClaudeServersAtAnAddressOnly.serialize(serializer),
        }
    }
}

impl ClaudeControlRequest {
    /// Reads the process's own answers without installing any hooks, helpers or tools.
    pub(crate) fn bare_initialize() -> Self {
        Self::Initialize {
            hooks: None,
            disallowed_tools: None,
            agents: None,
            supported_dialog_kinds: None,
            per_task_stop_affordance: None,
            sdk_mcp_servers: None,
            sdk_mcp_server_configs: None,
        }
    }

    /// The request a capability probe named `probe_name` sends: `initialize` re-sent with nothing,
    /// which answers what the process holds, or the negative control; `None` for any other name.
    pub(crate) fn probe(probe_name: &str) -> Option<Self> {
        if probe_name == ClaudeControlSubtype::Initialize.as_str() {
            Some(Self::bare_initialize())
        } else if probe_name == ClaudeControlSubtype::NegativeControl.as_str() {
            Some(Self::NegativeControl {})
        } else {
            None
        }
    }

    /// The request's subtype.
    pub(crate) fn subtype(&self) -> ClaudeControlSubtype {
        match self {
            Self::Initialize { .. } => ClaudeControlSubtype::Initialize,
            Self::Interrupt { .. } => ClaudeControlSubtype::Interrupt,
            Self::ApplyFlagSettings { .. } => ClaudeControlSubtype::ApplyFlagSettings,
            Self::SetPermissionMode { .. } => ClaudeControlSubtype::SetPermissionMode,
            Self::SetMaxThinkingTokens { .. } => ClaudeControlSubtype::SetMaxThinkingTokens,
            Self::McpSetServers { .. } => ClaudeControlSubtype::McpSetServers,
            Self::ListModels {} => ClaudeControlSubtype::ListModels,
            Self::ListPermissionRules {} => ClaudeControlSubtype::ListPermissionRules,
            Self::GetSettings {} => ClaudeControlSubtype::GetSettings,
            Self::GetHooksListing {} => ClaudeControlSubtype::GetHooksListing,
            Self::GetMemoryDialog {} => ClaudeControlSubtype::GetMemoryDialog,
            Self::McpStatus {} => ClaudeControlSubtype::McpStatus,
            Self::McpReconnect { .. } => ClaudeControlSubtype::McpReconnect,
            Self::McpToggle { .. } => ClaudeControlSubtype::McpToggle,
            Self::ReloadPlugins {} => ClaudeControlSubtype::ReloadPlugins,
            Self::RewindConversation { .. } => ClaudeControlSubtype::RewindConversation,
            Self::CancelAsyncMessage { .. } => ClaudeControlSubtype::CancelAsyncMessage,
            Self::GetContextUsage { .. } => ClaudeControlSubtype::GetContextUsage,
            Self::StopTask { .. } => ClaudeControlSubtype::StopTask,
            Self::SetModel { .. } => ClaudeControlSubtype::SetModel,
            Self::GetBinaryVersion {} => ClaudeControlSubtype::GetBinaryVersion,
            Self::GetUsage { .. } => ClaudeControlSubtype::GetUsage,
            Self::McpAuthenticate { .. } => ClaudeControlSubtype::McpAuthenticate,
            Self::McpOauthCallbackUrl { .. } => ClaudeControlSubtype::McpOauthCallbackUrl,
            Self::McpMessage { .. } => ClaudeControlSubtype::McpMessage,
            Self::BackgroundTasks { .. } => ClaudeControlSubtype::BackgroundTasks,
            Self::GenerateSessionTitle { .. } => ClaudeControlSubtype::GenerateSessionTitle,
            Self::RenameSession { .. } => ClaudeControlSubtype::RenameSession,
            Self::NegativeControl {} => ClaudeControlSubtype::NegativeControl,
        }
    }
}

impl ClaudeControlSubtype {
    /// The subtype as the wire spells it.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::Interrupt => "interrupt",
            Self::ApplyFlagSettings => "apply_flag_settings",
            Self::SetPermissionMode => "set_permission_mode",
            Self::SetMaxThinkingTokens => "set_max_thinking_tokens",
            Self::McpSetServers => "mcp_set_servers",
            Self::ListModels => "list_models",
            Self::ListPermissionRules => "list_permission_rules",
            Self::GetSettings => "get_settings",
            Self::GetHooksListing => "get_hooks_listing",
            Self::GetMemoryDialog => "get_memory_dialog",
            Self::McpStatus => "mcp_status",
            Self::McpReconnect => "mcp_reconnect",
            Self::McpToggle => "mcp_toggle",
            Self::ReloadPlugins => "reload_plugins",
            Self::RewindConversation => "rewind_conversation",
            Self::CancelAsyncMessage => "cancel_async_message",
            Self::GetContextUsage => "get_context_usage",
            Self::StopTask => "stop_task",
            Self::SetModel => "set_model",
            Self::GetBinaryVersion => "get_binary_version",
            Self::GetUsage => "get_usage",
            Self::McpAuthenticate => "mcp_authenticate",
            Self::McpOauthCallbackUrl => "mcp_oauth_callback_url",
            Self::McpMessage => "mcp_message",
            Self::BackgroundTasks => "background_tasks",
            Self::GenerateSessionTitle => "generate_session_title",
            Self::RenameSession => "rename_session",
            Self::NegativeControl => "zzq_nonexistent_subtype",
        }
    }
}

impl fmt::Debug for ClaudeToolServerEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let transport = match self {
            Self::Stdio { .. } => "stdio",
            Self::Http { .. } => "http",
            Self::Sse { .. } => "sse",
            Self::Sdk { .. } => "sdk",
        };
        formatter
            .debug_struct("ClaudeToolServerEntry")
            .field("type", &transport)
            .finish_non_exhaustive()
    }
}

impl ClaudeMcpSetServersReply {
    /// Only a complete registration report can admit an SDK route.
    pub(crate) fn read(reply: Option<&RawValue>) -> Option<Self> {
        serde_json::from_str(reply?.get()).ok()
    }
}

impl ClaudeSettingsReply {
    /// Reads a `get_settings` answer; an absent one, or one that is no object, carries neither
    /// member.
    pub(crate) fn read(reply: Option<&RawValue>) -> Self {
        reply
            .and_then(|reply| serde_json::from_str(reply.get()).ok())
            .unwrap_or_default()
    }

    /// The merged value of a text setting, where the provider names one.
    pub(crate) fn effective_text(&self, key: &str) -> Option<&str> {
        self.effective
            .as_ref()?
            .get(key)?
            .as_str()
            .filter(|value| !value.is_empty())
    }

    /// The effort level the reply says Claude Code applies; `None` where it names none or no
    /// word, as on a model with no effort.
    pub(crate) fn applied_effort(&self) -> Option<String> {
        self.applied
            .as_ref()
            .and_then(|applied| applied.get("effort"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes the member by reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ClaudeFlagSettings;

    // Killed by the model's default serialized as an absent key, which would leave the level the
    // person's own settings set.
    #[test]
    fn the_models_default_is_sent_as_a_present_null() {
        let settings = ClaudeFlagSettings {
            effort_level: Some(None),
            ..ClaudeFlagSettings::default()
        };

        assert_eq!(
            serde_json::to_value(&settings).expect("flag settings serialize"),
            json!({ "effortLevel": null })
        );
    }
}
