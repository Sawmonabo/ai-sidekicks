//! The daemon's answers to Codex's tool hooks, whatever carries the call: the hook input read from
//! the tool call Codex makes for a hook row on the daemon's hooks entry, one dispatch point where
//! each answerer in turn may answer or let the next one, and the answer written as the hook output
//! Codex reads. A held call ends by an answer or by its cancellation, never by a timer.
//! Which calls reach the dispatch point, the hooks entry's table decides.

use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::bound_failure_detail;
use sidekicks_provider::port::hook_tool_server::HookTool;
use sidekicks_provider::record_readers::filter_non_empty;
use sidekicks_std::error_description::describe_error;
use tokio_util::sync::CancellationToken;

use crate::session::errors::CodexError;

/// The sentence a pre-tool call is denied with when its input cannot be read; the model reads it.
/// It never quotes the input, which holds the tool's arguments.
pub(super) const HOOK_INPUT_UNREADABLE_REASON: &str =
    "The daemon could not read this tool call's hook input, so the call was not run.";

/// Stands in for an answerer's failure that carries no usable words.
static ANSWERER_FAILURE_FALLBACK: LazyLock<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> =
    LazyLock::new(|| {
        FreeFormText::new("A hook answer failed with no words of its own.".to_owned())
            .expect("the fallback is non-blank and within the cap")
    });

/// The daemon's event tools and the gate for saved hooks.
pub(super) const CODEX_HOOK_TOOLS: [HookTool; 7] = [
    HookTool {
        name: "pre_tool_use",
        description: "Answers the daemon's hook before a tool call runs.",
    },
    HookTool {
        name: "post_tool_use",
        description: "Answers the daemon's hook after a tool call ran.",
    },
    HookTool {
        name: "pre_model_request",
        description: "Waits for a pending account switch before sending a model request.",
    },
    HookTool {
        name: "post_model_request",
        description: "Releases the account after a model request ends.",
    },
    HookTool {
        name: super::agents::AGENT_HOOK_TOOL,
        description: "Answers a saved hook for the agent working on this event.",
    },
    HookTool {
        name: "subagent_stop",
        description: "Returns any background results still owed to a finishing helper.",
    },
    HookTool {
        name: "stop",
        description: "Returns any background results still owed to a finishing agent.",
    },
];

/// The hooks a conversation calls through the daemon's tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexHook {
    /// The checks and context around a tool call.
    Tool(CodexHookEvent),
    /// Before a request attempt leaves the service.
    PreModelRequest,
    /// After an attempt completes, fails or is canceled.
    PostModelRequest,
    /// A helper is about to finish its turn.
    SubagentStop,
    /// An agent running in its own conversation is about to finish its turn.
    Stop,
}

/// The tool hook events the daemon answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexHookEvent {
    /// Before a tool call runs; an answer may deny it.
    PreToolUse,
    /// After a tool call ran; an answer may add words to the model's context.
    PostToolUse,
}

/// The service's own registration of a conversation, independent of the provider's input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexHookOwner {
    /// The session holding this conversation.
    pub(crate) session_id: SessionId,
    /// Whether this is the read-only copy for a side question.
    pub(crate) is_side_question: bool,
}

/// One tool hook call as the dispatch point reads it: the hook event's members the row's template
/// carries, and the conversation from the call's `_meta`.
#[expect(
    dead_code,
    reason = "the pauses read the call's root conversation, and the post-tool reads its answer"
)]
#[derive(Debug)]
pub(crate) struct CodexHookInput {
    /// The session identified by the service that received the hook.
    pub(crate) owner: CodexHookOwner,
    /// The event the input is for.
    pub(crate) event: CodexHookEvent,
    /// The conversation the call runs in: the session's own thread or a helper's.
    pub(crate) thread_id: String,
    /// The session's root conversation, which a helper's call names too.
    pub(crate) root_thread_id: Option<String>,
    /// The turn the call runs in.
    pub(crate) turn_id: Option<String>,
    /// The tool called.
    pub(crate) tool_name: Option<String>,
    /// Codex's id for the call.
    pub(crate) tool_use_id: Option<String>,
    /// The tool's arguments, as Codex sent them.
    pub(crate) tool_input: Option<Box<RawValue>>,
    /// What the tool answered, on a post-tool call.
    pub(crate) tool_response: Option<Box<RawValue>>,
    /// The folder the call runs in, which a patch's relative file paths are read against.
    pub(crate) cwd: Option<String>,
}

/// The daemon can pass a hook, deny or rewrite a pending call, or add context after it runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexHookAnswer {
    /// No decision: the call runs, or its result stands.
    Pass,
    /// Change only the command or patch of the current pre-tool call.
    Rewrite {
        /// The full revised shell input or patch.
        command: String,
    },
    /// Denies the pre-tool call.
    Deny {
        /// What the model reads as why.
        reason: String,
    },
    /// Adds words to the model's context after the call.
    Context {
        /// The words added.
        additional_context: String,
    },
}

/// One answerer at the dispatch point. `Ok(None)` lets the next one answer; an error denies a
/// pre-tool call and passes a post-tool one. `token` cancels when the call no longer waits.
pub(crate) trait CodexHookAnswerer: Send + Sync {
    /// Reads an existing denial without running a tool check or holding the call.
    /// A refused helper may read only a reason applicable to its own run.
    fn pre_tool_denial(
        &self,
        _input: &CodexHookInput,
        _refused_run: Option<RunId>,
    ) -> Option<String> {
        None
    }

    /// Answers `input`, or lets the next answerer; fails when it could not decide.
    fn answer<'a>(
        &'a self,
        input: &'a CodexHookInput,
        token: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>>;
}

/// The one dispatch point every Codex hook call is answered at: the answerers in order, the
/// first answer winning and a call none answers passing. It serves the hooks entry's tools.
pub(crate) struct CodexHookDispatch {
    /// Asked in order.
    answerers: Vec<Arc<dyn CodexHookAnswerer>>,
}

/// One tool call Codex makes for a hook row, as the tool server hands it parsed: the call's
/// arguments, which Codex fills from the row's `input` template, and the call's `_meta`, to which
/// Codex adds the owning conversation's id.
#[derive(Clone, Debug)]
pub(crate) struct CodexHookCall {
    /// The session identified by the service that received the hook.
    pub(crate) owner: CodexHookOwner,
    /// The call's `arguments` object.
    pub(crate) arguments: Map<String, Value>,
    /// The call's `_meta` object, empty when the call carries none.
    pub(crate) meta: Map<String, Value>,
}

/// Why a hook call could not be read as a tool hook input.
#[derive(Debug, thiserror::Error)]
pub(super) enum HookInputError {
    /// The call's arguments are not a JSON object of the template's members.
    #[error("the Codex hook call's arguments are not a hook input")]
    Malformed(#[source] serde_json::Error),
    /// The call's `_meta` names its conversation with something other than text.
    #[error("the Codex hook call's metadata names its conversation with something other than text")]
    MalformedMeta(#[source] serde_json::Error),
    /// The call names an event other than the hook called.
    #[error("the Codex hook call names the event \"{named}\", not the hook called")]
    OtherEvent {
        /// The event the call names.
        named: String,
    },
    /// The call's `_meta` names no conversation.
    #[error("the Codex hook call names no conversation")]
    NoConversation,
}

/// The arguments of a hook row's tool call, as the row's `input` template fills them. Codex fills
/// each `${name}` from the hook event and fails the hook on a name the event lacks, so the
/// template names only members both tool events always carry: every row's template maps
/// `hook_event_name`, `session_id`, `turn_id`, `tool_name`, `tool_use_id`, `tool_input` and `cwd`
/// each to the event member of the same name (`"tool_input": "${tool_input}"`), and the post-tool
/// row's adds `tool_response`. The conversation is never a template member: the lead's event
/// carries no `agent_id`, so it is read from the call's `_meta.threadId`.
#[derive(Deserialize)]
struct HookCallArguments {
    hook_event_name: String,
    session_id: Option<String>,
    turn_id: Option<String>,
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    tool_input: Option<Box<RawValue>>,
    tool_response: Option<Box<RawValue>>,
    cwd: Option<String>,
}

/// The member of a hook call's `_meta` that names the conversation the call runs in.
#[derive(Deserialize)]
struct HookCallMeta {
    #[serde(rename = "threadId")]
    thread_id: Option<String>,
}

impl CodexHookEvent {
    /// The tool events also answered through the command line.
    pub(crate) const ALL: [Self; 2] = [Self::PreToolUse, Self::PostToolUse];

    /// The event as a hook's config and its output name it: `PreToolUse`.
    pub(crate) const fn config_name(self) -> &'static str {
        match self {
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
        }
    }
}

impl CodexHook {
    /// One event for each tool on the hooks entry.
    pub(crate) const ALL: [Self; 6] = [
        Self::Tool(CodexHookEvent::PreToolUse),
        Self::Tool(CodexHookEvent::PostToolUse),
        Self::PreModelRequest,
        Self::PostModelRequest,
        Self::SubagentStop,
        Self::Stop,
    ];

    /// The spelling Codex uses in a hook's config and event.
    pub(crate) const fn config_name(self) -> &'static str {
        match self {
            Self::Tool(event) => event.config_name(),
            Self::PreModelRequest => "PreModelRequest",
            Self::PostModelRequest => "PostModelRequest",
            Self::SubagentStop => "SubagentStop",
            Self::Stop => "Stop",
        }
    }

    /// The tool name doubles as the event label in Codex's trust key and hash.
    pub(crate) const fn hook_tool(self) -> &'static HookTool {
        match self {
            Self::Tool(CodexHookEvent::PreToolUse) => &CODEX_HOOK_TOOLS[0],
            Self::Tool(CodexHookEvent::PostToolUse) => &CODEX_HOOK_TOOLS[1],
            Self::PreModelRequest => &CODEX_HOOK_TOOLS[2],
            Self::PostModelRequest => &CODEX_HOOK_TOOLS[3],
            Self::SubagentStop => &CODEX_HOOK_TOOLS[5],
            Self::Stop => &CODEX_HOOK_TOOLS[6],
        }
    }

    /// The event whose row calls the hooks entry's tool `tool_name`, `None` for a name no row
    /// calls.
    pub(super) fn of_hook_tool(tool_name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|event| event.hook_tool().name == tool_name)
    }
}

impl CodexHookAnswer {
    /// The answer as the hook output Codex reads from the hook tool's text for `event`: empty for
    /// no decision, else a `hookSpecificOutput` naming the event.
    pub(crate) fn to_hook_output(&self, event: CodexHookEvent) -> String {
        let hook_event_name = event.config_name();
        let output = match self {
            Self::Pass => return String::new(),
            Self::Rewrite { command } => json!({
                "hookEventName": hook_event_name,
                "permissionDecision": "allow",
                "updatedInput": { "command": command },
            }),
            Self::Deny { reason } => json!({
                "hookEventName": hook_event_name,
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }),
            Self::Context { additional_context } => json!({
                "hookEventName": hook_event_name,
                "additionalContext": additional_context,
            }),
        };
        json!({ "hookSpecificOutput": output }).to_string()
    }
}

impl CodexHookDispatch {
    /// A dispatch point asking `answerers` in order.
    pub(crate) fn new(answerers: Vec<Arc<dyn CodexHookAnswerer>>) -> Self {
        Self { answerers }
    }

    /// A refused helper never enters normal dispatch, even if its stop was released.
    pub(super) fn deny_refused_helper(
        &self,
        call: CodexHookCall,
        run_id: RunId,
    ) -> CodexHookAnswer {
        let input = match checked_input(CodexHookEvent::PreToolUse, call) {
            Ok(input) => input,
            Err(answer) => return answer,
        };
        let reason = self
            .answerers
            .iter()
            .find_map(|answerer| answerer.pre_tool_denial(&input, Some(run_id)))
            .unwrap_or_else(|| HOOK_INPUT_UNREADABLE_REASON.to_owned());
        CodexHookAnswer::Deny { reason }
    }

    /// Answers one call of `event`'s hook: `call` is the tool call Codex made for the hook row.
    /// `token` is the call's own, canceled when Codex ended the call or its connection went; a
    /// canceled call gets `None`, so an answer that arrives after it is dropped. An input that
    /// cannot be read, or an answerer's failure, denies a pre-tool call and passes a post-tool one.
    pub(crate) async fn answer(
        &self,
        event: CodexHookEvent,
        call: CodexHookCall,
        token: &CancellationToken,
    ) -> Option<CodexHookAnswer> {
        match checked_input(event, call) {
            Ok(input) => self.answer_checked(&input, token).await,
            Err(answer) => (!token.is_cancelled()).then_some(answer),
        }
    }

    /// A post-tool caller may use the same verified input to deliver child answers.
    pub(super) async fn answer_checked(
        &self,
        input: &CodexHookInput,
        token: &CancellationToken,
    ) -> Option<CodexHookAnswer> {
        // Cancellation is polled first, so an answer ready on the same poll is dropped too.
        let result = tokio::select! {
            biased;
            () = token.cancelled() => return None,
            answer = self.ask_answerers(input, token) => answer,
        };
        Some(match result {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    thread_id = input.thread_id.as_str(),
                    "a Codex hook answerer failed"
                );
                let detail = bound_failure_detail(
                    &describe_error(&error),
                    ANSWERER_FAILURE_FALLBACK.clone(),
                );
                failure_answer(input.event, detail.into_string())
            }
        })
    }

    async fn ask_answerers(
        &self,
        input: &CodexHookInput,
        token: &CancellationToken,
    ) -> Result<CodexHookAnswer, CodexError> {
        for answerer in &self.answerers {
            if let Some(answer) = answerer.answer(input, token).await? {
                return Ok(answer);
            }
        }
        Ok(CodexHookAnswer::Pass)
    }
}

/// What a call gets when it could not be answered: a pre-tool call is denied with `reason`, since
/// a call let through unchecked could run what a check would refuse; a post-tool call passes.
pub(super) fn failure_answer(event: CodexHookEvent, reason: String) -> CodexHookAnswer {
    match event {
        CodexHookEvent::PreToolUse => CodexHookAnswer::Deny { reason },
        CodexHookEvent::PostToolUse => CodexHookAnswer::Pass,
    }
}

/// Reads the conversation a hook call's `_meta` names; fails when it names none or names it with
/// something other than text.
pub(super) fn read_hook_thread_id(meta: Map<String, Value>) -> Result<String, HookInputError> {
    let meta: HookCallMeta =
        serde_json::from_value(Value::Object(meta)).map_err(HookInputError::MalformedMeta)?;
    filter_non_empty(meta.thread_id).ok_or(HookInputError::NoConversation)
}

pub(super) fn checked_input(
    event: CodexHookEvent,
    call: CodexHookCall,
) -> Result<CodexHookInput, CodexHookAnswer> {
    read_hook_input(event, call).map_err(|error| {
        tracing::warn!(
            error = &error as &(dyn Error + 'static),
            "a Codex hook input could not be read"
        );
        failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned())
    })
}

// Reads the tool call Codex made for `event`'s hook row.
fn read_hook_input(
    event: CodexHookEvent,
    call: CodexHookCall,
) -> Result<CodexHookInput, HookInputError> {
    let arguments: HookCallArguments =
        serde_json::from_value(Value::Object(call.arguments)).map_err(HookInputError::Malformed)?;
    let thread_id = read_hook_thread_id(call.meta)?;
    let named_event = CodexHookEvent::ALL
        .into_iter()
        .find(|named| named.config_name() == arguments.hook_event_name);
    if named_event != Some(event) {
        return Err(HookInputError::OtherEvent {
            named: arguments.hook_event_name,
        });
    }
    Ok(CodexHookInput {
        owner: call.owner,
        event,
        thread_id,
        root_thread_id: filter_non_empty(arguments.session_id),
        turn_id: filter_non_empty(arguments.turn_id),
        tool_name: filter_non_empty(arguments.tool_name),
        tool_use_id: filter_non_empty(arguments.tool_use_id),
        tool_input: arguments.tool_input,
        tool_response: arguments.tool_response,
        cwd: filter_non_empty(arguments.cwd),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use rstest::rstest;
    use serde_json::{Map, Value, json};
    use sidekicks_provider::driver::test_registry::fixed_session_id;
    use tokio_util::sync::CancellationToken;

    use super::{
        CodexHookAnswer, CodexHookAnswerer, CodexHookCall, CodexHookDispatch, CodexHookEvent,
        CodexHookInput, CodexHookOwner, HOOK_INPUT_UNREADABLE_REASON,
    };
    use crate::session::errors::CodexError;

    fn object(value: Value) -> Map<String, Value> {
        let Value::Object(object) = value else {
            panic!("the fixture is an object");
        };
        object
    }

    fn pre_tool_arguments() -> Map<String, Value> {
        object(json!({
            "hook_event_name": "PreToolUse",
            "session_id": "thread-1",
            "turn_id": "turn-1",
            "tool_name": "Bash",
            "tool_use_id": "call-1",
            "tool_input": { "command": "ls" },
            "cwd": "/work",
        }))
    }

    fn post_tool_arguments() -> Map<String, Value> {
        object(json!({
            "hook_event_name": "PostToolUse",
            "session_id": "thread-1",
            "turn_id": "turn-1",
            "tool_name": "Bash",
            "tool_use_id": "call-1",
            "tool_input": { "command": "ls" },
            "tool_response": "done",
            "cwd": "/work",
        }))
    }

    // Arguments with every member but the event's name.
    fn no_event_arguments() -> Map<String, Value> {
        let mut arguments = pre_tool_arguments();
        arguments.remove("hook_event_name");
        arguments
    }

    fn call(arguments: Map<String, Value>) -> CodexHookCall {
        CodexHookCall {
            owner: CodexHookOwner {
                session_id: fixed_session_id(),
                is_side_question: false,
            },
            arguments,
            meta: object(json!({ "threadId": "thread-1", "progressToken": 7 })),
        }
    }

    /// Answers every call the same, counting the calls it was asked.
    struct FixedAnswerer {
        answer: Result<Option<CodexHookAnswer>, &'static str>,
        asked: AtomicUsize,
    }

    impl FixedAnswerer {
        fn new(answer: Result<Option<CodexHookAnswer>, &'static str>) -> Arc<Self> {
            Arc::new(Self {
                answer,
                asked: AtomicUsize::new(0),
            })
        }
    }

    impl CodexHookAnswerer for FixedAnswerer {
        fn answer<'a>(
            &'a self,
            _input: &'a CodexHookInput,
            _token: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let answer = self.answer.clone().map_err(|detail| CodexError::Transport {
                detail: detail.to_owned(),
                cause: None,
            });
            Box::pin(async move { answer })
        }
    }

    /// Answers a denial after a second, whether or not the call still waits.
    struct LateAnswerer;

    impl CodexHookAnswerer for LateAnswerer {
        fn answer<'a>(
            &'a self,
            _input: &'a CodexHookInput,
            _token: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Option<CodexHookAnswer>, CodexError>> {
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(Some(CodexHookAnswer::Deny {
                    reason: "late".to_owned(),
                }))
            }
            .boxed()
        }
    }

    fn deny(reason: &str) -> CodexHookAnswer {
        CodexHookAnswer::Deny {
            reason: reason.to_owned(),
        }
    }

    #[rstest]
    #[case::no_event_before_a_tool(
        CodexHookEvent::PreToolUse,
        call(no_event_arguments()),
        Ok(None),
        deny(HOOK_INPUT_UNREADABLE_REASON)
    )]
    #[case::no_event_after_a_tool(
        CodexHookEvent::PostToolUse,
        call(no_event_arguments()),
        Ok(None),
        CodexHookAnswer::Pass
    )]
    #[case::no_conversation(
        CodexHookEvent::PreToolUse,
        CodexHookCall {
            owner: CodexHookOwner {
                session_id: fixed_session_id(),
                is_side_question: false,
            },
            arguments: pre_tool_arguments(),
            meta: object(json!({ "progressToken": 7 })),
        },
        Ok(None),
        deny(HOOK_INPUT_UNREADABLE_REASON)
    )]
    #[case::thread_id_not_text(
        CodexHookEvent::PreToolUse,
        CodexHookCall {
            owner: CodexHookOwner {
                session_id: fixed_session_id(),
                is_side_question: false,
            },
            arguments: pre_tool_arguments(),
            meta: object(json!({ "threadId": 7 })),
        },
        Ok(None),
        deny(HOOK_INPUT_UNREADABLE_REASON)
    )]
    #[case::another_event(
        CodexHookEvent::PreToolUse,
        call(post_tool_arguments()),
        Ok(None),
        deny(HOOK_INPUT_UNREADABLE_REASON)
    )]
    #[case::answerer_failed_before_a_tool(
        CodexHookEvent::PreToolUse,
        call(pre_tool_arguments()),
        Err("  the policy store is gone  "),
        deny("the policy store is gone")
    )]
    #[case::answerer_failed_after_a_tool(
        CodexHookEvent::PostToolUse,
        call(post_tool_arguments()),
        Err("the policy store is gone"),
        CodexHookAnswer::Pass
    )]
    #[tokio::test]
    async fn a_call_that_cannot_be_answered_denies_before_a_tool_and_passes_after(
        #[case] event: CodexHookEvent,
        #[case] hook_call: CodexHookCall,
        #[case] answered: Result<Option<CodexHookAnswer>, &'static str>,
        #[case] expected: CodexHookAnswer,
    ) {
        let dispatch = CodexHookDispatch::new(vec![FixedAnswerer::new(answered)]);

        let answer = dispatch
            .answer(event, hook_call, &CancellationToken::new())
            .await;

        assert_eq!(answer, Some(expected));
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_after_the_call_was_canceled_is_dropped() {
        let dispatch = Arc::new(CodexHookDispatch::new(vec![Arc::new(LateAnswerer)]));
        let token = CancellationToken::new();
        let call = tokio::spawn({
            let dispatch = Arc::clone(&dispatch);
            let token = token.clone();
            async move {
                dispatch
                    .answer(
                        CodexHookEvent::PreToolUse,
                        call(pre_tool_arguments()),
                        &token,
                    )
                    .await
            }
        });
        tokio::task::yield_now().await;

        token.cancel();

        assert_eq!(call.await.expect("the call's task ends"), None);
    }
}
