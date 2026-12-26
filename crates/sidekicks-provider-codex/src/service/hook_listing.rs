//! The one reader of Codex's `hooks/list`, the one test of whether a listed hook is one of the
//! daemon's own, and the inspector's listing of a session's hooks built on both. The daemon's own
//! rows are told by what they run, never by key: Codex assigns keys by position, and an agent's own
//! hooks ride the same `sessionFlags` layer.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::inspector::{
    ProviderHookError, ProviderHookSource, SessionProviderHook,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{ComposedText, NulFreeText};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::{HOOKS_LIST_METHOD, HooksListParams};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::plugins::accounts::files::generation::HookSelection;
use crate::plugins::accounts::files::{FileHomes, HOOKS_FILE};
use crate::service::command::{catalog::CatalogLogin, changed_command_home};
use crate::service::command_line::CodexHookCommands;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// The source `hooks/list` names for a hook the service's command line or a conversation's own
/// config set.
pub(crate) const SESSION_FLAGS_HOOK_SOURCE: &str = "sessionFlags";

/// What one `hooks/list` asks for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CodexHookListTarget<'a> {
    /// The service's own folder.
    ServiceFolder,
    /// A conversation the service holds loaded, by its id.
    Conversation(&'a str),
    /// A folder, by its absolute path.
    Folder(&'a str),
}

/// A `hooks/list` reply, each hook kept as sent so one unreadable hook spoils no other.
#[derive(Deserialize)]
pub(crate) struct HooksListReply {
    /// One entry per folder listed.
    #[serde(default)]
    pub(crate) data: Vec<HooksListEntry>,
}

/// One folder's entry in a `hooks/list` reply.
#[derive(Deserialize)]
pub(crate) struct HooksListEntry {
    /// The folder the entry lists, as Codex names it.
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    /// Its hooks, each as sent.
    pub(crate) hooks: Vec<Value>,
    /// Codex's warnings for it.
    #[serde(default)]
    pub(crate) warnings: Vec<String>,
    /// Codex's load errors for it.
    #[serde(default)]
    pub(crate) errors: Vec<HookLoadError>,
}

/// A hook file Codex could not load.
#[derive(Deserialize)]
pub(crate) struct HookLoadError {
    /// The file.
    #[serde(default)]
    pub(crate) path: Option<String>,
    /// Codex's message.
    pub(crate) message: String,
}

/// One hook row of a `hooks/list` reply as sent, every member optional so the row reads even where
/// a member is missing. Each reader decides which members it requires.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HooksListRow {
    /// Codex's order across the config layers and within each event.
    pub(crate) display_order: Option<i64>,
    /// The provider's key, assigned by position.
    pub(crate) key: Option<String>,
    /// The event, as `hooks/list` writes it (`preToolUse`).
    pub(crate) event_name: Option<String>,
    /// What it runs: `command`, `mcpTool`, `prompt` or `agent`.
    pub(crate) handler_type: Option<String>,
    /// A command hook's command line.
    pub(crate) command: Option<String>,
    /// Whether a command hook runs without holding up the event.
    #[serde(rename = "async")]
    pub(crate) is_async: Option<bool>,
    /// A tool hook's tool server.
    pub(crate) server: Option<String>,
    /// A tool hook's tool.
    pub(crate) tool: Option<String>,
    /// Its matcher.
    pub(crate) matcher: Option<String>,
    /// Its time limit, in seconds.
    pub(crate) timeout_sec: Option<u64>,
    /// The line Codex shows while it runs.
    pub(crate) status_message: Option<String>,
    /// The file it was read from.
    pub(crate) source_path: Option<String>,
    /// The config layer it came from.
    pub(crate) source: Option<String>,
    /// The plugin that brought it.
    pub(crate) plugin_id: Option<String>,
    /// The environment whose requirements supplied the hook, if any.
    pub(crate) environment_id: Option<String>,
    /// Whether it is enabled.
    pub(crate) enabled: Option<bool>,
    /// Whether managed settings hold it.
    pub(crate) is_managed: Option<bool>,
    /// Codex's hash of it.
    pub(crate) current_hash: Option<String>,
    /// Its trust status, in Codex's words.
    pub(crate) trust_status: Option<String>,
}

/// A loaded conversation the inspector lists the hooks of: its id and the folder Codex runs it in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CodexListedConversation<'a> {
    /// The conversation.
    pub(crate) thread_id: &'a str,
    /// Its folder.
    pub(crate) cwd: &'a str,
}

impl HooksListEntry {
    /// Each hook of the entry that reads as one; a hook that does not is left out.
    pub(crate) fn listed_hooks(&self) -> impl Iterator<Item = HooksListRow> + '_ {
        self.hooks
            .iter()
            .filter_map(|hook| HooksListRow::deserialize(hook).ok())
    }
}

/// The service's `hooks/list` reply for `target`. Fails as the connection's request does, Codex's
/// own refusal included, and with `CodexError::Transport` for an unreadable reply.
pub(crate) async fn list_hooks(
    connection: &CodexAppServerConnection,
    target: CodexHookListTarget<'_>,
    guards: &[&CancellationToken],
) -> Result<HooksListReply, CodexError> {
    let params = match target {
        CodexHookListTarget::ServiceFolder => HooksListParams {
            cwds: Vec::new(),
            thread_id: None,
        },
        CodexHookListTarget::Conversation(thread_id) => HooksListParams {
            cwds: Vec::new(),
            thread_id: Some(thread_id.to_owned()),
        },
        CodexHookListTarget::Folder(folder) => HooksListParams {
            cwds: vec![folder.to_owned()],
            thread_id: None,
        },
    };
    let reply = connection
        .request_guarded_start(HOOKS_LIST_METHOD, &params, guards)
        .await?;
    if guards.iter().any(|guard| guard.is_cancelled()) {
        return Err(changed_command_home());
    }
    serde_json::from_str(&decode_inbound_json(reply.get().as_bytes())).map_err(|error| {
        CodexError::Transport {
            detail: format!("The Codex service's \"{HOOKS_LIST_METHOD}\" reply is unreadable"),
            cause: Some(Box::new(error)),
        }
    })
}

/// Whether `hook` is one of the daemon's own: a `sessionFlags` hook running one of
/// `hook_commands`, the terminal service's command hooks where it runs them, or calling a tool on
/// the daemon's hook server. Any other hook, an agent's own `sessionFlags` hooks included, is not.
pub(crate) fn is_daemon_hook(
    hook: &HooksListRow,
    hook_commands: Option<&CodexHookCommands>,
) -> bool {
    if hook.source.as_deref() != Some(SESSION_FLAGS_HOOK_SOURCE) {
        return false;
    }
    match hook.handler_type.as_deref() {
        Some("command") => hook_commands.is_some_and(|hook_commands| {
            hook.command.as_deref().is_some_and(|command| {
                command == hook_commands.pre_tool_use || command == hook_commands.post_tool_use
            })
        }),
        Some("mcpTool") => hook.server.as_deref() == Some(DAEMON_HOOKS_TOOL_SERVER_NAME),
        Some(_) | None => false,
    }
}

/// One payer and login for all attempts at opening the same conversation.
/// Detached copies use the payer of their primary connection.
pub(crate) struct HookAdmission {
    login: CatalogLogin,
    settings: CancellationToken,
    withdrawal: CancellationToken,
}

impl HookAdmission {
    /// Bind before refreshing the account or reading any hook settings.
    pub(crate) fn capture(
        service: &CodexService,
        primary: &CodexAppServerConnection,
        account: &ProviderAccountId,
    ) -> Result<Arc<Self>, CodexError> {
        let settings = service.settings_admission()?;
        let login = CatalogLogin::capture(service, primary)?;
        if !login.owner.belongs_to(account) {
            return Err(changed_command_home());
        }
        let selected = Arc::new(Self {
            login,
            settings,
            withdrawal: service.plugin_withdrawal().clone(),
        });
        selected.verify(service)?;
        Ok(selected)
    }

    /// Check after waits as well as on the queued writer.
    pub(crate) fn verify(&self, service: &CodexService) -> Result<(), CodexError> {
        self.login.verify(service)?;
        service.check_personal_home()?;
        if self.settings.is_cancelled() || self.withdrawal.is_cancelled() {
            return Err(changed_command_home());
        }
        Ok(())
    }

    /// A key change invalidates new requests but does not interrupt an
    /// accepted turn. Only a lost primary or payer does that.
    pub(crate) fn payment(&self) -> &CancellationToken {
        &self.login.payment
    }

    /// Include a previous dial even when dispatching on a private connection.
    pub(crate) fn guards(&self) -> Vec<&CancellationToken> {
        let mut guards = self.login.guards(true);
        guards.extend([&self.settings, &self.withdrawal]);
        guards
    }
}

/// Only the user files actually projected onto this connection's disk.
/// Preserve native identifiers even when showing an original file path.
pub(crate) struct HookSources {
    pub(super) homes: FileHomes,
    pub(super) selection: Arc<HookSelection>,
    pub(super) changed: CancellationToken,
}

impl HookSources {
    /// Independent homes have no projection. A retired connection cannot
    /// use a replacement launch's settings or file choices.
    pub(crate) async fn selected(
        service: &CodexService,
        connection: &CodexAppServerConnection,
    ) -> Result<Option<Self>, CodexError> {
        let Some(launch) = &connection.files else {
            return Ok(None);
        };
        let stale = || CodexError::Transport {
            detail: "The Codex service changed while reading personal hooks.".to_owned(),
            cause: None,
        };
        let published = launch.upgrade().ok_or_else(stale)?;
        let (selection, changed) = published.hooks().await?;
        let homes = FileHomes::selected(service).ok_or_else(stale)?;
        if !service
            .personal_files()
            .is_some_and(|current| Arc::ptr_eq(&current, &published))
        {
            return Err(stale());
        }
        Ok(Some(Self {
            homes,
            selection,
            changed,
        }))
    }

    pub(super) fn projected(&self, file: &str) -> bool {
        match file {
            HOOKS_FILE => self.selection.files.json.is_some(),
            CODEX_CONFIG_FILE_NAME => self.selection.declarations.is_some(),
            _ => false,
        }
    }

    // Diagnostics may include several paths. Replace only a complete file
    // name. In particular the prefix of a native position key is opaque.
    fn diagnostic(&self, mut message: String) -> String {
        for file in [CODEX_CONFIG_FILE_NAME, HOOKS_FILE] {
            if !self.projected(file) {
                continue;
            }
            let path = self.homes.hook_path(&self.homes.account, file);
            let original = self.homes.hook_path(&self.homes.personal, file);
            let mut output = String::new();
            let mut at = 0;
            for (start, _) in message.match_indices(&path) {
                let end = start + path.len();
                let left = message[..start].chars().next_back();
                let right = message[end..].strip_prefix(':').unwrap_or(&message[end..]);
                if left.is_none_or(|c| c.is_whitespace() || r#"(`'"[="#.contains(c))
                    && right
                        .chars()
                        .next()
                        .is_none_or(|c| c.is_whitespace() || r#")`'"],;"#.contains(c))
                {
                    output.push_str(&message[at..start]);
                    output.push_str(&original);
                    at = end;
                }
            }
            if at != 0 {
                output.push_str(&message[at..]);
                message = output;
            }
        }
        message
    }

    fn original(&self, path: &str) -> Option<String> {
        let file = self.homes.hook_file(path)?;
        self.projected(file)
            .then(|| self.homes.hook_path(&self.homes.personal, file))
    }
}

/// The inspector's listing of one session's hooks on `connection`: `conversation`'s own listing
/// where the service holds it loaded, else `folder`'s, the daemon's own hooks dropped. A Codex that
/// answers a conversation's listing for another folder, or with another count, is refused and the
/// folder listed instead. Fails as the connection's request does, and with `CodexError::Transport`
/// when the folder's listing names another folder or count.
pub(crate) async fn list_session_hooks_on(
    connection: &CodexAppServerConnection,
    conversation: Option<CodexListedConversation<'_>>,
    folder: &str,
    hook_commands: Option<&CodexHookCommands>,
    sources: Option<&HookSources>,
    guards: &[&CancellationToken],
) -> Result<ProviderHookSource, CodexError> {
    if let Some(conversation) = conversation {
        match list_hooks(
            connection,
            CodexHookListTarget::Conversation(conversation.thread_id),
            guards,
        )
        .await
        {
            Ok(reply) => {
                if let Some(entry) = sole_entry_for(reply, conversation.cwd) {
                    return compose_hook_source(entry, hook_commands, sources);
                }
            }
            Err(error) if error.is_thread_not_found() => {}
            Err(error) => return Err(error),
        }
    }
    let reply = list_hooks(connection, CodexHookListTarget::Folder(folder), guards).await?;
    let entry = sole_entry_for(reply, folder).ok_or_else(|| CodexError::Transport {
        detail: format!(
            "The Codex service's \"{HOOKS_LIST_METHOD}\" reply for the folder \"{folder}\" names \
             another folder or count"
        ),
        cause: None,
    })?;
    compose_hook_source(entry, hook_commands, sources)
}

/// The reply's one entry when it lists exactly `cwd`, else `None`.
pub(super) fn sole_entry_for(reply: HooksListReply, cwd: &str) -> Option<HooksListEntry> {
    let [entry]: [HooksListEntry; 1] = reply.data.try_into().ok()?;
    (entry.cwd.as_deref() == Some(cwd)).then_some(entry)
}

// The entry as the contract's folder: each hook that is not the daemon's own, and one warning for
// each hook that cannot be carried, carried as Codex sent them. Fails when no path can carry the
// entry's folder.
fn compose_hook_source(
    entry: HooksListEntry,
    hook_commands: Option<&CodexHookCommands>,
    sources: Option<&HookSources>,
) -> Result<ProviderHookSource, CodexError> {
    let folder = FilesystemPath::new(entry.cwd.unwrap_or_default()).map_err(|error| {
        CodexError::Transport {
            detail: format!(
                "The Codex service's \"{HOOKS_LIST_METHOD}\" reply names a folder no path can carry"
            ),
            cause: Some(Box::new(error)),
        }
    })?;
    let mut hooks = Vec::new();
    let diagnostic = |message| {
        ComposedText::new(match sources {
            Some(files) => files.diagnostic(message),
            None => message,
        })
    };
    let mut warnings: Vec<ComposedText> =
        entry.warnings.into_iter().filter_map(diagnostic).collect();
    for hook in &entry.hooks {
        let Ok(mut row) = HooksListRow::deserialize(hook) else {
            warnings.extend(unreadable_hook_warning(None));
            continue;
        };
        if is_daemon_hook(&row, hook_commands) {
            continue;
        }
        if row.source.as_deref() == Some("user")
            && let Some(path) = row.source_path.as_deref()
            && let Some(original) = sources.and_then(|files| files.original(path))
        {
            row.source_path = Some(original);
        }
        match compose_provider_hook(&row) {
            Some(provider_hook) => hooks.push(provider_hook),
            None => warnings.extend(unreadable_hook_warning(row.handler_type.as_deref())),
        }
    }
    // Codex's own message, at the file it names, else at the folder; a message with no words
    // carries nothing to show.
    let errors = entry
        .errors
        .into_iter()
        .filter_map(|error| {
            Some(ProviderHookError {
                path: error
                    .path
                    .and_then(|path| {
                        let source = sources
                            .and_then(|files| files.original(&path))
                            .unwrap_or(path);
                        FilesystemPath::new(source).ok()
                    })
                    .unwrap_or_else(|| folder.clone()),
                message: diagnostic(error.message)?,
            })
        })
        .collect();
    if sources.is_some_and(|files| files.changed.is_cancelled()) {
        return Err(CodexError::Transport {
            detail: "The personal Codex hooks changed while they were being listed.".to_owned(),
            cause: None,
        });
    }
    Ok(ProviderHookSource {
        folder,
        hooks,
        errors,
        warnings,
    })
}

// The warning a hook the listing cannot carry leaves in its place: with the handler type Codex
// sent where it is one the contract has no arm for, else plain.
fn unreadable_hook_warning(handler_type: Option<&str>) -> Option<ComposedText> {
    ComposedText::new(match handler_type {
        Some("command" | "mcpTool" | "prompt" | "agent" | "") | None => {
            "Couldn't read hook".to_owned()
        }
        Some(handler_type) => format!("Couldn't read hook · {handler_type}"),
    })
}

// `hook` as the contract carries it; `None` for an unknown handler or a member it cannot carry.
fn compose_provider_hook(hook: &HooksListRow) -> Option<SessionProviderHook> {
    let text = |value: Option<&str>| value.map(str::to_owned).and_then(ComposedText::new);
    let key = text(hook.key.as_deref())?;
    let event = text(hook.event_name.as_deref())?;
    let matcher = match hook.matcher.clone() {
        Some(matcher) => Some(NulFreeText::new(matcher).ok()?),
        None => None,
    };
    let timeout_seconds = SafeInt::new(hook.timeout_sec?)?;
    let status_message = text(hook.status_message.as_deref());
    let source_path = FilesystemPath::new(hook.source_path.clone()?).ok()?;
    let source = text(hook.source.as_deref())?;
    let plugin_id = text(hook.plugin_id.as_deref());
    let enabled = hook.enabled?;
    let managed = hook.is_managed?;
    let hash = text(hook.current_hash.as_deref())?;
    let trust_status = text(hook.trust_status.as_deref())?;
    Some(match hook.handler_type.as_deref()? {
        "command" => SessionProviderHook::Command {
            key,
            event,
            matcher,
            timeout_seconds,
            status_message,
            source_path,
            source,
            plugin_id,
            enabled,
            managed,
            hash,
            trust_status,
            command: text(hook.command.as_deref())?,
            is_async: hook.is_async.unwrap_or_default(),
            server: None,
            tool: None,
        },
        "mcpTool" => SessionProviderHook::McpTool {
            key,
            event,
            matcher,
            timeout_seconds,
            status_message,
            source_path,
            source,
            plugin_id,
            enabled,
            managed,
            hash,
            trust_status,
            command: None,
            is_async: None,
            server: text(hook.server.as_deref())?,
            tool: text(hook.tool.as_deref())?,
        },
        "prompt" => SessionProviderHook::Prompt {
            key,
            event,
            matcher,
            timeout_seconds,
            status_message,
            source_path,
            source,
            plugin_id,
            enabled,
            managed,
            hash,
            trust_status,
            command: None,
            is_async: None,
            server: None,
            tool: None,
        },
        "agent" => SessionProviderHook::Agent {
            key,
            event,
            matcher,
            timeout_seconds,
            status_message,
            source_path,
            source,
            plugin_id,
            enabled,
            managed,
            hash,
            trust_status,
            command: None,
            is_async: None,
            server: None,
            tool: None,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::session::inspector::{ProviderHookSource, SessionProviderHook};
    use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;

    use super::{CodexListedConversation, list_session_hooks_on};
    use crate::service::command_line::CodexHookCommands;
    use crate::session::errors::CodexError;
    use crate::transport::connection::scripted_service::{ScriptedService, scripted_connection};

    /// The loaded conversation.
    const THREAD_ID: &str = "thread-1";
    /// The session's folder, which the loaded conversation runs in.
    const FOLDER: &str = "/work/app";
    /// The daemon's command hook before each tool call.
    const DAEMON_PRE_TOOL_USE: &str = "'/opt/sidekicks/daemon' hook provider pre-tool-use";
    /// The daemon's command hook after each tool call.
    const DAEMON_POST_TOOL_USE: &str = "'/opt/sidekicks/daemon' hook provider post-tool-use";

    // The request a listing sends, and what the stand-in answers it with.
    enum Step {
        Conversation(Answer),
        Folder(Answer),
    }

    enum Answer {
        // One entry per folder named, each with `hooks`.
        Entries(Vec<&'static str>, Vec<Value>),
        // Codex's error answer.
        Refusal(i64, &'static str),
    }

    fn daemon_commands() -> CodexHookCommands {
        CodexHookCommands {
            pre_tool_use: DAEMON_PRE_TOOL_USE.to_owned(),
            post_tool_use: DAEMON_POST_TOOL_USE.to_owned(),
        }
    }

    // A listed hook from `source`, keyed `key`, with `handler`'s members.
    fn listed(key: &str, source: &str, handler: &Value) -> Value {
        let mut row = json!({
            "key": key,
            "eventName": "preToolUse",
            "matcher": "Bash",
            "timeoutSec": 30,
            "statusMessage": null,
            "sourcePath": "/work/app/.codex/config.toml",
            "source": source,
            "pluginId": null,
            "displayOrder": 0,
            "enabled": true,
            "isManaged": false,
            "currentHash": "sha256:1",
            "trustStatus": "trusted",
        });
        for (member, value) in handler.as_object().expect("a handler is an object") {
            row[member] = value.clone();
        }
        row
    }

    fn command(command: &str) -> Value {
        json!({ "handlerType": "command", "command": command, "async": false })
    }

    fn tool(server: &str) -> Value {
        json!({ "handlerType": "mcpTool", "server": server, "tool": "pre_tool_use" })
    }

    // Answers each step in turn, checking the form each request takes, then lists.
    async fn run_listing(
        conversation: Option<CodexListedConversation<'static>>,
        steps: Vec<Step>,
    ) -> (Result<ProviderHookSource, CodexError>, ScriptedService) {
        let (connection, mut script, _frames) = scripted_connection();
        let answering = async {
            for step in steps {
                let request = script.next_sent().await;
                assert_eq!(request["method"], "hooks/list");
                let answer = match step {
                    Step::Conversation(answer) => {
                        assert_eq!(request["params"]["threadId"], THREAD_ID, "{request}");
                        answer
                    }
                    Step::Folder(answer) => {
                        assert_eq!(request["params"]["cwds"], json!([FOLDER]), "{request}");
                        assert!(request["params"]["threadId"].is_null(), "{request}");
                        answer
                    }
                };
                match answer {
                    Answer::Entries(folders, hooks) => {
                        let data: Vec<Value> = folders
                            .into_iter()
                            .map(|cwd| {
                                json!({
                                    "cwd": cwd,
                                    "hooks": hooks,
                                    "warnings": ["a hook file is unreadable"],
                                    "errors": [{
                                        "path": "/work/app/.codex/hooks.json",
                                        "message": "bad matcher",
                                    }],
                                })
                            })
                            .collect();
                        script.answer(&request, &json!({ "data": data }));
                    }
                    Answer::Refusal(code, message) => script.send(&json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "error": { "code": code, "message": message },
                    })),
                }
            }
        };
        let commands = daemon_commands();
        let (listed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                list_session_hooks_on(
                    &connection,
                    conversation,
                    FOLDER,
                    Some(&commands),
                    None,
                    &[]
                ),
                answering
            )
        })
        .await
        .expect("the listing settles");
        (listed, script)
    }

    fn listed_keys(source: &ProviderHookSource) -> Vec<&str> {
        source
            .hooks
            .iter()
            .map(|hook| match hook {
                SessionProviderHook::Command { key, .. }
                | SessionProviderHook::McpTool { key, .. }
                | SessionProviderHook::Prompt { key, .. }
                | SessionProviderHook::Agent { key, .. } => key.as_str(),
            })
            .collect()
    }

    // The daemon's own rows are dropped by what they run, in both handler forms, and every other
    // row is listed, an agent's own `sessionFlags` rows among them; an unknown handler and an
    // unreadable row each leave one warning. Killed by a filter on source alone, on command alone,
    // by key, or one that drops what it cannot place.
    #[rstest]
    #[case::conversation(true)]
    #[case::folder(false)]
    #[tokio::test]
    async fn the_daemons_own_hooks_are_dropped_by_what_they_run(#[case] is_loaded: bool) {
        let hooks = vec![
            listed("daemon-pre", "sessionFlags", &command(DAEMON_PRE_TOOL_USE)),
            listed(
                "daemon-post",
                "sessionFlags",
                &command(DAEMON_POST_TOOL_USE),
            ),
            listed(
                "daemon-tool",
                "sessionFlags",
                &tool(DAEMON_HOOKS_TOOL_SERVER_NAME),
            ),
            listed("agent-command", "sessionFlags", &command("./check.sh")),
            listed("agent-tool", "sessionFlags", &tool("linter")),
            listed("project-copy", "project", &command(DAEMON_PRE_TOOL_USE)),
            listed("user-tool", "user", &tool(DAEMON_HOOKS_TOOL_SERVER_NAME)),
            listed("prompt", "user", &json!({ "handlerType": "prompt" })),
            listed("agent", "plugin", &json!({ "handlerType": "agent" })),
            listed("future", "user", &json!({ "handlerType": "webhook" })),
            json!({ "key": "broken", "enabled": "yes" }),
        ];
        let (conversation, step) = if is_loaded {
            (
                Some(CodexListedConversation {
                    thread_id: THREAD_ID,
                    cwd: FOLDER,
                }),
                Step::Conversation(Answer::Entries(vec![FOLDER], hooks)),
            )
        } else {
            (None, Step::Folder(Answer::Entries(vec![FOLDER], hooks)))
        };
        let (listed, _script) = run_listing(conversation, vec![step]).await;
        let source = listed.expect("the folder is listed");
        assert_eq!(source.folder.as_str(), FOLDER);
        assert_eq!(
            listed_keys(&source),
            [
                "agent-command",
                "agent-tool",
                "project-copy",
                "user-tool",
                "prompt",
                "agent"
            ]
        );
        let warnings: Vec<&str> = source
            .warnings
            .iter()
            .map(sidekicks_contracts::wire::text::ComposedText::as_str)
            .collect();
        assert_eq!(
            warnings,
            [
                "a hook file is unreadable",
                "Couldn't read hook · webhook",
                "Couldn't read hook",
            ]
        );
        assert_eq!(source.errors.len(), 1);
        assert_eq!(source.errors[0].message.as_str(), "bad matcher");
    }

    // A loaded conversation is listed by its id, and the folder only when Codex no longer holds it
    // or answers for another folder or count; a folder's listing for another folder is refused,
    // and any other refusal surfaces. Killed by always listing the folder, by accepting another
    // folder's answer, and by a fallback on every refusal.
    #[rstest]
    #[case::the_conversation(
        true,
        vec![Step::Conversation(Answer::Entries(vec![FOLDER], Vec::new()))],
        true
    )]
    #[case::a_conversation_gone(
        true,
        vec![
            Step::Conversation(Answer::Refusal(-32600, "thread not found: thread-1")),
            Step::Folder(Answer::Entries(vec![FOLDER], Vec::new())),
        ],
        true
    )]
    #[case::a_conversation_answered_for_another_folder(
        true,
        vec![
            Step::Conversation(Answer::Entries(vec!["/elsewhere"], Vec::new())),
            Step::Folder(Answer::Entries(vec![FOLDER], Vec::new())),
        ],
        true
    )]
    #[case::a_conversation_answered_with_two_folders(
        true,
        vec![
            Step::Conversation(Answer::Entries(vec![FOLDER, "/elsewhere"], Vec::new())),
            Step::Folder(Answer::Entries(vec![FOLDER], Vec::new())),
        ],
        true
    )]
    #[case::another_invalid_request(
        true,
        vec![Step::Conversation(Answer::Refusal(-32600, "specify either threadId or cwds"))],
        false
    )]
    #[case::the_folder(false, vec![Step::Folder(Answer::Entries(vec![FOLDER], Vec::new()))], true)]
    #[case::the_folder_answered_for_another(
        false,
        vec![Step::Folder(Answer::Entries(vec!["/elsewhere"], Vec::new()))],
        false
    )]
    #[case::the_folder_answered_with_none(
        false,
        vec![Step::Folder(Answer::Entries(Vec::new(), Vec::new()))],
        false
    )]
    #[case::another_error(
        false,
        vec![Step::Folder(Answer::Refusal(-32603, "hook discovery task failed"))],
        false
    )]
    #[tokio::test]
    async fn a_session_is_listed_by_its_conversation_else_by_its_folder(
        #[case] is_loaded: bool,
        #[case] steps: Vec<Step>,
        #[case] is_listed: bool,
    ) {
        let conversation = is_loaded.then_some(CodexListedConversation {
            thread_id: THREAD_ID,
            cwd: FOLDER,
        });
        let (listed, mut script) = run_listing(conversation, steps).await;
        match (listed, is_listed) {
            (Ok(source), true) => assert_eq!(source.folder.as_str(), FOLDER),
            (Err(_), false) => {}
            (listed, _) => panic!(
                "listed {:?}, expected a listing: {is_listed}",
                listed.is_ok()
            ),
        }
        assert!(
            script
                .next_sent_within(Duration::from_millis(100))
                .await
                .is_none(),
            "no request beyond the ones answered"
        );
    }
}
