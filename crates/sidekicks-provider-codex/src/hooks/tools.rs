//! How a call on a spawn's `sidekicks_hooks` entry is answered, the first matching row deciding: a
//! call naming a conversation its service records as another session's is refused as unreadable,
//! one naming a conversation no session holds yet waits for its registration, and any other goes
//! to the dispatch point, whose first answerer refuses a model's own call to one of the entry's
//! tools, since those tools run only as hooks.

use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::port::hook_tool_server::{
    HookTool, HookToolAnswer, HookToolCall, HookToolServer,
};
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;
use tokio_util::sync::CancellationToken;

use crate::hooks::server::{
    CODEX_HOOK_TOOLS, CodexHook, CodexHookAnswer, CodexHookAnswerer, CodexHookCall,
    CodexHookDispatch, CodexHookEvent, CodexHookInput, CodexHookOwner,
    HOOK_INPUT_UNREADABLE_REASON, checked_input, failure_answer, read_hook_thread_id,
};
use crate::run::routes::{CodexHookRun, CodexRunRoutes};
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexRequestAttempt;
use crate::session::errors::CodexError;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

/// The name Codex's pre-tool hook gives a model's call to one of the hooks entry's tools, less the
/// tool: `mcp__sidekicks_hooks__`.
static HOOK_TOOL_CALL_PREFIX: LazyLock<String> =
    LazyLock::new(|| compose_tool_server_tool_name(DAEMON_HOOKS_TOOL_SERVER_NAME, ""));

/// The dispatch point every hooks entry one driver's spawns open answers its calls through.
pub(crate) struct CodexHookTools {
    dispatch: CodexHookDispatch,
    /// The same conversation owns pre-tool admission and the executor's command window.
    pub(crate) routes: Arc<CodexRunRoutes>,
}

/// One spawn's hooks entry, answering for the conversations of its session alone.
struct CodexSessionHookTools {
    proxy: Arc<crate::mcp::proxy::CodexProxy>,
    agent_hooks: super::agents::AgentHookBinding,
    session_id: SessionId,
    /// The service the spawn's conversation is loaded on.
    service: Arc<CodexService>,
    tools: Arc<CodexHookTools>,
}

// A command has an authenticated primary. An MCP entry belongs to one session.
enum HookSource<'a> {
    Command(&'a Arc<CodexAppServerConnection>),
    Session(SessionId),
}

/// Refuses a model's own call to one of the hooks entry's tools, which Codex reports as the
/// pre-tool hook firing for `mcp__sidekicks_hooks__<tool>`; any other call is left to the next
/// answerer. Never fails.
pub(crate) struct CodexHookOnlyTools;

impl CodexHookTools {
    /// Answers through a dispatch point asking `answerers` in order.
    pub(crate) fn new(
        answerers: Vec<Arc<dyn CodexHookAnswerer>>,
        routes: Arc<CodexRunRoutes>,
    ) -> Self {
        Self {
            routes,
            dispatch: CodexHookDispatch::new(answerers),
        }
    }

    /// Answers one call of the daemon's `hook provider` mode with the text the hook prints, empty
    /// for no decision. The command's `event` and `input` describe the event
    /// Codex wrote on the hook's standard input, whose conversation is the helper's `agent_id`,
    /// else the lead's `session_id`. Its owner is read as a spawn's entry reads it, from the
    /// verified `service`. A released conversation is refused as unreadable before a tool and
    /// passes after one. An event the daemon answers no hook of, and a call whose `token` is
    /// canceled first, print nothing.
    pub(crate) async fn answer_command(
        &self,
        service: &Arc<CodexService>,
        connection: &Arc<CodexAppServerConnection>,
        copy: Option<&crate::service::threads::CopyHook>,
        event: CodexHookEvent,
        input: Map<String, Value>,
        token: &CancellationToken,
    ) -> String {
        let unavailable =
            || failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned()).to_hook_output(event);
        let Some(root) = input.get("session_id").and_then(Value::as_str) else {
            return unavailable();
        };
        let thread_id = match input.get("agent_id") {
            Some(Value::String(id)) if !id.trim().is_empty() && id != root => id.as_str(),
            Some(_) => return unavailable(),
            None => root,
        };
        if root.trim().is_empty()
            || input.get("hook_event_name").and_then(Value::as_str) != Some(event.config_name())
        {
            return unavailable();
        }
        if service
            .owns_terminal_hook(connection, thread_id, root)
            .await
        {
            let Some(tool) = input.get("tool_name").and_then(Value::as_str) else {
                return unavailable();
            };
            return hook_only_denial(event, Some(tool))
                .map(|reason| CodexHookAnswer::Deny { reason })
                .map_or_else(String::new, |answer| answer.to_hook_output(event));
        }
        let turn = admission_turn(event, &input);
        let thread_id = thread_id.to_owned();
        let (owner, agent, run) = match self
            .read_call_owner(
                service,
                HookSource::Command(connection),
                &thread_id,
                turn,
                token,
            )
            .await
        {
            CodexCallOwner::Registered { owner, agent, run } => (owner, agent, run),
            CodexCallOwner::Released => return unavailable(),
            CodexCallOwner::Canceled => return String::new(),
        };
        if owner.is_side_question != copy.is_some()
            || copy.is_some_and(|hook| hook.owner.is_cancelled())
            || root_conflicts(service, &input, owner.session_id)
        {
            return unavailable();
        }
        let call = CodexHookCall {
            owner,
            arguments: input,
            meta: Map::from_iter([("threadId".to_owned(), Value::from(thread_id))]),
        };
        agent
            .as_deref()
            .unwrap_or(self)
            .answer_tool(service, event, call, run, copy, token)
            .await
            .map_or_else(String::new, |answer| answer.to_hook_output(event))
    }

    async fn answer_tool(
        &self,
        service: &CodexService,
        event: CodexHookEvent,
        call: CodexHookCall,
        run: Option<CodexHookRun>,
        copy: Option<&crate::service::threads::CopyHook>,
        token: &CancellationToken,
    ) -> Option<CodexHookAnswer> {
        if let Some(CodexHookRun::Refused(run_id)) = run {
            return (!token.is_cancelled())
                .then(|| self.dispatch.deny_refused_helper(call, run_id));
        }
        if event != CodexHookEvent::PreToolUse {
            return self.dispatch.answer(event, call, token).await;
        }
        let mut input = match checked_input(event, call) {
            Ok(input) => input,
            Err(answer) => return (!token.is_cancelled()).then_some(answer),
        };
        input.collaboration = copy.map_or_else(
            || self.routes.collaboration_tools(input.owner.session_id),
            |copy| copy.collaboration.clone(),
        );
        let answer = self.dispatch.answer_checked(&input, token).await?;
        if matches!(answer, CodexHookAnswer::Pass) {
            tokio::select! {
                biased;
                () = token.cancelled() => return None,
                result = self.routes.reserve_helper(service, &input, run, copy.map(|hook| &hook.owner)) => {
                    if let Err(reason) = result {
                        return Some(CodexHookAnswer::Deny { reason });
                    }
                }
            }
        }
        Some(answer)
    }

    /// The hooks entry a spawn of `session_id` on `service` opens, which reads the owner of each
    /// call's conversation from that service's own table.
    pub(crate) fn for_session(
        self: &Arc<Self>,
        session_id: SessionId,
        service: &Arc<CodexService>,
        agent_hooks: super::agents::AgentHookBinding,
        proxy: Arc<crate::mcp::proxy::CodexProxy>,
    ) -> Arc<dyn HookToolServer> {
        Arc::new(CodexSessionHookTools {
            proxy,
            agent_hooks,
            session_id,
            service: Arc::clone(service),
            tools: Arc::clone(self),
        })
    }
}

impl HookToolServer for CodexSessionHookTools {
    fn tools(&self) -> &'static [HookTool] {
        &CODEX_HOOK_TOOLS
    }

    /// Answers the call of the event whose tool it names. A call whose `_meta.threadId` names a
    /// conversation the service records as another session's, or one it released, is refused as
    /// unreadable before a tool and passes after one; one naming a conversation no session holds
    /// yet waits until it is registered, the call's `token` bounding the wait; any other gets the
    /// dispatch point's answer as Codex's hook output.
    fn answer<'a>(
        &'a self,
        mut call: HookToolCall,
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, HookToolAnswer> {
        async move {
            super::record_hook_input(&self.service.dependencies().raw_messages, &call.arguments)
                .await;
            if call.tool_name == super::agents::AGENT_HOOK_TOOL {
                let Some(agent_hooks) = self.agent_hooks.get() else {
                    return HookToolAnswer::NoSuchTool;
                };
                let Ok(thread_id) = read_hook_thread_id(call.meta) else {
                    return HookToolAnswer::NoSuchTool;
                };
                let Some(event) = call
                    .arguments
                    .get("hook_event_name")
                    .and_then(Value::as_str)
                else {
                    return HookToolAnswer::NoSuchTool;
                };
                let run_id = if event == "SessionStart" {
                    // Only the lead's start can precede its thread and turn registrations.
                    if self
                        .service
                        .session_of_thread(&thread_id)
                        .is_some_and(|id| id != self.session_id)
                        || self.service.former_session_of_thread(&thread_id).is_some()
                    {
                        return HookToolAnswer::NoSuchTool;
                    }
                    None
                } else {
                    let Some(turn) = call
                        .arguments
                        .get("turn_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                    else {
                        return HookToolAnswer::NoSuchTool;
                    };
                    match self.read_call_owner(&thread_id, Some(turn), token).await {
                        CodexCallOwner::Registered {
                            run: Some(CodexHookRun::Admitted(run)),
                            ..
                        } => Some(run),
                        CodexCallOwner::Canceled => return HookToolAnswer::Canceled,
                        CodexCallOwner::Registered {
                            run: Some(CodexHookRun::Refused(_)) | None,
                            ..
                        }
                        | CodexCallOwner::Released => {
                            let denial = sidekicks_provider::port::agent_hook::block(
                                event,
                                "The hook's conversation is no longer available.",
                            );
                            return HookToolAnswer::Answered(denial.to_string());
                        }
                    }
                };
                // A model attempt may have to settle on this dial during a login.
                // A saved handler, including a start hook, needs its own confirmed payer.
                if !self.proxy.is_live() {
                    let denial = sidekicks_provider::port::agent_hook::block(
                        event,
                        "The hook's account or connection changed.",
                    );
                    return HookToolAnswer::Answered(denial.to_string());
                }
                if run_id.is_some() {
                    if !self
                        .tools
                        .routes
                        .proxy(self.session_id, &thread_id)
                        .is_some_and(|current| Arc::ptr_eq(&self.proxy, &current))
                    {
                        return HookToolAnswer::NoSuchTool;
                    }
                    self.proxy
                        .restore_server(&mut call.arguments, "mcp_server_name");
                }
                return agent_hooks
                    .answer(
                        &self.service,
                        &thread_id,
                        run_id,
                        &self.tools.routes,
                        call.arguments,
                        token,
                    )
                    .await;
            }
            let Some(hook) = CodexHook::of_hook_tool(&call.tool_name) else {
                return HookToolAnswer::NoSuchTool;
            };
            let conversation = read_hook_thread_id(call.meta.clone());
            let turn = match hook {
                CodexHook::SubagentStop | CodexHook::Stop => {
                    let Some(turn) = answer_turn(&call) else {
                        return HookToolAnswer::Answered(String::new());
                    };
                    Some(turn)
                }
                CodexHook::Tool(event) => {
                    if let Some(metadata) = call.meta.get("turnId") {
                        if answer_turn(&call).is_none() {
                            let answer =
                                failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned());
                            return HookToolAnswer::Answered(answer.to_hook_output(event));
                        }
                        call.arguments
                            .entry("turn_id")
                            .or_insert_with(|| metadata.clone());
                    }
                    admission_turn(event, &call.arguments)
                }
                CodexHook::PreModelRequest | CodexHook::PostModelRequest => None,
            };
            let registration = match &conversation {
                Ok(thread) => self.read_call_owner(thread, turn, token).await,
                Err(_) => CodexCallOwner::Released,
            };
            let (owner, run) = match registration {
                CodexCallOwner::Registered { owner, run, .. } => (owner, run),
                CodexCallOwner::Canceled => return HookToolAnswer::Canceled,
                CodexCallOwner::Released => {
                    let CodexHook::Tool(event) = hook else {
                        return HookToolAnswer::NoSuchTool;
                    };
                    let answer = failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned());
                    return HookToolAnswer::Answered(answer.to_hook_output(event));
                }
            };
            let CodexHook::Tool(event) = hook else {
                let event_name = call
                    .arguments
                    .get("hook_event_name")
                    .and_then(Value::as_str);
                if event_name != Some(hook.config_name()) {
                    return HookToolAnswer::NoSuchTool;
                }
                if matches!(hook, CodexHook::SubagentStop | CodexHook::Stop) {
                    let Ok(thread) = conversation else {
                        return HookToolAnswer::NoSuchTool;
                    };
                    let Some(CodexHookRun::Admitted(run)) = run else {
                        return HookToolAnswer::Answered(String::new());
                    };
                    // Never deliver a previous run's answers to a later turn on this helper.
                    let routes = &self.tools.routes;
                    if hook == CodexHook::SubagentStop
                        && (call.arguments.get("agent_id").and_then(Value::as_str)
                            != Some(thread.as_str())
                            || routes.helper_run_on(self.session_id, &thread) != Some(run))
                    {
                        return HookToolAnswer::NoSuchTool;
                    }
                    if self.answer_recipient(&thread, turn) != Some(run) {
                        return HookToolAnswer::Answered(String::new());
                    }
                    let tasks = &self.tools.routes.background_tasks;
                    let answers = tokio::select! {
                        biased;
                        () = token.cancelled() => return HookToolAnswer::Canceled,
                        answers = tasks.take_child_answers(run, true, crate::messages::compose_codex_wake_up_text) => answers,
                    };
                    return HookToolAnswer::Answered(if answers.is_empty() {
                        String::new()
                    } else {
                        serde_json::json!({"decision":"block", "reason":answers}).to_string()
                    });
                }
                let origin = answer_turn(&call).map(|_| self.proxy.as_ref());
                let status = call.arguments.remove("status");
                let Ok(attempt) =
                    serde_json::from_value::<CodexRequestAttempt>(Value::Object(call.arguments))
                else {
                    return HookToolAnswer::NoSuchTool;
                };
                if conversation.as_ref().ok() != Some(&attempt.thread_id) {
                    return HookToolAnswer::NoSuchTool;
                }
                if hook == CodexHook::PreModelRequest {
                    if !self
                        .service
                        .begin_model_request(attempt, origin, token)
                        .await
                    {
                        return HookToolAnswer::Canceled;
                    }
                } else {
                    self.service.end_model_request(
                        &attempt,
                        origin,
                        status.as_ref().and_then(Value::as_str),
                    );
                }
                return HookToolAnswer::Answered(String::new());
            };
            // Registration may wait through a reconnect. A payer handoff alone
            // does not disconnect the original control hooks.
            if root_conflicts(&self.service, &call.arguments, owner.session_id)
                || (call.arguments.contains_key("turn_id") && !self.proxy.is_connected())
            {
                let answer = failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned());
                return HookToolAnswer::Answered(answer.to_hook_output(event));
            }
            if let Ok(thread) = &conversation
                && let Some(current) = self.tools.routes.proxy(self.session_id, thread)
            {
                if !Arc::ptr_eq(&self.proxy, &current) {
                    let answer = failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned());
                    return HookToolAnswer::Answered(answer.to_hook_output(event));
                }
                self.proxy
                    .restore_server(&mut call.arguments, "mcp_server_name");
            }
            let call = CodexHookCall {
                owner,
                arguments: call.arguments,
                meta: call.meta,
            };
            if event == CodexHookEvent::PreToolUse {
                return match self
                    .tools
                    .answer_tool(&self.service, event, call, run, None, token)
                    .await
                {
                    Some(answer) => HookToolAnswer::Answered(answer.to_hook_output(event)),
                    None => HookToolAnswer::Canceled,
                };
            }
            let input = match checked_input(event, call) {
                Ok(input) => input,
                Err(answer) => return HookToolAnswer::Answered(answer.to_hook_output(event)),
            };
            let turn = input
                .turn_id
                .as_deref()
                .filter(|turn| !turn.trim().is_empty());
            let recipient = self.answer_recipient(&input.thread_id, turn);
            let Some(mut answer) = self.tools.dispatch.answer_checked(&input, token).await else {
                return HookToolAnswer::Canceled;
            };
            if let Some(run) = recipient
                && !token.is_cancelled()
                && self.answer_recipient(&input.thread_id, turn) == Some(run)
            {
                let answers = self
                    .tools
                    .routes
                    .background_tasks
                    .take_child_answers(run, false, crate::messages::compose_codex_wake_up_text)
                    .await;
                if !answers.is_empty() {
                    if let CodexHookAnswer::Context { additional_context } = &mut answer {
                        additional_context.push_str("\n\n");
                        additional_context.push_str(&answers);
                    } else {
                        answer = CodexHookAnswer::Context {
                            additional_context: answers,
                        };
                    }
                }
            }
            HookToolAnswer::Answered(answer.to_hook_output(event))
        }
        .boxed()
    }
}

// A helper can outlive its root's registration. A root still registered
// to another session contradicts the authenticated caller.
fn root_conflicts(
    service: &CodexService,
    arguments: &Map<String, Value>,
    session_id: SessionId,
) -> bool {
    arguments
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(|root| service.session_of_thread(root))
        .is_some_and(|owner| owner != session_id)
}

// A pre-tool hook can arrive before registration. Post-tool hooks only take
// answers for an already registered turn and never wait on a retired one.
fn admission_turn(event: CodexHookEvent, arguments: &Map<String, Value>) -> Option<&str> {
    match event {
        CodexHookEvent::PreToolUse => arguments
            .get("turn_id")?
            .as_str()
            .filter(|turn| !turn.trim().is_empty()),
        CodexHookEvent::PostToolUse => None,
    }
}

// An omitted field can be supplied by the native metadata. Conflicting or
// malformed identities never authorize taking an answer.
fn answer_turn(call: &HookToolCall) -> Option<&str> {
    let argument = call.arguments.get("turn_id");
    let metadata = call.meta.get("turnId");
    if argument.is_some() && metadata.is_some() && argument != metadata {
        return None;
    }
    argument
        .or(metadata)?
        .as_str()
        .filter(|turn| !turn.trim().is_empty())
}

/// A conversation registered on the service that received the hook.
enum CodexCallOwner {
    Registered {
        owner: CodexHookOwner,
        agent: Option<Arc<CodexHookTools>>,
        run: Option<CodexHookRun>,
    },
    Released,
    Canceled,
}

impl CodexSessionHookTools {
    fn answer_recipient(&self, thread: &str, turn: Option<&str>) -> Option<RunId> {
        let routes = &self.tools.routes;
        let run = routes.hook_run(self.session_id, thread, Some(turn?))?;
        let current = routes.proxy(self.session_id, thread)?;
        (Arc::ptr_eq(&current, &self.proxy) && self.proxy.is_live()).then_some(run.run_id)
    }

    async fn read_call_owner(
        &self,
        thread: &str,
        turn: Option<&str>,
        token: &CancellationToken,
    ) -> CodexCallOwner {
        self.tools
            .read_call_owner(
                &self.service,
                HookSource::Session(self.session_id),
                thread,
                turn,
                token,
            )
            .await
    }
}

impl CodexHookTools {
    // Helper calls can precede their spawn notification, and restored turns can precede
    // adoption. Use one deadline for both registrations and check the same owner again.
    async fn read_call_owner(
        &self,
        service: &Arc<CodexService>,
        source: HookSource<'_>,
        thread: &str,
        turn: Option<&str>,
        token: &CancellationToken,
    ) -> CodexCallOwner {
        let ready = async {
            if service.session_of_thread(thread).is_none() {
                if service.former_session_of_thread(thread).is_some() {
                    return None;
                }
                service.await_session_of_thread(thread, token).await?;
            }
            let session_id = service.session_of_thread(thread)?;
            let agent = service.agent_hooks(thread);
            if let HookSource::Session(expected) = source
                && (expected != session_id
                    || agent
                        .as_deref()
                        .is_some_and(|tools| !std::ptr::eq(self, tools)))
            {
                return None;
            }
            let is_side_question = service.is_side_question_thread(thread);
            let run = if let Some(turn) = turn.filter(|_| !is_side_question) {
                let mut watch = service.watch_availability();
                let connection = match source {
                    HookSource::Command(connection) => Arc::clone(connection),
                    HookSource::Session(_) => service.connection().ok()?,
                };
                let current = || service.is_current_connection(&connection);
                let routes = &agent.as_deref().unwrap_or(self).routes;
                let waiting = routes.wait_for_hook_run(session_id, thread, turn);
                tokio::pin!(waiting);
                let run = loop {
                    if !watch.reads_up() || !current() {
                        return None;
                    }
                    tokio::select! {
                        biased;
                        () = watch.changed() => continue,
                        run = &mut waiting => break run?,
                    }
                };
                if !current() {
                    return None;
                }
                Some(run)
            } else {
                None
            };
            if matches!(source, HookSource::Command(dial) if !service.is_current_connection(dial))
                || service.session_of_thread(thread) != Some(session_id)
                || is_side_question != service.is_side_question_thread(thread)
                || agent.as_deref().map(std::ptr::from_ref)
                    != service
                        .agent_hooks(thread)
                        .as_deref()
                        .map(std::ptr::from_ref)
            {
                return None;
            }
            Some(CodexCallOwner::Registered {
                owner: CodexHookOwner {
                    session_id,
                    is_side_question,
                },
                agent,
                run,
            })
        };
        tokio::select! {
            biased;
            () = token.cancelled() => CodexCallOwner::Canceled,
            result = tokio::time::timeout(CODEX_REQUEST_TIMEOUT, ready) =>
                result.ok().flatten().unwrap_or(CodexCallOwner::Released),
        }
    }
}

impl CodexHookAnswerer for CodexHookOnlyTools {
    fn pre_tool_denial(
        &self,
        input: &CodexHookInput,
        _refused_run: Option<RunId>,
    ) -> Option<String> {
        hook_only_denial(input.event, input.tool_name.as_deref())
    }

    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        _token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
        let answer = self
            .pre_tool_denial(input, None)
            .map(|reason| CodexHookAnswer::Deny { reason });
        std::future::ready(Ok(answer)).boxed()
    }
}

fn hook_only_denial(event: CodexHookEvent, name: Option<&str>) -> Option<String> {
    match event {
        CodexHookEvent::PreToolUse => name
            .and_then(|tool_name| tool_name.strip_prefix(HOOK_TOOL_CALL_PREFIX.as_str()))
            .map(|tool| format!("{tool} runs only as a hook and cannot be called.")),
        CodexHookEvent::PostToolUse => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Map, Value, json};
    use sidekicks_provider::driver::test_registry::new_session_id;
    use sidekicks_provider::port::hook_tool_server::{
        HookToolAnswer, HookToolCall, HookToolServer,
    };
    use tokio_util::sync::CancellationToken;

    use super::{CodexHookOnlyTools, CodexHookTools};
    use crate::hooks::server::{CodexHookEvent, HOOK_INPUT_UNREADABLE_REASON};
    use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};

    // One call of the pre-tool row's tool or the post-tool row's, for `tool_name` on `thread_id`.
    fn hook_call(event_name: &str, tool_name: &str, thread_id: &str) -> HookToolCall {
        let row_tool = match event_name {
            "PreToolUse" => "pre_tool_use",
            _ => "post_tool_use",
        };
        HookToolCall {
            tool_name: row_tool.to_owned(),
            arguments: Map::from_iter([
                ("hook_event_name".to_owned(), Value::from(event_name)),
                ("session_id".to_owned(), Value::from(TEST_THREAD)),
                ("tool_name".to_owned(), Value::from(tool_name)),
            ]),
            meta: Map::from_iter([("threadId".to_owned(), Value::from(thread_id))]),
        }
    }

    fn denied(reason: &str) -> HookToolAnswer {
        HookToolAnswer::Answered(
            json!({ "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }})
            .to_string(),
        )
    }

    fn passed() -> HookToolAnswer {
        HookToolAnswer::Answered(String::new())
    }

    // The hooks entry of `session`'s spawn, its dispatch point asking the hook-only refusal alone.
    fn entry_of(session: &TestCodexSession) -> Arc<dyn HookToolServer> {
        Arc::new(CodexHookTools::new(
            vec![Arc::new(CodexHookOnlyTools)],
            Arc::default(),
        ))
        .for_session(
            session.task.record.session_id,
            &session.task.record.service,
            Arc::default(),
            Arc::default(),
        )
    }

    // Killed by answering an unregistered conversation at once (it no longer waits), by dropping
    // the owner check (another session's call passes), and by a released conversation's call
    // waiting on a registration instead of being refused at once.
    #[tokio::test]
    async fn a_hook_call_on_another_sessions_conversation_is_refused_and_an_unregistered_one_waits()
    {
        let session = TestCodexSession::start().await;
        let service = &session.scripted.service;
        service.register_thread("thread-of-another-session".to_owned(), new_session_id());
        let entry = entry_of(&session);
        let token = CancellationToken::new();

        let another_sessions = entry
            .answer(
                hook_call("PreToolUse", "Bash", "thread-of-another-session"),
                &token,
            )
            .await;
        let after_a_tool = entry
            .answer(
                hook_call("PostToolUse", "Bash", "thread-of-another-session"),
                &token,
            )
            .await;
        let its_own = entry
            .answer(hook_call("PreToolUse", "Bash", TEST_THREAD), &token)
            .await;
        let early = entry.answer(
            hook_call("PreToolUse", "Bash", "thread-of-a-helper"),
            &token,
        );
        tokio::pin!(early);
        let is_waiting = futures::poll!(&mut early).is_pending();
        service.register_thread(
            "thread-of-a-helper".to_owned(),
            session.task.record.session_id,
        );
        let registered_late = early.await;
        service.register_thread(
            "thread-of-a-stopped-helper".to_owned(),
            session.task.record.session_id,
        );
        service.release_thread("thread-of-a-stopped-helper", None);
        let released = futures::poll!(entry.answer(
            hook_call("PreToolUse", "Bash", "thread-of-a-stopped-helper"),
            &token,
        ));
        let abandoned = CancellationToken::new();
        let never_registered = entry.answer(
            hook_call("PreToolUse", "Bash", "thread-nobody-holds"),
            &abandoned,
        );
        abandoned.cancel();

        assert_eq!(another_sessions, denied(HOOK_INPUT_UNREADABLE_REASON));
        assert_eq!(after_a_tool, passed());
        assert_eq!(its_own, passed());
        assert!(
            is_waiting,
            "a call on an unregistered conversation waits for it"
        );
        assert_eq!(registered_late, passed());
        assert_eq!(
            released,
            std::task::Poll::Ready(denied(HOOK_INPUT_UNREADABLE_REASON)),
            "a released conversation's call is refused at once"
        );
        assert_eq!(never_registered.await, HookToolAnswer::Canceled);
    }

    // A command hook's input as Codex writes it on standard input: the lead's names no
    // `agent_id`, a helper's names its own conversation there.
    fn command_input(tool_name: &str, agent_id: Option<&str>) -> Map<String, Value> {
        let mut input = Map::from_iter([
            ("hook_event_name".to_owned(), Value::from("PreToolUse")),
            ("session_id".to_owned(), Value::from(TEST_THREAD)),
            ("tool_name".to_owned(), Value::from(tool_name)),
            ("transcript_path".to_owned(), Value::Null),
        ]);
        if let Some(agent_id) = agent_id {
            input.insert("agent_id".to_owned(), Value::from(agent_id));
        }
        input
    }

    // Killed by the helper's conversation read from `session_id` (its released conversation's
    // call passing), by the owner check dropped, and by the call not reaching the dispatch point
    // (the hook tool's own call passing).
    #[tokio::test]
    async fn a_command_hook_call_is_answered_for_its_own_conversation() {
        let session = TestCodexSession::start().await;
        let service = &session.scripted.service;
        service.register_thread(
            "thread-of-a-stopped-helper".to_owned(),
            session.task.record.session_id,
        );
        service.release_thread("thread-of-a-stopped-helper", None);
        let tools = CodexHookTools::new(vec![Arc::new(CodexHookOnlyTools)], Arc::default());
        let connection = service.connection().expect("the service is connected");
        let token = CancellationToken::new();

        let leads = tools
            .answer_command(
                service,
                &connection,
                None,
                CodexHookEvent::PreToolUse,
                command_input("Bash", None),
                &token,
            )
            .await;
        let released_helpers = tools
            .answer_command(
                service,
                &connection,
                None,
                CodexHookEvent::PreToolUse,
                command_input("Bash", Some("thread-of-a-stopped-helper")),
                &token,
            )
            .await;
        let hook_tools_own = tools
            .answer_command(
                service,
                &connection,
                None,
                CodexHookEvent::PreToolUse,
                command_input("mcp__sidekicks_hooks__pre_tool_use", None),
                &token,
            )
            .await;

        let printed = HookToolAnswer::Answered;
        assert_eq!(printed(leads), passed());
        assert_eq!(
            printed(released_helpers),
            denied(HOOK_INPUT_UNREADABLE_REASON)
        );
        assert_eq!(
            printed(hook_tools_own),
            denied("pre_tool_use runs only as a hook and cannot be called.")
        );
    }
}
