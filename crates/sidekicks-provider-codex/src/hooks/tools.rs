//! How a call on a spawn's `sidekicks_hooks` entry is answered, the first matching row deciding: a
//! call naming a conversation its service records as another session's is refused as unreadable,
//! one naming a conversation no session holds yet waits for its registration, and any other goes
//! to the dispatch point, whose first answerer refuses a model's own call to one of the entry's
//! tools, since those tools run only as hooks.

use std::sync::{Arc, LazyLock};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::mcp::tool_name::compose_tool_server_tool_name;
use sidekicks_provider::port::hook_tool_server::{
    HookTool, HookToolAnswer, HookToolCall, HookToolServer,
};
use sidekicks_provider::tool_server_name::DAEMON_HOOKS_TOOL_SERVER_NAME;
use tokio_util::sync::CancellationToken;

use crate::hooks::server::{
    CODEX_HOOK_TOOLS, CodexHook, CodexHookAnswer, CodexHookAnswerer, CodexHookCall,
    CodexHookDispatch, CodexHookEvent, CodexHookInput, HOOK_INPUT_UNREADABLE_REASON,
    failure_answer, read_hook_thread_id,
};
use crate::run::routes::CodexRunRoutes;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::running_turns::CodexRequestAttempt;
use crate::session::errors::CodexError;

/// The name Codex's pre-tool hook gives a model's call to one of the hooks entry's tools, less the
/// tool: `mcp__sidekicks_hooks__`.
static HOOK_TOOL_CALL_PREFIX: LazyLock<String> =
    LazyLock::new(|| compose_tool_server_tool_name(DAEMON_HOOKS_TOOL_SERVER_NAME, ""));

/// The dispatch point every hooks entry one driver's spawns open answers its calls through.
pub(crate) struct CodexHookTools {
    dispatch: CodexHookDispatch,
    routes: Arc<CodexRunRoutes>,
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
    /// for no decision: `event_name` as the hook's command line names it, and `input` the event
    /// Codex wrote on the hook's standard input, whose conversation is the helper's `agent_id`,
    /// else the lead's `session_id`. Its owner is read as a spawn's entry reads it, from the
    /// tables of `services`; a released conversation is refused as unreadable before a tool and
    /// passes after one. An event the daemon answers no hook of, and a call whose `token` is
    /// canceled first, print nothing.
    pub(crate) async fn answer_command(
        &self,
        services: &[Arc<CodexService>],
        event_name: &str,
        input: Map<String, Value>,
        token: &CancellationToken,
    ) -> String {
        let Some(event) = CodexHookEvent::ALL
            .into_iter()
            .find(|event| event.config_name() == event_name)
        else {
            return String::new();
        };
        let thread_id = ["agent_id", "session_id"]
            .into_iter()
            .find_map(|member| input.get(member).and_then(Value::as_str))
            .map(str::to_owned);
        if let Some(thread_id) = &thread_id {
            match read_call_owner(services, thread_id, token).await {
                CodexCallOwner::Session(_) => {}
                CodexCallOwner::Released => {
                    let answer = failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned());
                    return answer.to_hook_output(event);
                }
                CodexCallOwner::Canceled => return String::new(),
            }
        }
        let agent = thread_id.as_deref().and_then(|thread_id| {
            services
                .iter()
                .find_map(|service| service.agent_hooks(thread_id))
        });
        // A call naming no conversation is left to the dispatch point, which refuses it.
        let meta = thread_id.map_or_default(|thread_id| {
            Map::from_iter([("threadId".to_owned(), Value::from(thread_id))])
        });
        let call = CodexHookCall {
            arguments: input,
            meta,
        };
        agent
            .as_deref()
            .unwrap_or(self)
            .dispatch
            .answer(event, call, token)
            .await
            .map_or_else(String::new, |answer| answer.to_hook_output(event))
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
            self.proxy.restore_hook(&mut call.arguments);
            if call.tool_name == super::agents::AGENT_HOOK_TOOL {
                let Some(agent_hooks) = self.agent_hooks.get() else {
                    return HookToolAnswer::NoSuchTool;
                };
                let Ok(thread_id) = read_hook_thread_id(call.meta) else {
                    return HookToolAnswer::NoSuchTool;
                };
                // A start may precede route registration. The entry itself belongs to one spawn.
                if self
                    .service
                    .session_of_thread(&thread_id)
                    .is_some_and(|id| id != self.session_id)
                {
                    return HookToolAnswer::NoSuchTool;
                }
                return agent_hooks
                    .answer(&self.service, &thread_id, call.arguments, token)
                    .await;
            }
            let Some(hook) = CodexHook::of_hook_tool(&call.tool_name) else {
                return HookToolAnswer::NoSuchTool;
            };
            let conversation = read_hook_thread_id(call.meta.clone());
            if let Ok(thread_id) = &conversation {
                let services = [Arc::clone(&self.service)];
                let owner = match read_call_owner(&services, thread_id, token).await {
                    CodexCallOwner::Session(owner) => Some(owner),
                    CodexCallOwner::Released => None,
                    CodexCallOwner::Canceled => return HookToolAnswer::Canceled,
                };
                if owner != Some(self.session_id)
                    || self
                        .service
                        .agent_hooks(thread_id)
                        .is_some_and(|hooks| !Arc::ptr_eq(&hooks, &self.tools))
                {
                    tracing::warn!(
                        session_id = %self.session_id,
                        thread_id,
                        "a Codex hook call named another session's or a released conversation"
                    );
                    let CodexHook::Tool(event) = hook else {
                        return HookToolAnswer::NoSuchTool;
                    };
                    let answer = failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned());
                    return HookToolAnswer::Answered(answer.to_hook_output(event));
                }
            }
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
                    let run = if hook == CodexHook::SubagentStop {
                        // Codex runs this hook on the child's own thread. Its arguments must
                        // never select another helper in the same session.
                        if call.arguments.get("agent_id").and_then(Value::as_str)
                            != Some(thread.as_str())
                        {
                            return HookToolAnswer::NoSuchTool;
                        }
                        self.tools.routes.helper_run_on(self.session_id, &thread)
                    } else {
                        let turn = call.arguments.get("turn_id").and_then(Value::as_str);
                        self.tools
                            .routes
                            .hook_run(self.session_id, &thread, turn)
                            .map(|run| run.run_id)
                    };
                    let Some(run) = run else {
                        return HookToolAnswer::Answered(String::new());
                    };
                    let tasks = &self.tools.routes.background_tasks;
                    let answers = tokio::select! {
                        biased;
                        () = token.cancelled() => return HookToolAnswer::Canceled,
                        answers = tasks.take_child_answers(run, true) => answers,
                    };
                    return HookToolAnswer::Answered(if answers.is_empty() {
                        String::new()
                    } else {
                        serde_json::json!({"decision":"block", "reason":answers}).to_string()
                    });
                }
                let Ok(attempt) =
                    serde_json::from_value::<CodexRequestAttempt>(Value::Object(call.arguments))
                else {
                    return HookToolAnswer::NoSuchTool;
                };
                if conversation.as_ref().ok() != Some(&attempt.thread_id) {
                    return HookToolAnswer::NoSuchTool;
                }
                if hook == CodexHook::PreModelRequest {
                    if !self.service.begin_model_request(attempt, token).await {
                        return HookToolAnswer::Canceled;
                    }
                } else {
                    self.service.end_model_request(&attempt);
                }
                return HookToolAnswer::Answered(String::new());
            };
            let recipient = if event == CodexHookEvent::PostToolUse
                && call
                    .arguments
                    .get("hook_event_name")
                    .and_then(Value::as_str)
                    == Some(event.config_name())
                && let Ok(thread) = conversation
            {
                let turn = call.arguments.get("turn_id").and_then(Value::as_str);
                self.tools.routes.hook_run(self.session_id, &thread, turn)
            } else {
                None
            };
            let call = CodexHookCall {
                arguments: call.arguments,
                meta: call.meta,
            };
            let Some(mut answer) = self.tools.dispatch.answer(event, call, token).await else {
                return HookToolAnswer::Canceled;
            };
            if let Some(run) = recipient
                && !token.is_cancelled()
            {
                let answers = self
                    .tools
                    .routes
                    .background_tasks
                    .take_child_answers(run.run_id, false)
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

/// What the services' own tables say of the conversation a hook call names.
enum CodexCallOwner {
    /// The session holding it.
    Session(SessionId),
    /// A service released it, so it holds no session.
    Released,
    /// The call stopped waiting before any service registered it.
    Canceled,
}

// The owner of `thread_id` on `services`: a conversation one of them released holds no session,
// and no registration ends a wait on it; one none holds yet is waited on until one registers it,
// `token` bounding the wait. A helper's call can come ahead of its spawn item, and a restarted
// daemon's first calls ahead of the adoption's registration.
async fn read_call_owner(
    services: &[Arc<CodexService>],
    thread_id: &str,
    token: &CancellationToken,
) -> CodexCallOwner {
    if let Some(session_id) = services
        .iter()
        .find_map(|service| service.session_of_thread(thread_id))
    {
        return CodexCallOwner::Session(session_id);
    }
    if services
        .iter()
        .any(|service| service.former_session_of_thread(thread_id).is_some())
    {
        return CodexCallOwner::Released;
    }
    if services.is_empty() {
        token.cancelled().await;
        return CodexCallOwner::Canceled;
    }
    // The first registration ends the wait; a canceled token ends every one at once.
    let waits = services
        .iter()
        .map(|service| service.await_session_of_thread(thread_id, token).boxed());
    match futures::future::select_all(waits).await.0 {
        Some(session_id) => CodexCallOwner::Session(session_id),
        None => CodexCallOwner::Canceled,
    }
}

impl CodexHookAnswerer for CodexHookOnlyTools {
    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        _token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
        let answer = match input.event {
            CodexHookEvent::PreToolUse => input
                .tool_name
                .as_deref()
                .and_then(|tool_name| tool_name.strip_prefix(HOOK_TOOL_CALL_PREFIX.as_str()))
                .map(|tool| CodexHookAnswer::Deny {
                    reason: format!("{tool} runs only as a hook and cannot be called."),
                }),
            CodexHookEvent::PostToolUse => None,
        };
        std::future::ready(Ok(answer)).boxed()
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
    use crate::hooks::server::HOOK_INPUT_UNREADABLE_REASON;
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
        service.release_thread("thread-of-a-stopped-helper");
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
        service.release_thread("thread-of-a-stopped-helper");
        let tools = CodexHookTools::new(vec![Arc::new(CodexHookOnlyTools)], Arc::default());
        let services = [Arc::clone(service)];
        let token = CancellationToken::new();

        let leads = tools
            .answer_command(&services, "PreToolUse", command_input("Bash", None), &token)
            .await;
        let released_helpers = tools
            .answer_command(
                &services,
                "PreToolUse",
                command_input("Bash", Some("thread-of-a-stopped-helper")),
                &token,
            )
            .await;
        let hook_tools_own = tools
            .answer_command(
                &services,
                "PreToolUse",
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
