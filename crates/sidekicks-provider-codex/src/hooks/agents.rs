//! Saved hooks for one conversation. The native rows and the handlers behind their gate are
//! prepared together before Codex sees the config, including on a replacement conversation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::AgentHooks;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::status::McpBindingLifetime;
use sidekicks_provider::driver::mcp_server::status::McpServerStatusSink as _;
use sidekicks_provider::port::agent_hook::{
    AgentCommandScope, AgentHookRequest, AgentHookTools, matching_handlers,
};
use sidekicks_provider::port::hook_tool_server::HookToolAnswer;
use sidekicks_provider::tool_server_name::{
    DAEMON_HOOKS_TOOL_SERVER_NAME, DAEMON_TOOL_SERVER_NAMES,
};
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use super::command::{helper_command, helper_commands, lead_commands, shared_event};
use crate::DESCRIPTOR;
use crate::run::routes::CodexRunRoutes;
use crate::service::command_line::{CODEX_HOOK_TIMEOUT, compose_agent_hook_command};
use crate::service::hook_listing::{CodexHookListTarget, list_hooks};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::helper_roles::save_commands;
use crate::thread::settings::CodexThreadSettings;
use crate::thread::settings::hook_rows::CodexHookRow;
use crate::thread::settings::tool_servers::{CodexDaemonToolServers, ExternalServers};

/// The gate only saved hook rows invoke. It stays off all model tool surfaces.
pub(super) const AGENT_HOOK_TOOL: &str = "agent_hook";

/// A new binding for each conversation, so rolling back a fork keeps the previous handlers.
pub(crate) type AgentHookBinding = Arc<OnceLock<Arc<CodexAgentHooks>>>;

/// The rows for the native provider and the definitions the daemon runs for it.
pub(crate) struct CodexAgentHooks {
    /// The conversation's native hook entries for the next settings update.
    pub(crate) rows: Vec<CodexHookRow>,
    session_id: SessionId,
    lead_thread: Mutex<Option<String>>,
    account: ProviderAccountId,
    working_folder: PathBuf,
    command_environment: Arc<[(String, String)]>,
    lead: Option<AgentHooks>,
    helpers: BTreeMap<String, SavedHelper>,
    external: Weak<ExternalServers>,
    proxy: Weak<crate::mcp::proxy::CodexProxy>,
    native_kinds: BTreeSet<String>,
}

struct SavedHelper {
    hooks: AgentHooks,
    tools: Option<Vec<String>>,
}

#[derive(Clone)]
struct HookOwner {
    conversation: String,
    helper_admission: Option<McpBindingLifetime>,
    run_id: Option<RunId>,
    binding_id: Option<RuntimeBindingId>,
}

impl HookOwner {
    // A lead can have multiple turns. A helper's admission pins both identities.
    fn attribute(&mut self, run: RunId, binding: RuntimeBindingId) -> bool {
        if self.helper_admission.is_some() {
            return self.run_id == Some(run) && self.binding_id.as_ref() == Some(&binding);
        }
        self.run_id = Some(run);
        self.binding_id = Some(binding);
        true
    }
}

fn kind(handler: &JsonRecord) -> &str {
    handler
        .as_map()
        .get("type")
        .and_then(|value| value.0.as_str())
        .unwrap_or_default()
}

fn invalid_command() -> CodexError {
    CodexError::Driver(
        DomainError::new(
            "Check this Sidekick’s saved hook. Enter a command with at most one Windows \
             override and use text for each argument. Only synchronous hooks can block \
             when a command fails.",
            RefusalCode::SessionChangeRefused,
        )
        .into(),
    )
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
        .filter_map(|helper| {
            let saved = SavedHelper {
                hooks: helper.hooks.clone()?,
                tools: helper.tools.clone(),
            };
            Some((helper.name.clone(), saved))
        })
        .collect();
    if lead.is_none() && helpers.is_empty() {
        return Ok(());
    }
    let mut hooks = CodexAgentHooks {
        rows: Vec::new(),
        session_id,
        lead_thread: Mutex::new(None),
        account: account.clone(),
        working_folder: settings.working_directory.clone(),
        command_environment: Arc::clone(&settings.command_environment),
        lead,
        helpers,
        external: servers
            .map(|opened| Arc::downgrade(&opened.external))
            .unwrap_or_default(),
        proxy: servers
            .map(|opened| Arc::downgrade(&opened.callback_tools.proxy))
            .unwrap_or_default(),
        native_kinds: BTreeSet::from(["command".to_owned(), "mcp_tool".to_owned()]),
    };
    let guards = settings.hook_admission()?.guards();
    hooks.load_native_rows(service, &guards).await?;
    hooks.load_helper_rows(service).await?;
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
    /// Keep the native matcher, deadline, failure policy and argument template on the
    /// provider. The private gate dispatches synchronously, with no background handle.
    pub(crate) fn fronted_gate(&self, index: usize) -> CodexHookRow {
        let mut gate = self.rows[index].clone();
        let mut input = Map::from_iter([
            (
                "hook_event_name".to_owned(),
                Value::from(gate.event.as_str()),
            ),
            ("hook_index".to_owned(), Value::from(index)),
            ("model".to_owned(), Value::from("${model}")),
            ("target_server".to_owned(), gate.handler["server"].clone()),
            ("target_tool".to_owned(), gate.handler["tool"].clone()),
        ]);
        if gate.event != "SessionStart" {
            input.insert("turn_id".to_owned(), Value::from("${turn_id}"));
        }
        if let Some(arguments) = gate.handler.remove("input") {
            input.insert("arguments".to_owned(), arguments);
        }
        gate.handler.insert(
            "server".to_owned(),
            Value::from(DAEMON_HOOKS_TOOL_SERVER_NAME),
        );
        gate.handler
            .insert("tool".to_owned(), Value::from(AGENT_HOOK_TOOL));
        gate.handler
            .insert("input".to_owned(), Value::Object(input));
        gate
    }

    // The provider expands only the arguments. The saved declaration still chooses the
    // destination, and the original grant must remain current at dispatch.
    fn fronted_handler(
        &self,
        event: &str,
        input: &mut Map<String, Value>,
    ) -> Option<(JsonRecord, Option<Map<String, Value>>)> {
        let index = usize::try_from(input.remove("hook_index")?.as_u64()?).ok()?;
        let row = self.rows.get(index)?;
        let server = row.handler.get("server")?;
        if row.event != event
            || row.handler.get("type")? != "mcp_tool"
            || input.get("target_server")? != server
            || input.get("target_tool")? != row.handler.get("tool")?
            || DAEMON_TOOL_SERVER_NAMES.contains(&server.as_str()?)
        {
            return None;
        }
        let arguments = match (row.handler.get("input"), input.remove("arguments")) {
            (Some(Value::Object(_)), Some(Value::Object(expanded))) => Some(expanded),
            (None, None) => None,
            _ => return None,
        };
        let handler = serde_json::from_value(Value::Object(row.handler.clone())).ok()?;
        Some((handler, arguments))
    }

    /// Called only when installing an accepted conversation. A recovery fork keeps the
    /// same route, but only its new lead may continue using it after the swap.
    pub(crate) fn bind_lead(&self, thread_id: &str) {
        *lock(&self.lead_thread) = Some(thread_id.to_owned());
    }

    async fn load_native_rows(
        &mut self,
        service: &CodexService,
        guards: &[&CancellationToken],
    ) -> Result<(), CodexError> {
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
            let listing =
                list_hooks(&connection, CodexHookListTarget::Folder(&folder), guards).await?;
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
                        let mut fields = handler
                            .as_map()
                            .iter()
                            .map(|(key, v)| (key.clone(), v.0.clone()))
                            .collect();
                        if kind(handler) == "command" && shared_event(event) {
                            let bytes =
                                lead_commands(event, &mut fields).ok_or_else(invalid_command)?;
                            let path = save_commands(
                                service,
                                self.session_id,
                                AgentCommandScope::Lead,
                                bytes,
                            )
                            .await
                            .map_err(CodexError::Driver)?;
                            let command = compose_agent_hook_command(&path, event, service)
                                .map_err(|error| {
                                    CodexError::Driver(DriverError::Internal(Box::new(error)))
                                })?;
                            fields.insert("command".to_owned(), Value::from(command));
                        }
                        self.rows.push(CodexHookRow {
                            event: event.to_owned(),
                            matcher: group.matcher.clone(),
                            handler: fields,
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

    async fn load_helper_rows(&mut self, service: &CodexService) -> Result<(), CodexError> {
        let windows =
            service.dependencies().guest.is_none() && PathRules::NATIVE == PathRules::Windows;
        let mut commands = Map::new();
        let mut command_events = BTreeMap::new();
        let mut gated_events = BTreeSet::new();
        for (name, helper) in &self.helpers {
            let mut events = Map::new();
            for (event, groups) in helper.hooks.as_map() {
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
                            let members = handler
                                .as_map()
                                .iter()
                                .map(|(key, value)| (key.clone(), value.0.clone()))
                                .collect();
                            let command =
                                helper_command(members, windows).ok_or_else(invalid_command)?;
                            let asynchronous = command
                                .get("async")
                                .and_then(Value::as_bool)
                                .unwrap_or_default();
                            if command_events
                                .insert(event, asynchronous)
                                .is_some_and(|previous| previous != asynchronous)
                            {
                                return Err(CodexError::Driver(
                                    DomainError::new(
                                        format!(
                                            "Codex runs helper commands together for {event}. \
                                             Use the same async setting for all of them."
                                        ),
                                        RefusalCode::SessionChangeRefused,
                                    )
                                    .into(),
                                ));
                            }
                            handlers.push(command);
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
        let (bytes, blocking_events) = helper_commands(commands).ok_or_else(invalid_command)?;
        let command_path =
            save_commands(service, self.session_id, AgentCommandScope::Helpers, bytes)
                .await
                .map_err(CodexError::Driver)?;
        for (event, asynchronous) in command_events {
            let command = compose_agent_hook_command(&command_path, event, service)
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?;
            let mut handler = Map::from_iter([
                ("type".to_owned(), Value::from("command")),
                ("command".to_owned(), Value::from(command)),
                // Keep this row alive through the last command's deadline and cleanup.
                (
                    "timeout".to_owned(),
                    Value::from(CODEX_HOOK_TIMEOUT.as_secs()),
                ),
            ]);
            if blocking_events.contains(event) {
                handler.insert("onFailure".to_owned(), Value::from("block"));
            }
            if asynchronous {
                handler.insert("async".to_owned(), Value::Bool(true));
            }
            self.rows.push(CodexHookRow {
                event: event.to_owned(),
                matcher: None,
                handler,
            });
        }
        Ok(())
    }

    /// Answers the saved-hook tool with the original decision object, including any denial.
    pub(super) async fn answer(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        thread_id: &str,
        run_id: Option<RunId>,
        routes: &CodexRunRoutes,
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
        let route = run_id.and_then(|run| routes.helper_route(run));
        let lead = lock(&self.lead_thread).clone();
        let binding_id = if let Some(route) = &route {
            if !route
                .admission
                .as_ref()
                .is_some_and(McpBindingLifetime::is_current)
                || route.thread_id != thread_id
                || route.session_id != self.session_id
            {
                return HookToolAnswer::NoSuchTool;
            }
            Some(route.binding_id.clone())
        } else if let Some(run) = run_id {
            let Some(binding) = routes.binding_for(run) else {
                return HookToolAnswer::NoSuchTool;
            };
            if binding.session_id != self.session_id || lead.as_deref() != Some(thread_id) {
                return HookToolAnswer::NoSuchTool;
            }
            Some(binding.binding_id)
        } else {
            // Only the lead's own start can precede the thread and turn registrations.
            if event != "SessionStart"
                || is_helper
                || lead.as_deref().is_some_and(|id| id != thread_id)
                || input.contains_key("agent_type")
                || input.contains_key("agent_id")
            {
                return HookToolAnswer::NoSuchTool;
            }
            self.proxy.upgrade().and_then(|proxy| proxy.binding_id())
        };
        let owner = HookOwner {
            conversation: lead.unwrap_or_else(|| thread_id.to_owned()),
            helper_admission: route.as_ref().and_then(|route| route.admission.clone()),
            run_id,
            binding_id,
        };
        let helper = if is_helper {
            // The same row runs on the lead. Only a registered helper selects a definition.
            let Some(role) = route.and_then(|route| route.role) else {
                return HookToolAnswer::Answered(String::new());
            };
            input.insert("agent_type".to_owned(), Value::from(role.as_str()));
            input.insert("agent_id".to_owned(), Value::from(thread_id));
            Some(role)
        } else {
            // A helper's own context can fill the lead template as well. Its events about
            // starting and finishing are the two events the lead subscribes to explicitly.
            if route.is_some() && !matches!(event.as_str(), "SubagentStart" | "SubagentStop") {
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
        let blocking_event = event.clone();
        let result = tasks
            .spawn(async move {
                hooks
                    .fire(&service, owner, helper.as_deref(), &event, input, cancel)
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
        HookToolAnswer::Answered(
            sidekicks_provider::port::agent_hook::block(&blocking_event, &reason).to_string(),
        )
    }

    async fn fire(
        self: &Arc<Self>,
        service: &CodexService,
        owner: HookOwner,
        helper: Option<&str>,
        event: &str,
        mut input: Map<String, Value>,
        cancel: CancellationToken,
    ) -> Result<Value, DriverError> {
        let hooks = match helper {
            Some(name) => self.helpers.get(name).map(|helper| &helper.hooks),
            None => self.lead.as_ref(),
        };
        let Some(hooks) = hooks else {
            return Ok(Value::Null);
        };
        let (mut handlers, expanded_arguments) = if input.contains_key("hook_index") {
            let Some((handler, arguments)) = self
                .fronted_handler(event, &mut input)
                .filter(|_| helper.is_none())
            else {
                return Err(DriverError::Internal(
                    "The tool hook does not match this conversation.".into(),
                ));
            };
            (vec![handler], arguments)
        } else {
            let mut matching = matching_handlers(hooks, event, &input)?;
            matching.retain(|handler| {
                if helper.is_some() {
                    direct_event(event)
                        || matches!(event, "Interrupt" | "SessionEnd")
                        || kind(handler) != "command"
                } else {
                    !self.is_native(event, kind(handler))
                }
            });
            (matching, None)
        };
        if helper.is_some() {
            let own_event = match event {
                "SubagentStart" => Some("SessionStart"),
                "SubagentStop" => Some("Stop"),
                _ => None,
            };
            if let Some(own_event) = own_event {
                handlers.extend(
                    matching_handlers(hooks, own_event, &input)?
                        .into_iter()
                        .filter(|handler| kind(handler) != "command"),
                );
            }
        }
        if handlers.is_empty() {
            return Ok(Value::Null);
        }
        let allowed = helper.and_then(|name| self.helpers.get(name)?.tools.as_deref());
        let tools = AgentHookTools::capture(&handlers, |name, _| match allowed {
            Some(names) if !names.iter().any(|tool| tool == name) => None,
            Some(_) if !self.proxy.upgrade()?.is_server_name(name) => None,
            _ => self.external.upgrade()?.connection(name),
        });
        input.insert("hook_event_name".to_owned(), Value::from(event));
        let runner = service
            .dependencies()
            .agent_hooks
            .require_port()
            .map_err(|error| DriverError::Internal(Box::new(error)))?;
        // A recovery fork can keep the handlers, but a pending job belongs to the original root.
        let hooks = Arc::downgrade(self);
        let conversation = owner.conversation;
        let admission = owner.helper_admission;
        let request = AgentHookRequest {
            session_id: self.session_id,
            run_id: owner.run_id,
            binding_id: owner.binding_id,
            tools,
            expanded_arguments,
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: self.account.clone(),
            is_current: Arc::new(move |account| {
                if admission
                    .as_ref()
                    .is_some_and(|helper| !helper.is_current())
                {
                    return false;
                }
                let Some(hooks) = hooks.upgrade() else {
                    return false;
                };
                let current = lock(&hooks.lead_thread);
                if current.as_ref().is_some_and(|root| root != &conversation) {
                    return false;
                }
                drop(current);
                hooks.external.upgrade().is_some()
                    && hooks.proxy.upgrade().is_some_and(|proxy| {
                        proxy.origin().is_some_and(|(owner, _)| owner == account) && proxy.is_live()
                    })
            }),
            model: input
                .get("model")
                .and_then(Value::as_str)
                .ok_or_else(|| DriverError::Internal("The hook has no model.".into()))?
                .to_owned(),
            working_folder: self.working_folder.clone(),
            command_environment: Arc::clone(&self.command_environment),
            handlers,
            input,
            cancel,
        };
        runner.fire(request).await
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
    match event {
        "PreCompact" | "PostCompact" => members.push("trigger"),
        "PreModelRequest" | "PostModelRequest" => {
            members.extend(["kind", "request_id", "attempt_number", "thread_id"]);
            if event == "PostModelRequest" {
                members.extend(["status", "error", "token_usage", "response_id"]);
            }
        }
        _ => members.push("permission_mode"),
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
    if !helper && matches!(event, "SubagentStart" | "SubagentStop") {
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
    owner: HookOwner,
    helper: Option<(String, String)>,
    model: String,
}

impl AgentHookTarget {
    /// Selects only an agent that actually owns saved hooks.
    pub(crate) fn on(
        record: &crate::session::state::CodexSessionRecord,
        thread_id: Option<&str>,
    ) -> Option<Self> {
        if record.needs_hook_fork {
            return None;
        }
        let hooks = record.thread_settings.agent_hooks.as_ref()?;
        let mut owner = HookOwner {
            conversation: record.thread_id.clone(),
            helper_admission: None,
            run_id: record.sole_active_run(),
            binding_id: record.binding_id.clone(),
        };
        let helper = if let Some(thread) = thread_id.filter(|thread| *thread != record.thread_id) {
            // A restored role alone cannot authorize a saved handler on a new listener.
            record.mcp_proxy_for_thread(Some(thread))?;
            let child = record
                .delivery
                .child_run_by_thread_id
                .get(thread)
                .or_else(|| record.delivery.resting_helper_by_thread_id.get(thread))?;
            let role = child.role.as_ref()?;
            hooks.helpers.get(role)?;
            let admission = child.admission.as_ref()?;
            owner.run_id = Some(admission.run_id);
            owner.helper_admission = Some(admission.lifetime());
            owner.binding_id = Some(child.binding_id.clone());
            Some((role.clone(), thread.to_owned()))
        } else {
            hooks.lead.as_ref()?;
            None
        };
        let model = helper
            .as_ref()
            .and_then(|(role, thread)| {
                record
                    .delivery
                    .helper_models
                    .get(thread)
                    .cloned()
                    .or_else(|| {
                        let definition = record.thread_settings.helper_definition(Some(role))?;
                        Some(definition.model.as_ref()?.as_str().to_owned())
                    })
            })
            .unwrap_or_else(|| record.thread_settings.model.clone());
        Some(Self {
            model,
            hooks: Arc::clone(hooks),
            service: Arc::clone(&record.service),
            owner,
            helper,
        })
    }

    /// Pin every hook for an accepted ask to its attributed run, even when multiple
    /// lead runs are live or the answer arrives after a turn change.
    pub(crate) fn for_ask(
        record: &crate::session::state::CodexSessionRecord,
        thread_id: Option<&str>,
        owner: &crate::server_requests::CodexAskOwner,
    ) -> Option<Self> {
        let mut target = Self::on(record, thread_id)?;
        target
            .owner
            .attribute(owner.run_id, owner.binding_id.clone())
            .then_some(target)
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
    pub(crate) fn notify_idle(mut self, ended: RunId, binding: RuntimeBindingId) {
        if !self.owner.attribute(ended, binding) {
            return;
        }
        self.notify(
            "Notification",
            json!({"notification_type":"idle_prompt","message":"Waiting for input."}),
        );
    }

    /// Sends a lifecycle event on the service's task tracker, leaving frame intake unblocked.
    pub(crate) fn notify(self, event: &'static str, input: Value) {
        let hooks = match &self.helper {
            Some((role, _)) => self.hooks.helpers.get(role).map(|helper| &helper.hooks),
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
        input.insert(
            "session_id".to_owned(),
            Value::from(self.owner.conversation.as_str()),
        );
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
            .fire(
                &self.service,
                self.owner,
                role,
                event,
                input,
                CancellationToken::new(),
            )
            .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                %event,
                "a saved lifecycle hook failed"
            );
        }
    }
}
