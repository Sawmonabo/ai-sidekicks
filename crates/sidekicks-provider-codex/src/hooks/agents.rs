//! Saved hooks for one conversation. The native rows and the handlers behind their gate are
//! prepared together before Codex sees the config, including on a replacement conversation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::port::agent_hook::{AgentHookRequest, matching_handlers};
use sidekicks_provider::port::hook_tool_server::HookToolAnswer;
use sidekicks_provider::tool_server_name::{
    DAEMON_HOOKS_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAMES,
};
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::service::command_line::{CODEX_HOOK_TIMEOUT, compose_agent_hook_command};
use crate::service::hook_listing::{CodexHookListTarget, list_hooks};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::hook_rows::CodexHookRow;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;

/// The gate only saved hook rows invoke. It stays off all model tool surfaces.
pub(super) const AGENT_HOOK_TOOL: &str = "agent_hook";

/// A new binding for each conversation, so rolling back a fork keeps the previous handlers.
pub(crate) type AgentHookBinding = Arc<OnceLock<Arc<CodexAgentHooks>>>;

/// The rows for the native provider and the definitions the daemon runs for it.
pub(crate) struct CodexAgentHooks {
    /// The conversation's native hook entries for the next settings update.
    pub(crate) rows: Vec<CodexHookRow>,
    session_id: SessionId,
    lead_thread: OnceLock<String>,
    account: ProviderAccountId,
    model: String,
    working_folder: PathBuf,
    command_environment: Arc<[(String, String)]>,
    lead: Option<AgentHooks>,
    helpers: BTreeMap<String, AgentHooks>,
    native_kinds: BTreeSet<String>,
}

fn kind(handler: &JsonRecord) -> &str {
    handler
        .as_map()
        .get("type")
        .and_then(|value| value.0.as_str())
        .unwrap_or_default()
}

fn direct_event(event: &str) -> bool {
    matches!(event, "Notification" | "ElicitationResult")
}

/// Builds a fresh set of trusted rows. The command file lives beside the private role files.
pub(crate) async fn prepare(
    settings: &mut CodexThreadSettings,
    service: &CodexService,
    session_id: SessionId,
    account: &ProviderAccountId,
    servers: Option<&CodexDaemonToolServers>,
) -> Result<(), CodexError> {
    settings.agent_hooks = None;
    let lead = settings
        .agent_settings
        .as_ref()
        .and_then(|agent| agent.hooks.clone());
    let helpers: BTreeMap<_, _> = settings
        .subagent_policy
        .iter()
        .flat_map(sidekicks_provider::driver::session_control::SubagentPolicy::definitions)
        .filter_map(|helper| Some((helper.name.clone(), helper.hooks.clone()?)))
        .collect();
    if lead.is_none() && helpers.is_empty() {
        return Ok(());
    }
    let mut hooks = CodexAgentHooks {
        rows: Vec::new(),
        session_id,
        lead_thread: OnceLock::new(),
        account: account.clone(),
        model: settings.model.clone(),
        working_folder: settings.working_directory.clone(),
        command_environment: Arc::clone(&settings.command_environment),
        lead,
        helpers,
        native_kinds: BTreeSet::from(["command".to_owned(), "mcp_tool".to_owned()]),
    };
    hooks.load_native_rows(service).await?;
    hooks.load_helper_rows(settings, service).await?;
    let hooks = Arc::new(hooks);
    if let Some(servers) = servers {
        servers
            .callback_tools
            .agent_hooks
            .set(Arc::clone(&hooks))
            .map_err(|_existing_binding| CodexError::Transport {
                detail: "A hook route already belongs to another conversation.".to_owned(),
                cause: None,
            })?;
    }
    settings.agent_hooks = Some(hooks);
    Ok(())
}

impl CodexAgentHooks {
    /// A helper inherits the lead's hook configuration. Only its own gate should match it.
    pub(crate) fn bind_lead(&self, thread_id: &str) {
        self.lead_thread.get_or_init(|| thread_id.to_owned());
    }

    async fn load_native_rows(&mut self, service: &CodexService) -> Result<(), CodexError> {
        let Some(lead) = &self.lead else {
            return Ok(());
        };
        let needs_listing = lead
            .as_map()
            .values()
            .flatten()
            .flat_map(|group| group.hooks.as_slice())
            .any(|handler| !self.native_kinds.contains(kind(handler)));
        if needs_listing {
            let connection = service.connection()?;
            let folder = self.working_folder.to_string_lossy();
            let listing = list_hooks(&connection, CodexHookListTarget::Folder(&folder)).await?;
            for handler in listing
                .data
                .iter()
                .flat_map(super::super::service::hook_listing::HooksListEntry::listed_hooks)
                .filter_map(|row| row.handler_type)
            {
                self.native_kinds.insert(handler);
            }
        }
        for (event, groups) in lead.as_map() {
            let event = event.as_str();
            if direct_event(event) {
                continue;
            }
            let mut needs_gate = false;
            for group in groups {
                for handler in group.hooks.as_slice() {
                    if self.is_native(event, kind(handler)) {
                        if kind(handler) == "mcp_tool"
                            && handler
                                .as_map()
                                .get("server")
                                .and_then(|value| value.0.as_str())
                                .is_some_and(|name| DAEMON_TOOL_SERVER_NAMES.contains(&name))
                        {
                            continue;
                        }
                        self.rows.push(CodexHookRow {
                            event: event.to_owned(),
                            matcher: group.matcher.clone(),
                            handler: handler
                                .as_map()
                                .iter()
                                .map(|(key, v)| (key.clone(), v.0.clone()))
                                .collect(),
                        });
                    } else if event != "SessionEnd" {
                        needs_gate = true;
                    }
                }
            }
            if needs_gate {
                self.rows.push(gate_row(event, false));
            }
        }
        Ok(())
    }

    fn is_native(&self, event: &str, kind: &str) -> bool {
        !direct_event(event)
            && self.native_kinds.contains(kind)
            && (event != "SessionEnd" || kind == "command")
    }

    async fn load_helper_rows(
        &mut self,
        settings: &CodexThreadSettings,
        service: &CodexService,
    ) -> Result<(), CodexError> {
        let mut commands = Map::new();
        let mut command_events = BTreeSet::new();
        let mut gated_events = BTreeSet::new();
        for (name, hooks) in &self.helpers {
            let mut events = Map::new();
            for (event, groups) in hooks.as_map() {
                let event = event.as_str();
                // Codex's Interrupt input has no agent_type. The targeted hold or stop fires it.
                if direct_event(event) || matches!(event, "Interrupt" | "SessionEnd") {
                    continue;
                }
                // A helper's own session begins and its response ends on Codex's child events.
                let event = match event {
                    "SessionStart" => "SubagentStart",
                    "Stop" => "SubagentStop",
                    event => event,
                };
                let mut matches = Vec::new();
                for group in groups {
                    let mut handlers = Vec::new();
                    for handler in group.hooks.as_slice() {
                        if kind(handler) == "command" {
                            handlers.push(handler);
                        } else {
                            gated_events.insert(event);
                        }
                    }
                    if !handlers.is_empty() {
                        let mut saved = json!({"hooks":handlers});
                        if let Some(matcher) = &group.matcher {
                            saved["matcher"] = Value::from(matcher.as_str());
                        }
                        matches.push(saved);
                    }
                }
                if !matches.is_empty() {
                    command_events.insert(event);
                    events
                        .entry(event)
                        .or_insert_with(|| Value::Array(Vec::new()))
                        .as_array_mut()
                        .expect("a hook event holds handler groups")
                        .extend(matches);
                }
            }
            if !events.is_empty() {
                commands.insert(name.clone(), Value::Object(events));
            }
        }
        self.rows
            .extend(gated_events.into_iter().map(|event| gate_row(event, true)));
        if commands.is_empty() {
            return Ok(());
        }
        let role = settings
            .helper_roles
            .first()
            .expect("a saved helper has a private role file");
        let bytes = serde_json::to_vec(&commands).expect("saved hook handlers serialize");
        let command_path = role
            .save_commands(bytes)
            .await
            .map_err(CodexError::Driver)?;
        for event in command_events {
            let command = compose_agent_hook_command(&command_path, event, service)
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
            self.rows.push(CodexHookRow {
                event: event.to_owned(),
                matcher: None,
                handler: Map::from_iter([
                    ("type".to_owned(), Value::from("command")),
                    ("command".to_owned(), Value::from(command)),
                ]),
            });
        }
        Ok(())
    }

    /// Answers the saved-hook tool with the original decision object, including any denial.
    pub(super) async fn answer(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        thread_id: &str,
        mut input: Map<String, Value>,
        token: &CancellationToken,
    ) -> HookToolAnswer {
        let Some(event) = input
            .get("hook_event_name")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            return HookToolAnswer::NoSuchTool;
        };
        let is_helper = input.remove("for_helper").as_ref().and_then(Value::as_bool) == Some(true);
        let helper = if is_helper {
            let Some(role) = input.get("agent_type").and_then(Value::as_str) else {
                return HookToolAnswer::NoSuchTool;
            };
            Some(role.to_owned())
        } else {
            // A helper's own context can fill the lead template as well. Its events about
            // starting and finishing are the two events the lead subscribes to explicitly.
            if !matches!(event.as_str(), "SubagentStart" | "SubagentStop")
                && self.lead_thread.get().is_some_and(|lead| lead != thread_id)
            {
                return HookToolAnswer::Answered(String::new());
            }
            None
        };
        // Dropping the tool request cancels its token. The owned job can still retire any
        // command or model request the hook started.
        let tasks = service.dependencies().tasks.clone();
        let service = Arc::clone(service);
        let hooks = Arc::clone(self);
        let cancel = token.clone();
        let result = tasks
            .spawn(async move {
                hooks
                    .fire(&service, helper.as_deref(), &event, input, cancel)
                    .await
            })
            .await;
        if token.is_cancelled() {
            return HookToolAnswer::Canceled;
        }
        let reason = match result {
            Ok(Ok(Value::Null)) => return HookToolAnswer::Answered(String::new()),
            Ok(Ok(answer)) => return HookToolAnswer::Answered(answer.to_string()),
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        tracing::warn!(%reason,"a saved hook failed");
        HookToolAnswer::Answered(json!({"decision":"block","reason":reason}).to_string())
    }

    async fn fire(
        &self,
        service: &CodexService,
        helper: Option<&str>,
        event: &str,
        mut input: Map<String, Value>,
        cancel: CancellationToken,
    ) -> Result<Value, DriverError> {
        let hooks = match helper {
            Some(name) => self.helpers.get(name),
            None => self.lead.as_ref(),
        };
        let Some(hooks) = hooks else {
            return Ok(Value::Null);
        };
        let mut handlers = matching_handlers(hooks, event, &input)?;
        if helper.is_some() {
            let own_event = match event {
                "SubagentStart" => Some("SessionStart"),
                "SubagentStop" => Some("Stop"),
                _ => None,
            };
            if let Some(own_event) = own_event {
                handlers.extend(matching_handlers(hooks, own_event, &input)?);
            }
        }
        handlers.retain(|handler| {
            if helper.is_some() {
                direct_event(event)
                    || matches!(event, "Interrupt" | "SessionEnd")
                    || kind(handler) != "command"
            } else {
                !self.is_native(event, kind(handler))
            }
        });
        if handlers.is_empty() {
            return Ok(Value::Null);
        }
        // A session can have two conversations on different servers during a fork. The
        // session-only dispatcher cannot select this conversation's credential or grants.
        if handlers.iter().any(|handler| kind(handler) == "mcp_tool") {
            return Err(DriverError::Internal(
                "Codex cannot verify which conversation would receive this tool hook.".into(),
            ));
        }
        input.insert("hook_event_name".to_owned(), Value::from(event));
        let runner = service
            .dependencies()
            .agent_hooks
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        runner
            .fire(AgentHookRequest {
                session_id: self.session_id,
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: service
                    .provider_account_id()
                    .unwrap_or_else(|| self.account.clone()),
                model: input
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or(&self.model)
                    .to_owned(),
                working_folder: self.working_folder.clone(),
                command_environment: Arc::clone(&self.command_environment),
                handlers,
                input,
                cancel,
            })
            .await
    }
}

fn gate_row(event: &str, helper: bool) -> CodexHookRow {
    let mut members = vec![
        "hook_event_name",
        "session_id",
        "cwd",
        "model",
        "transcript_path",
    ];
    if event != "SessionStart" {
        members.push("turn_id");
    }
    if matches!(event, "PreCompact" | "PostCompact") {
        members.push("trigger");
    } else {
        members.push("permission_mode");
    }
    match event {
        "PreToolUse" | "PostToolUse" | "PermissionRequest" => {
            members.extend(["tool_name", "tool_input"]);
            if event != "PermissionRequest" {
                members.push("tool_use_id");
            }
            if event == "PostToolUse" {
                members.push("tool_response");
            }
        }
        "UserPromptSubmit" => members.push("prompt"),
        "SessionStart" => members.push("source"),
        "Stop" | "SubagentStop" => {
            members.extend(["stop_hook_active", "last_assistant_message"]);
            if event == "SubagentStop" {
                members.push("agent_transcript_path");
            }
        }
        _ => {}
    }
    if helper || matches!(event, "SubagentStart" | "SubagentStop") {
        members.extend(["agent_type", "agent_id"]);
    }
    let mut input: Map<String, Value> = members
        .into_iter()
        .map(|member| (member.to_owned(), Value::from(format!("${{{member}}}"))))
        .collect();
    if helper {
        input.insert("for_helper".to_owned(), Value::Bool(true));
    }
    CodexHookRow {
        event: event.to_owned(),
        matcher: None,
        handler: Map::from_iter([
            ("type".to_owned(), Value::from("mcp_tool")),
            (
                "server".to_owned(),
                Value::from(DAEMON_HOOKS_TOOL_SERVER_NAME),
            ),
            ("tool".to_owned(), Value::from(AGENT_HOOK_TOOL)),
            (
                "timeout".to_owned(),
                Value::from(CODEX_HOOK_TIMEOUT.as_secs()),
            ),
            ("input".to_owned(), Value::Object(input)),
        ]),
    }
}

/// Captured while a helper still has a route, so its interrupt cannot fall through to the lead.
#[derive(Clone)]
pub(crate) struct AgentHookTarget {
    hooks: Arc<CodexAgentHooks>,
    service: Arc<CodexService>,
    conversation: String,
    helper: Option<(String, String)>,
    model: String,
}

impl AgentHookTarget {
    /// Selects only an agent that actually owns saved hooks.
    pub(crate) fn on(
        record: &crate::session::state::CodexSessionRecord,
        thread_id: Option<&str>,
    ) -> Option<Self> {
        let hooks = record.thread_settings.agent_hooks.as_ref()?;
        let helper = if let Some(thread) = thread_id.filter(|thread| *thread != record.thread_id) {
            let child = record
                .delivery
                .child_run_by_thread_id
                .get(thread)
                .or_else(|| record.delivery.resting_helper_by_thread_id.get(thread))?;
            let role = child.role.as_ref()?;
            hooks.helpers.get(role)?;
            Some((role.clone(), thread.to_owned()))
        } else {
            hooks.lead.as_ref()?;
            None
        };
        let model = record
            .thread_settings
            .helper_definition(helper.as_ref().map(|(role, _)| role.as_str()))
            .and_then(|definition| definition.model.as_ref())
            .map_or_else(
                || record.thread_settings.model.clone(),
                |model| model.as_str().to_owned(),
            );
        Some(Self {
            model,
            hooks: Arc::clone(hooks),
            service: Arc::clone(&record.service),
            conversation: record.thread_id.clone(),
            helper,
        })
    }

    /// Codex sends `SessionEnd` only on the root conversation. Each retained helper's handlers
    /// run here when its own conversation ends with that root.
    pub(crate) fn closing(record: &crate::session::state::CodexSessionRecord) -> Vec<Self> {
        if record.thread_settings.agent_hooks.is_none() {
            return Vec::new();
        }
        let threads = record
            .delivery
            .child_run_by_thread_id
            .keys()
            .chain(record.delivery.resting_helper_by_thread_id.keys())
            .collect::<BTreeSet<_>>();
        threads
            .into_iter()
            .filter_map(|thread| Self::on(record, Some(thread)))
            .chain(Self::on(record, None))
            .collect()
    }

    /// Fires the notification for an agent whose turn returned control to its caller.
    pub(crate) fn notify_idle(self) {
        self.notify(
            "Notification",
            json!({"notification_type":"idle_prompt","message":"Waiting for input."}),
        );
    }

    /// Sends a lifecycle event on the service's task tracker, leaving frame intake unblocked.
    pub(crate) fn notify(self, event: &'static str, input: Value) {
        let hooks = match &self.helper {
            Some((role, _)) => self.hooks.helpers.get(role),
            None => self.hooks.lead.as_ref(),
        };
        if hooks.is_some_and(|hooks| hooks.as_map().keys().any(|name| name.as_str() == event)) {
            self.service
                .dependencies()
                .tasks
                .clone()
                .spawn(self.send(event, input));
        }
    }

    /// Runs the event to completion before a conversation or its account is let go.
    pub(crate) async fn send(self, event: &'static str, input: Value) {
        let Value::Object(mut input) = input else {
            return;
        };
        input.insert("session_id".to_owned(), Value::from(self.conversation));
        input.insert(
            "cwd".to_owned(),
            Value::from(self.hooks.working_folder.to_string_lossy().as_ref()),
        );
        input.insert("model".to_owned(), Value::from(self.model));
        let role = self.helper.as_ref().map(|(role, thread)| {
            input.insert("agent_type".to_owned(), Value::from(role.as_str()));
            input.insert("agent_id".to_owned(), Value::from(thread.as_str()));
            role.as_str()
        });
        if let Err(error) = self
            .hooks
            .fire(&self.service, role, event, input, CancellationToken::new())
            .await
        {
            tracing::warn!(%error, %event, "a saved lifecycle hook failed");
        }
    }
}
