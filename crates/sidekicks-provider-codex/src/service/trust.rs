//! Scope trust to the exact hooks the app supplies on a launch or one thread. The same
//! declarations and provider identities must survive the read on the real connection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use self::personal::PersonalHooks;
use crate::hooks::collaboration::CollaborationTools;
use crate::service::command_line::{
    CODEX_HOOK_TIMEOUT, CodexHookCommands, TerminalServiceHooks, read_terminal_service_hooks,
    write_config_override,
};
use crate::service::home::CodexServiceKind;
use crate::service::hook_listing::{
    CodexHookListTarget, HookAdmission, HooksListReply, HooksListRow, SESSION_FLAGS_HOOK_SOURCE,
    list_hooks, sole_entry_for,
};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::settings::hook_rows::{
    CodexHookRow, HOOKS_KEY, check_helper_scope, codex_daemon_hook_rows,
    compose_codex_hooks_config, sends_codex_daemon_hook_rows,
};
use crate::thread::view::read_thread_paths;
use crate::transport::connection::CodexAppServerConnection;

mod discovery;
mod personal;
pub(super) use discovery::HookCache;

struct HookIdentity {
    key: String,
    hash: String,
    // The provider may have selected the saved Windows command for this installation.
    command: Option<String>,
}

#[derive(Default)]
struct HookRows {
    rows: Vec<CodexHookRow>,
    identities: Vec<HookIdentity>,
}

/// The declarations and identities from the accepted request, kept together through retries.
pub(crate) struct ThreadHooks {
    expected: Arc<HookRows>,
    personal: PersonalHooks,
    inherited: bool,
    verify_empty: bool,
    /// Whether the final server table admitted the daemon's tools.
    pub(crate) has_daemon: bool,
}

impl ThreadHooks {
    /// A recovered child can outlive the setting that allowed its start. Refuse to give
    /// it the lead's own tool hooks even when new helpers are disabled.
    pub(crate) fn check_helper_scope(&self) -> Result<(), CodexError> {
        check_helper_scope(&self.expected.rows)
    }

    /// Identifies only the hooks admitted on this particular attempt. Fails when Codex cannot
    /// identify every declaration before it receives the start, fork or resume.
    pub(crate) async fn prepare(
        service: &CodexService,
        connection: &CodexAppServerConnection,
        admission: &Arc<HookAdmission>,
        servers: &Map<String, Value>,
        agent_rows: Vec<CodexHookRow>,
        verify_empty: bool,
    ) -> Result<Self, CodexError> {
        let has_daemon = sends_codex_daemon_hook_rows(servers);
        let private = !agent_rows.is_empty();
        let mut rows = if has_daemon {
            codex_daemon_hook_rows()
        } else {
            Vec::new()
        };
        rows.extend(agent_rows);
        Ok(Self {
            expected: discovery::discover(service, rows, private).await?,
            personal: PersonalHooks::prepare(service, connection, admission).await?,
            inherited: false,
            verify_empty,
            has_daemon,
        })
    }

    /// Inherit the verified terminal commands or send only a gate for collaboration calls.
    /// Fails when this installation cannot supply or identify a required hook.
    pub(crate) async fn for_copy(
        service: &CodexService,
        connection: &CodexAppServerConnection,
        admission: &Arc<HookAdmission>,
        collaboration: &CollaborationTools,
    ) -> Result<Self, CodexError> {
        if let Some(mut inherited) = Self::inherited(service).await? {
            inherited.personal = PersonalHooks::prepare(service, connection, admission).await?;
            return Ok(inherited);
        }
        let rows = match terminal_commands(service)? {
            TerminalServiceHooks::NoHooks => Vec::new(),
            TerminalServiceHooks::Daemon(commands) => {
                vec![commands.pre_tool_gate(collaboration.copy_matcher())]
            }
            TerminalServiceHooks::ProgramReplaced => {
                return Err(refusal(
                    "The daemon changed while preparing the Codex hooks.",
                ));
            }
        };
        Ok(Self {
            expected: discovery::discover(service, rows, false).await?,
            personal: PersonalHooks::prepare(service, connection, admission).await?,
            inherited: false,
            verify_empty: false,
            has_daemon: false,
        })
    }

    /// Only an actual command gate entitles a copy to routing on its primary.
    pub(crate) fn routes_copy(&self) -> bool {
        !self.expected.rows.is_empty()
    }

    /// Keep the personal selection current through the transport's last check.
    pub(crate) fn guards<'a>(
        &'a self,
        existing: &[&'a CancellationToken],
    ) -> Vec<&'a CancellationToken> {
        existing
            .iter()
            .copied()
            .chain(self.personal.guards())
            .collect()
    }

    /// A terminal owned by this daemon can be waiting for a safe replacement. Refuse new
    /// work there unless the live process has the expected commands. Independent services
    /// keep their own settings and have no app commands to verify.
    pub(crate) async fn inherited(service: &CodexService) -> Result<Option<Self>, CodexError> {
        let Some(commands) = inherited_commands(service)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            expected: discovery::discover(service, commands.rows(), false).await?,
            personal: PersonalHooks::default(),
            inherited: true,
            verify_empty: false,
            has_daemon: false,
        }))
    }

    /// Keep app declarations and personal file approvals in one session layer.
    pub(crate) fn apply(&self, config: &mut Option<Map<String, Value>>) {
        if self.inherited || self.expected.rows.is_empty() && !self.personal.needs_confirmation() {
            return;
        }
        let config = config.get_or_insert_default();
        let mut hooks = compose_codex_hooks_config(&self.expected.rows);
        let mut state = self.expected.state();
        self.personal.apply(config, &mut state);
        if !state.is_empty() {
            hooks.insert("state".to_owned(), Value::Object(state));
        }
        if !hooks.is_empty() {
            config.insert(HOOKS_KEY.to_owned(), Value::Object(hooks));
        }
    }

    /// Fails if the actual conversation lacks a required hook or trusts another declaration.
    pub(crate) async fn confirm(
        &self,
        connection: &CodexAppServerConnection,
        thread_id: &str,
        thread: &RawValue,
    ) -> Result<(), CodexError> {
        if !self.check_loaded(connection, thread_id, thread).await? {
            return Err(refusal("Codex loaded different personal hook settings."));
        }
        Ok(())
    }

    /// A loaded writer may retain an earlier personal selection. Keep observing
    /// its turn but never reuse it without a checked fork. The daemon's gates
    /// and the login that authorized the request are still mandatory.
    pub(crate) async fn check_loaded(
        &self,
        connection: &CodexAppServerConnection,
        thread_id: &str,
        thread: &RawValue,
    ) -> Result<bool, CodexError> {
        let guards = self.personal.admission_guards();
        if guards.iter().any(|guard| guard.is_cancelled()) {
            return Err(crate::service::command::changed_command_home());
        }
        if self.expected.rows.is_empty()
            && !self.verify_empty
            && !self.personal.needs_confirmation()
        {
            return Ok(true);
        }
        let reply = list_hooks(
            connection,
            CodexHookListTarget::Conversation(thread_id),
            &guards,
        )
        .await
        .map_err(list_failure)?;
        let cwd = read_thread_paths(thread)
            .cwd
            .ok_or_else(|| refusal("Codex did not report this conversation’s working folder."))?;
        let entry = sole_entry_for(reply, &cwd).ok_or_else(|| {
            refusal("Codex did not list hooks for this conversation’s working folder.")
        })?;
        let reply = HooksListReply { data: vec![entry] };
        if !self.expected.rows.is_empty() || self.verify_empty {
            self.expected.confirm(&reply)?;
        }
        Ok(self.personal.confirm(&reply).is_ok())
    }
}

/// Hooks prepared for a new terminal process. Publish its commands only after verification.
pub(super) struct TerminalHooks {
    commands: Option<CodexHookCommands>,
    expected: Arc<HookRows>,
}

impl TerminalHooks {
    /// Prepares the launch switches. Fails if the program changed or Codex cannot identify
    /// the exact commands this installation would run.
    pub(super) async fn prepare(
        service: &CodexService,
        overrides: &mut Vec<String>,
    ) -> Result<Self, CodexError> {
        let commands = match terminal_commands(service)? {
            TerminalServiceHooks::Daemon(commands) => Some(commands),
            TerminalServiceHooks::NoHooks => None,
            TerminalServiceHooks::ProgramReplaced => {
                return Err(refusal(
                    "The daemon changed while preparing the Codex hooks.",
                ));
            }
        };
        let expected = if let Some(commands) = &commands {
            let rows = commands.rows();
            let expected = discovery::discover(service, rows, false).await?;
            for (event, groups) in compose_codex_hooks_config(&expected.rows) {
                overrides.push(write_config_override(&format!("hooks.{event}"), &groups)?);
            }
            // A dotted assignment inside a hook's key is not a state table.
            overrides.push(write_config_override(
                "hooks.state",
                &Value::Object(expected.state()),
            )?);
            expected
        } else {
            Arc::default()
        };
        Ok(Self { commands, expected })
    }

    /// Fails if this connection cannot confirm the launch's commands.
    pub(super) async fn confirm(
        self,
        connection: &CodexAppServerConnection,
    ) -> Result<TerminalVerification, CodexError> {
        if self.commands.is_some() {
            let reply = list_hooks(connection, CodexHookListTarget::ServiceFolder, &[])
                .await
                .map_err(list_failure)?;
            self.expected.confirm(&reply)?;
        }
        Ok(TerminalVerification {
            commands: self.commands,
            restart: false,
        })
    }
}

/// A managed terminal must have verified commands before it can accept new work.
/// Independent services and installations without hook mode need none.
pub(super) fn inherited_commands(
    service: &CodexService,
) -> Result<Option<CodexHookCommands>, CodexError> {
    if service.kind() != CodexServiceKind::Terminal || !service.dependencies().dispatches_hook_mode
    {
        return Ok(None);
    }
    service
        .hook_commands()
        .map(Some)
        .ok_or_else(|| refusal("Codex has not confirmed the terminal session's hooks."))
}

/// The terminal commands for the service's place. Fails if a command cannot be composed.
fn terminal_commands(service: &CodexService) -> Result<TerminalServiceHooks, CodexError> {
    let dependencies = service.dependencies();
    read_terminal_service_hooks(
        dependencies.dispatches_hook_mode,
        (dependencies.session_shell_kind)(),
        dependencies.guest.as_deref(),
    )
    .map_err(|error| CodexError::Transport {
        detail: "The daemon's hook commands could not be composed.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

/// Hook commands retained only if the supervisor adopts this connection.
#[derive(Default)]
pub(super) struct TerminalVerification {
    /// Commands composed for this installation and verified by the listing.
    pub(super) commands: Option<CodexHookCommands>,
    /// The existing service cannot take new threads with this daemon's hooks.
    pub(super) restart: bool,
}

/// Checks one retained terminal. A failed listing refuses the join without
/// taking ownership of the process. Never publish commands from the listing.
pub(super) async fn verify_retained_terminal(
    service: &CodexService,
    connection: &CodexAppServerConnection,
) -> Result<TerminalVerification, CodexError> {
    let reply = list_hooks(connection, CodexHookListTarget::ServiceFolder, &[])
        .await
        .map_err(list_failure)?;
    let listed = listed_rows(&reply, SESSION_FLAGS_HOOK_SOURCE)?;
    let commands = match terminal_commands(service)? {
        TerminalServiceHooks::NoHooks if listed.is_empty() => {
            return Ok(TerminalVerification::default());
        }
        TerminalServiceHooks::Daemon(commands) => {
            let expected = discovery::discover(service, commands.rows(), false).await?;
            expected
                .confirm_listed(&reply, &listed)
                .ok()
                .map(|()| commands)
        }
        TerminalServiceHooks::NoHooks | TerminalServiceHooks::ProgramReplaced => None,
    };
    Ok(TerminalVerification {
        restart: commands.is_none(),
        commands,
    })
}

impl HookRows {
    // Only the trust field is ours. A person's disabled state must remain effective.
    fn state(&self) -> Map<String, Value> {
        self.identities
            .iter()
            .map(|row| (row.key.clone(), json!({"trusted_hash": row.hash})))
            .collect()
    }

    fn confirm(&self, reply: &HooksListReply) -> Result<(), CodexError> {
        let listed = listed_rows(reply, SESSION_FLAGS_HOOK_SOURCE)?;
        self.confirm_listed(reply, &listed)
    }

    fn confirm_listed(
        &self,
        reply: &HooksListReply,
        listed: &[HooksListRow],
    ) -> Result<(), CodexError> {
        let by_key: HashMap<_, _> = listed
            .iter()
            .filter_map(|hook| Some((hook.key.as_deref()?, hook)))
            .collect();
        for (row, identity) in self.rows.iter().zip(&self.identities) {
            let problem = match by_key.get(identity.key.as_str()) {
                Some(hook) if hook.enabled != Some(true) => "disabled",
                Some(hook) if !is_trusted(hook) => "untrusted",
                Some(hook)
                    if hook.current_hash.as_ref() == Some(&identity.hash)
                        && hook.command == identity.command
                        && matches_handler(hook, row) =>
                {
                    continue;
                }
                Some(_) => "modified",
                None => "missing",
            };
            return Err(listing_failure(
                reply,
                format!("Codex reported the {} hook as {problem}.", row.event),
            ));
        }
        if listed.len() != self.rows.len() {
            return Err(refusal("Codex listed unexpected hooks for this session."));
        }
        Ok(())
    }
}

// The provider can echo a private matcher, command or tool input in an error. Keep the
// diagnosis and the RPC code, never copy arbitrary text from a private listing.
fn list_failure(error: CodexError) -> CodexError {
    if error.is_connection_closed() {
        return refusal("The Codex connection closed before it could list hooks.");
    }
    match error {
        CodexError::ProviderRequest { code, .. } => {
            refusal(&format!("Codex refused to list hooks (error {code})."))
        }
        CodexError::Transport { .. } => refusal("Codex did not return a readable hook listing."),
        CodexError::RequestTooLarge { .. }
        | CodexError::Unanswered { .. }
        | CodexError::RewindBoundaryUnsupported { .. }
        | CodexError::SessionClosed { .. }
        | CodexError::SessionAlreadyLive { .. }
        | CodexError::SessionTurnInFlight { .. }
        | CodexError::TurnWithdrawn { .. }
        | CodexError::MemoryModeNotSet(_)
        | CodexError::MemoryModeNotMovedBack { .. }
        | CodexError::PortFailed { .. }
        | CodexError::Driver(_)
        | CodexError::ConfigUnreadable(_)
        | CodexError::AnswerSubstituted
        | CodexError::DriverConfig { .. } => error,
    }
}

fn listing_failure(reply: &HooksListReply, mut detail: String) -> CodexError {
    for entry in &reply.data {
        if entry
            .errors
            .iter()
            .any(|error| error.message.contains("matcher"))
            || entry
                .warnings
                .iter()
                .any(|warning| warning.contains("matcher"))
        {
            detail.push_str(" Codex reported a problem with a hook matcher.");
        } else if !entry.errors.is_empty() {
            detail.push_str(" Codex could not load a hook file.");
        } else if !entry.warnings.is_empty() {
            detail.push_str(" Codex reported a warning while loading hooks.");
        }
    }
    CodexError::Transport {
        detail,
        cause: None,
    }
}

fn is_trusted(hook: &HooksListRow) -> bool {
    hook.enabled == Some(true)
        && matches!(hook.trust_status.as_deref(), Some("trusted" | "managed"))
}

// Reject a missing source, malformed row or duplicate position instead of silently shifting
// the next handler into its place. A hook in another layer can never supply a missing row.
fn listed_rows(reply: &HooksListReply, source: &str) -> Result<Vec<HooksListRow>, CodexError> {
    let [entry] = reply.data.as_slice() else {
        return Err(refusal("Codex did not return one hook listing."));
    };
    let mut rows = Vec::new();
    let mut keys = HashSet::new();
    let mut positions = HashSet::new();
    for value in &entry.hooks {
        let hook = HooksListRow::deserialize(value)
            .map_err(|_private| refusal("Codex returned an unreadable hook."))?;
        let Some(layer) = hook.source.as_deref() else {
            return Err(refusal("Codex omitted the source of a hook."));
        };
        if layer != source {
            continue;
        }
        let valid_key = hook
            .key
            .as_deref()
            .is_some_and(|key| !key.is_empty() && key.trim() == key && keys.insert(key.to_owned()));
        let valid_position = hook
            .display_order
            .is_some_and(|order| order >= 0 && positions.insert(order));
        if !valid_key
            || !valid_position
            || hook.plugin_id.is_some()
            || hook.environment_id.is_some()
        {
            return Err(refusal("Codex returned ambiguous hook identities."));
        }
        rows.push(hook);
    }
    rows.sort_by_key(|hook| hook.display_order);
    Ok(rows)
}

// Restore the caller's order from Codex's per-event order. Every handler has its own group.
fn read_identities(
    reply: &HooksListReply,
    source: &str,
    rows: &[CodexHookRow],
) -> Result<Vec<HookIdentity>, CodexError> {
    let listed = listed_rows(reply, source)?;
    let incomplete = || {
        listing_failure(
            reply,
            "Codex could not identify every requested hook.".to_owned(),
        )
    };
    if rows.len() != listed.len() {
        return Err(incomplete());
    }
    let mut events: HashMap<&str, VecDeque<_>> = HashMap::new();
    for hook in &listed {
        let event = hook.event_name.as_deref().ok_or_else(incomplete)?;
        events.entry(event).or_default().push_back(hook);
    }
    let mut identities = Vec::with_capacity(rows.len());
    for row in rows {
        let hook = events
            .get_mut(event_name(row).as_str())
            .and_then(VecDeque::pop_front)
            .ok_or_else(incomplete)?;
        if !matches_handler(hook, row) {
            return Err(incomplete());
        }
        identities.push(HookIdentity {
            key: hook.key.clone().ok_or_else(incomplete)?,
            command: hook.command.clone(),
            hash: hook
                .current_hash
                .clone()
                .filter(|hash| !hash.trim().is_empty())
                .ok_or_else(incomplete)?,
        });
    }
    Ok(identities)
}

fn event_name(row: &CodexHookRow) -> String {
    let mut event = row.event.clone();
    if let Some(first) = event.get_mut(..1) {
        first.make_ascii_lowercase();
    }
    event
}

// The event is the sole private-declaration field used on the marker command line.
// Codex ignores matchers on events that have no match target.
fn effective_matcher(row: &CodexHookRow) -> Result<Option<&str>, CodexError> {
    match row.event.as_str() {
        "PreModelRequest" | "PostModelRequest" | "UserPromptSubmit" | "Stop" | "Interrupt" => {
            Ok(None)
        }
        "PreToolUse" | "PostToolUse" | "PermissionRequest" | "SessionStart" | "SessionEnd"
        | "SubagentStart" | "SubagentStop" | "PreCompact" | "PostCompact" => {
            Ok(row.matcher.as_deref())
        }
        _ => Err(refusal("Codex cannot identify the requested hook event.")),
    }
}

fn matches_handler(hook: &HooksListRow, row: &CodexHookRow) -> bool {
    let field = |key: &str| row.handler.get(key).and_then(Value::as_str);
    if hook.event_name.as_ref() != Some(&event_name(row))
        || !effective_matcher(row).is_ok_and(|matcher| hook.matcher.as_deref() == matcher)
    {
        return false;
    }
    // Codex caps both short lifecycle events at three seconds, including tool gates.
    let timeout = match row.event.as_str() {
        "SessionEnd" | "Interrupt" => 3,
        _ => CODEX_HOOK_TIMEOUT.as_secs(),
    };
    if row.handler.get("timeout").and_then(Value::as_u64) == Some(CODEX_HOOK_TIMEOUT.as_secs())
        && hook.timeout_sec != Some(timeout)
    {
        return false;
    }
    match (field("type"), hook.handler_type.as_deref()) {
        (Some("command"), Some("command")) => {
            let runs_async = row.event != "SessionEnd"
                && row.handler.get("async").and_then(Value::as_bool) == Some(true);
            hook.is_async == Some(runs_async)
                && hook.command.as_deref().is_some_and(|command| {
                    ["command", "commandWindows", "command_windows"]
                        .iter()
                        .any(|key| field(key) == Some(command))
                })
        }
        (Some("mcp_tool"), Some("mcpTool")) => {
            hook.server.is_some()
                && hook.server.as_deref() == field("server")
                && hook.tool.is_some()
                && hook.tool.as_deref() == field("tool")
        }
        _ => false,
    }
}

fn refusal(detail: &str) -> CodexError {
    CodexError::Transport {
        detail: detail.to_owned(),
        cause: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Value, json};

    use super::{HookRows, PersonalHooks, ThreadHooks, read_identities};
    use crate::service::hook_listing::{HooksListReply, SESSION_FLAGS_HOOK_SOURCE};
    use crate::service::supervisor::test_service::listed_daemon_hook_rows;
    use crate::session::errors::CodexError;
    use crate::thread::settings::hook_rows::codex_daemon_hook_rows;
    use crate::transport::connection::scripted_service::scripted_connection;

    /// The conversation the check lists the hooks of.
    const THREAD_ID: &str = "thread-1";

    // The listed hook of the daemon's row on `event`, from the session flags under `trust`.
    fn listed_row(event: &str, trust: &str) -> Value {
        let mut listed = listed_daemon_hook_rows()
            .find(|row| row["eventName"] == event)
            .expect("a daemon hook on this event");
        listed["trustStatus"] = json!(trust);
        listed
    }

    // The daemon's row on `event`, trusted, that the person's hook state switched off.
    fn disabled_row(event: &str) -> Value {
        let mut row = listed_row(event, "trusted");
        row["enabled"] = json!(false);
        row
    }

    // A conversation starts only when it lists every row its config sent as trusted, and a start
    // that fails names the row and keeps the provider's diagnosis private. Killed by a
    // listing of the service's hooks in place of the conversation's, by an untrusted row counted
    // as listed, and by a trusted row that is switched off counted as listed.
    #[rstest]
    #[case::every_row_trusted(
        vec![
            listed_row("preToolUse", "trusted"),
            listed_row("postToolUse", "trusted"),
            listed_row("preModelRequest", "trusted"),
            listed_row("postModelRequest", "trusted"),
            listed_row("subagentStop", "trusted"),
            listed_row("stop", "trusted"),
        ],
        None
    )]
    #[case::a_row_missing(
        vec![listed_row("preToolUse", "trusted")],
        Some("PostToolUse hook as missing")
    )]
    #[case::a_row_untrusted(
        vec![listed_row("preToolUse", "untrusted"), listed_row("postToolUse", "trusted")],
        Some("PreToolUse hook as untrusted")
    )]
    #[case::a_row_disabled(
        vec![
            listed_row("preToolUse", "trusted"),
            listed_row("postToolUse", "trusted"),
            listed_row("preModelRequest", "trusted"),
            disabled_row("postModelRequest"),
        ],
        Some("PostModelRequest hook as disabled")
    )]
    #[tokio::test]
    async fn a_conversation_starts_only_with_every_sent_hook_row_listed_and_trusted(
        #[case] hooks: Vec<Value>,
        #[case] refusal: Option<&str>,
    ) {
        let (connection, mut script, _frames) = scripted_connection();
        let answering = async {
            let request = script.next_sent().await;
            assert_eq!(request["method"], "hooks/list");
            assert_eq!(request["params"]["threadId"], THREAD_ID);
            script.answer(
                &request,
                &json!({ "data": [{
                    "cwd": "/work/app",
                    "hooks": hooks,
                    "warnings": ["a hook file is unreadable"],
                    "errors": [{ "path": "/work/app/.codex/hooks.json", "message": "bad matcher" }],
                }]}),
            );
        };
        let (confirmed, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            let rows = codex_daemon_hook_rows();
            let reported: HooksListReply = serde_json::from_value(json!({
                "data": [{"hooks": listed_daemon_hook_rows().collect::<Vec<_>>()}],
            }))
            .expect("the service lists the requested hooks");
            let identities = read_identities(&reported, SESSION_FLAGS_HOOK_SOURCE, &rows)
                .expect("the provider's identities");
            let prepared = ThreadHooks {
                expected: Arc::new(HookRows { rows, identities }),
                personal: PersonalHooks::default(),
                inherited: false,
                verify_empty: false,
                has_daemon: true,
            };
            let thread = serde_json::value::to_raw_value(&json!({"cwd": "/work/app"}))
                .expect("a thread reply");
            tokio::join!(prepared.confirm(&connection, THREAD_ID, &thread), answering)
        })
        .await
        .expect("the check settles");
        match (confirmed, refusal) {
            (Ok(()), None) => {}
            (Err(CodexError::Transport { detail, .. }), Some(refusal)) => {
                assert!(detail.contains(refusal), "{detail}");
                assert!(detail.contains("a problem with a hook matcher"), "{detail}");
            }
            (confirmed, refusal) => panic!("checked {confirmed:?}, expected {refusal:?}"),
        }
    }
}
