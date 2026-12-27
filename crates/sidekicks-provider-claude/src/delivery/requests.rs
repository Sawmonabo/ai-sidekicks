//! Route Claude Code's questions, forms, plans and tool requests to their owning run.
//! Pending admissions hold Send now until the corresponding response or withdrawal.
//! Report job lists to idle sleep without making a permission decision.

use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::BoxFuture;
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ProviderRequestAnswer;
use sidekicks_provider::driver::delivery_dispatch::dispatch_delivery;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::{RequestUnanswered, provider_failure_refusal};
use sidekicks_provider::mcp::elicitation_form::compose_elicitation_result;
use sidekicks_provider::port::inbound_dispatch::InboundDispatch;
use sidekicks_provider::port::permission_ask::{
    PermissionAskPort, ProviderAnswerRule, ProviderPermissionAnswer,
    ProviderPermissionAskWithdrawal, ProviderRuleNotKeptError,
};
use sidekicks_provider::port::plan::PlanPort;
use sidekicks_provider::port::question::{
    ProviderQuestion, ProviderQuestionWithdrawal, QuestionLinePlace, QuestionPort, QuestionReply,
    QuestionTurnError, take_question_in_turn,
};
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{
    DeliveryBinding, DeliveryOperation, InboundDelivery, InboundOutcome,
};
use sidekicks_provider::tool_server_name::DAEMON_TOOL_SERVER_NAME;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use self::answers::{
    ClaudeAnswerRuleError, ClaudeAnswerRules, ClaudeAskAnswerError, ClaudeHeldAsk,
    ClaudeHeldQuestion, ClaudeQuestionRoute, compose_claude_ask_answer,
    compose_claude_question_answer, compose_claude_question_refusal, compose_pre_tool_use_allow,
};
use self::pending::{HeldRequest, PendingRequest, RequestTables, UnsentAnswer, write_answer};
use self::plan_hold::withdrawn_hold_end;
use self::question_prompts::read_question_prompts;
use crate::DESCRIPTOR;
use crate::delivery::claude_delivery_origin;
use crate::delivery::dialogs::{ClaudeDialogSession, ClaudeProviderDialogs};
use crate::delivery::reviewer::{ClaudeReviewerCapture, read_claude_hook_denial};
use crate::delivery::stream::ClaudeSessionStream;
use crate::delivery::stream::daemon_ends::ClaudeStreamDialogPorts;
use crate::event_normalizer::CLAUDE_QUESTION_TOOL_NAME;
use crate::hooks::callbacks::{answer_claude_request, hooked_call_id};
use crate::hooks::command_capture::ClaudeCommandWindows;
use crate::hooks::registration::ClaudeHookCallback as RegisteredHook;
use crate::run::routes::{ClaudeBoundRun, ClaudeRunRoutes};
use crate::session::errors::ClaudeSessionError;
use crate::session::idle_sleep::ClaudeIdleSleep;
use crate::session::state::LiveClaudeSession;
use crate::session::tool_server_calls::{ClaudeToolServerCallContext, ClaudeToolServerCalls};
use crate::session::transport::channel::ClaudeProcessChannel;
use crate::session::transport::inbound::{
    ClaudeHookCallback, ClaudeInboundRequest, ClaudeInboundRequestBody, ClaudeInboundRequestEvent,
    ClaudeInboundRequestId,
};

pub(crate) mod answers;
mod pending;
mod plan_hold;
mod question_prompts;
mod tool_ask;
mod tool_server_form;

// Why a request was not handed on to its service.
enum AdmitRefusal {
    // Its run's execution did not admit it, so its recording closed while Claude Code holds it.
    Refused,
    // Claude Code let it go, or sent a new request under its id, while it was being admitted.
    LetGo,
}

/// What the requests attribute, hand on and answer through.
pub(crate) struct ClaudeInboundRequestsDependencies {
    /// The run engine's dispatch, which admits each ask on its run.
    pub(crate) dispatch: Arc<dyn InboundDispatch>,
    /// The runs bound to each session.
    pub(crate) routes: Arc<ClaudeRunRoutes>,
    /// The approval pipeline's intake.
    pub(crate) permission_asks: Arc<PortRegistration<Arc<dyn PermissionAskPort>>>,
    /// The questions card's intake.
    pub(crate) questions: Arc<PortRegistration<Arc<dyn QuestionPort>>>,
    /// The plan record's intake.
    pub(crate) plans: Arc<PortRegistration<Arc<dyn PlanPort>>>,
    /// The choices Claude Code holds a run on.
    pub(crate) dialogs: Arc<ClaudeProviderDialogs<ClaudeStreamDialogPorts>>,
    /// The reviewer's blocks.
    pub(crate) reviewer: Arc<ClaudeReviewerCapture>,
    /// What a made rule is kept with.
    pub(crate) answer_rules: ClaudeAnswerRules,
    /// The windows of the commands that run with no wrapper, which a refusal before the call ran
    /// closes with no after-capture.
    pub(crate) command_windows: Arc<ClaudeCommandWindows>,
    /// The idle sleep, which takes the list of the session's jobs each turn's end reports.
    pub(crate) idle_sleep: Arc<ClaudeIdleSleep>,
}

/// The live session a request event came from, as the requests read it.
pub(crate) struct ClaudeRequestSession<'a> {
    /// The session's stream.
    pub(crate) stream: &'a ClaudeSessionStream,
    /// The session as the dialogs read it.
    pub(crate) dialog: ClaudeDialogSession<'a>,
    /// Its process.
    pub(crate) channel: Arc<dyn ClaudeProcessChannel>,
    /// The process's in-process tool-server calls still running.
    pub(crate) tool_server_calls: &'a ClaudeToolServerCalls,
    /// The process's effective MCP servers and pending tool calls.
    pub(crate) live: &'a Arc<crate::session::state::LiveClaudeSession>,
}

/// Why an answer to a held request could not go back.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeRequestAnswerError {
    /// The session holds no such request open.
    #[error("Claude Code holds no request {request_id} of this session open")]
    NotHeld {
        /// The request.
        request_id: String,
        /// Whether the answer left the channel before the withdrawal was observed.
        sent: bool,
    },
    /// The answer is of another kind than the request.
    #[error("the answer is of another kind than Claude Code's request")]
    KindMismatch,
    /// The ask's answer could not be composed; nothing was written.
    #[error(transparent)]
    Compose(#[from] ClaudeAskAnswerError),
    /// The answer could not be written; the request stays held.
    #[error(transparent)]
    Session(#[from] ClaudeSessionError),
    /// A partial write left delivery uncertain. The process was terminated.
    #[error("the answer's write to the Claude Code process was cut short")]
    WriteCut(#[source] io::Error),
    /// The answer went, but the rule it made could not be kept.
    #[error(transparent)]
    RuleNotKept(#[from] ProviderRuleNotKeptError),
}

/// Handles the requests a Claude Code process holds runs on, and answers them.
pub(crate) struct ClaudeInboundRequests {
    dependencies: ClaudeInboundRequestsDependencies,
    tables: Arc<Mutex<RequestTables>>,
}

impl ClaudeInboundRequests {
    /// Requests handled through `dependencies`.
    pub(crate) fn new(dependencies: ClaudeInboundRequestsDependencies) -> Self {
        Self {
            dependencies,
            tables: Arc::new(Mutex::new(RequestTables::default())),
        }
    }

    /// A new request retires any previous card with the same wire id, including when
    /// this request has no attributable run or the daemon answers it directly.
    /// Returns whether the incoming request is still live after waiting in the listener.
    pub(crate) fn start_request(
        &self,
        session_id: SessionId,
        request: &ClaudeInboundRequest,
    ) -> bool {
        let request_id = &request.request_id;
        let previous = self.lock().withdraw(session_id, &request_id.wire);
        if let Some(previous) = previous {
            self.hand_on_withdrawal(session_id, &previous);
        }
        !request_id.withdrawn.is_cancelled()
    }

    /// Takes one request event the daemon's own hooks did not answer, on the session's task. A
    /// withdrawal settles what it withdrew: a tool server's call is canceled, a pending ask's card
    /// settles canceled, and a choice is recorded by the dialogs.
    pub(crate) async fn take_request(
        &self,
        session: &ClaudeRequestSession<'_>,
        event: ClaudeInboundRequestEvent,
    ) {
        let request = match event {
            ClaudeInboundRequestEvent::Cancel { request_id } => {
                // A canceled server call can still be winding down under a reused id.
                session.tool_server_calls.cancel(&request_id);
                self.withdraw(session, &request_id).await;
                return;
            }
            ClaudeInboundRequestEvent::Request(request) => request,
        };
        let ClaudeInboundRequest { request_id, body } = request;
        match body {
            ClaudeInboundRequestBody::CanUseTool(ask) => {
                self.take_tool_ask(session, request_id, ask).await;
            }
            ClaudeInboundRequestBody::HookCallback(callback) => {
                self.take_hook_callback(session, request_id, &callback)
                    .await;
            }
            ClaudeInboundRequestBody::RequestUserDialog(dialog) => {
                let session_id = session.stream.session_id();
                match self.dependencies.routes.lead_run_on(session_id) {
                    Some(run) => {
                        self.dependencies
                            .dialogs
                            .take_dialog(&session.dialog, request_id, &dialog, run)
                            .await;
                    }
                    None => record_unattributed(session, "request_user_dialog", &request_id.wire),
                }
            }
            ClaudeInboundRequestBody::McpMessage(message) => {
                let opening = session.stream.receive_mcp_call(session.live, &message);
                session.tool_server_calls.start(
                    ClaudeToolServerCallContext {
                        session_id: session.stream.session_id(),
                        provider_account_id: session.stream.provider_account_id(),
                        channel: Arc::clone(&session.channel),
                        servers: session.live.tool_servers.clone(),
                        opening,
                    },
                    request_id,
                    message,
                );
            }
            ClaudeInboundRequestBody::Elicitation(form) => {
                self.ask_tool_server_form(session, request_id, form).await;
            }
            ClaudeInboundRequestBody::Unrouted { subtype } => {
                record_unattributed(session, &subtype, &request_id.wire);
            }
        }
    }

    /// Answers the admitted request in its original form. An unsent answer stays
    /// pending. An uncertain write ends the process. Only a confirmed answer can
    /// close a command as refused or install permissions in the live sessions.
    /// Returns a delivery error or [`ProviderRuleNotKeptError`] after a failed save.
    pub(crate) async fn respond(
        &self,
        live: &Arc<LiveClaudeSession>,
        run_id: RunId,
        key: &str,
        response: ProviderRequestAnswer,
    ) -> Result<(), ClaudeRequestAnswerError> {
        let (request_id, held, admission) = self
            .lock()
            .delivery(live.session_id, run_id, key)
            .ok_or_else(|| ClaudeRequestAnswerError::NotHeld {
                request_id: key.to_owned(),
                sent: false,
            })?;
        let windows = &self.dependencies.command_windows;
        let mut edit = None;
        let mut refusal = None;
        let mut unsent = UnsentAnswer::KeepPending;
        let (answer, made_rule) = match (&held, response) {
            (
                HeldRequest::Question(question),
                ProviderRequestAnswer::Question(QuestionReply::Answers(answers)),
            ) => (compose_claude_question_answer(question, &answers), None),
            (HeldRequest::Form(form), ProviderRequestAnswer::Question(reply)) => {
                (compose_elicitation_result(&form.params, &reply), None)
            }
            (HeldRequest::Ask(ask), ProviderRequestAnswer::Permission(answer)) => {
                let answer = ask.native_answer(answer);
                if let ProviderPermissionAnswer::Allow {
                    agent_notes,
                    made_rule,
                    ..
                } = &answer
                {
                    if let Some(grant) = agent_notes {
                        unsent = UnsentAnswer::AgentNote(Arc::clone(grant));
                    } else if let Some(grant) = &ask.mcp_grant {
                        let saving = made_rule.is_some();
                        unsent = UnsentAnswer::Mcp {
                            current: grant.answer_guard(live, saving).await,
                            saving,
                        };
                    }
                }
                let composed =
                    compose_claude_ask_answer(ask, &answer, live.spawn_bound_legs.path_rules())?;
                let id = ask.tool_use_id.as_deref();
                let process = live.process_identity;
                if matches!(answer, ProviderPermissionAnswer::Refuse { .. }) {
                    refusal = windows.begin_refusal(live.session_id, process, id);
                } else {
                    let command = composed
                        .pointer("/updatedInput/command")
                        .and_then(Value::as_str);
                    edit = windows.prepare_approval(live.session_id, process, id, command);
                }
                (composed, made_rule_of(answer))
            }
            (
                HeldRequest::Question(_),
                ProviderRequestAnswer::Question(QuestionReply::Close(_))
                | ProviderRequestAnswer::Permission(_),
            )
            | (HeldRequest::Form(_), ProviderRequestAnswer::Permission(_))
            | (HeldRequest::Ask(_), ProviderRequestAnswer::Question(_))
            | (
                HeldRequest::Plan { .. },
                ProviderRequestAnswer::Question(_) | ProviderRequestAnswer::Permission(_),
            ) => {
                return Err(ClaudeRequestAnswerError::KindMismatch);
            }
        };
        let written = write_answer(
            &self.tables,
            &*live.channel,
            live.session_id,
            &request_id.wire,
            admission,
            &answer,
            unsent,
        )
        .await;
        if let Some(edit) = edit
            && let Err(
                ClaudeRequestAnswerError::Session(_)
                | ClaudeRequestAnswerError::NotHeld { sent: false, .. },
            ) = &written
        {
            edit.unsent();
        }
        written?;
        if let Some(refusal) = refusal {
            refusal.written();
        }
        let Some(made_rule) = made_rule else {
            return Ok(());
        };
        if request_id.withdrawn.is_cancelled() {
            return Err(ClaudeRequestAnswerError::NotHeld {
                request_id: key.to_owned(),
                sent: true,
            });
        }
        self.dependencies
            .answer_rules
            .keep(live, &made_rule)
            .await
            .map_err(|error: ClaudeAnswerRuleError| {
                ProviderRuleNotKeptError::Failed(Box::new(error))
            })?;
        Ok(())
    }

    /// Whether the session holds an ask, a question or a plan open, and a receiver told once the
    /// last one closes; the receiver fails when the session's process ends first. `None` when none
    /// is open.
    pub(crate) fn wait_asks_closed(&self, session_id: SessionId) -> Option<oneshot::Receiver<()>> {
        self.lock().wait_closed(session_id)
    }

    /// How many asks, questions and plans the session holds open, each one a reason it stays
    /// awake.
    pub(crate) fn open_request_count(&self, session_id: SessionId) -> u32 {
        u32::try_from(self.lock().open_count(session_id)).unwrap_or(u32::MAX)
    }

    /// Forgets the requests of a session whose process is gone; each ask or question a service
    /// holds is withdrawn there, since nothing can answer it any more, and every waiter on its
    /// open asks is let go unanswered. A held plan is dropped unreported: its run's end settles it.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        let requests = self.lock().take_session(session_id);
        for pending in requests.into_values() {
            match pending.held {
                HeldRequest::Ask(_) | HeldRequest::Question(_) | HeldRequest::Form(_) => {
                    self.hand_on_withdrawal(session_id, &pending);
                }
                HeldRequest::Plan { .. } => {}
            }
        }
    }

    // Claude Code settled a request itself: an ask it withdrew goes to the approval pipeline, a
    // question or a form to the questions card, a plan to the plan record, and a choice it withdrew
    // is recorded by the dialogs. One not handed on yet is only dropped, so it never reaches its
    // service; a plan whose take still runs is reported by its take.
    async fn withdraw(&self, session: &ClaudeRequestSession<'_>, request_id: &str) {
        let session_id = session.stream.session_id();
        let closed = self.lock().withdraw(session_id, request_id);
        match closed {
            Some(pending) => self.hand_on_withdrawal(session_id, &pending),
            None => {
                self.dependencies
                    .dialogs
                    .withdraw(session_id, request_id)
                    .await;
            }
        }
    }

    fn hand_on_withdrawal(&self, session_id: SessionId, pending: &PendingRequest) {
        if !pending.is_handed_on {
            return;
        }
        let request_id = pending.admission.to_string();
        let kind = pending.held.kind();
        let handed_on: Option<BoxFuture<'static, Result<(), Box<dyn Error + Send + Sync>>>> =
            match pending.held {
                HeldRequest::Ask(_) => self.dependencies.permission_asks.port().cloned().map(
                    |port| -> BoxFuture<'static, _> {
                        Box::pin(async move {
                            port.withdraw_ask(ProviderPermissionAskWithdrawal {
                                session_id,
                                request_id,
                            })
                            .await
                        })
                    },
                ),
                HeldRequest::Question(_) | HeldRequest::Form(_) => {
                    self.dependencies.questions.port().cloned().map(
                        |port| -> BoxFuture<'static, _> {
                            Box::pin(async move {
                                port.withdraw_question(ProviderQuestionWithdrawal {
                                    session_id,
                                    request_id,
                                })
                                .await
                            })
                        },
                    )
                }
                HeldRequest::Plan { plan_id } => {
                    self.dependencies
                        .plans
                        .port()
                        .cloned()
                        .map(|port| -> BoxFuture<'static, _> {
                            Box::pin(async move {
                                port.end_plan_hold(withdrawn_hold_end(session_id, plan_id))
                                    .await
                            })
                        })
                }
            };
        if let Some(handed_on) = handed_on {
            tokio::spawn(async move {
                if let Err(error) = handed_on.await {
                    record_hand_off_failure(session_id, kind, error.as_ref());
                }
            });
        }
    }

    async fn take_hook_callback(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: ClaudeInboundRequestId,
        callback: &ClaudeHookCallback,
    ) {
        let session_id = session.stream.session_id();
        // Read only by the hooks that take the input whole; a turn end's reads its job list alone.
        let read_attributed = || {
            let input = read_input(callback.input.as_deref());
            let run = attribute_claude_request(
                &self.dependencies.routes,
                session_id,
                read_non_empty_string(&input, "agent_id"),
            );
            (input, run)
        };
        match callback.callback_id.as_deref().and_then(RegisteredHook::of) {
            Some(RegisteredHook::ReadJobsAtStop) => {
                self.dependencies.idle_sleep.take_turn_end_jobs(
                    session_id,
                    &session.channel,
                    callback.input.as_deref(),
                );
                self.answer(session, request_id, &Value::Object(Map::new()))
                    .await;
            }
            Some(RegisteredHook::McpToolCheck) => {
                let input = read_input(callback.input.as_deref());
                let server = input
                    .get("mcp_server")
                    .filter(|server| server.get("built_in").and_then(Value::as_bool) != Some(true))
                    .and_then(|server| server.get("name"))
                    .and_then(Value::as_str);
                let input_id = read_non_empty_string(&input, "tool_use_id");
                let agent_id = read_non_empty_string(&input, "agent_id");
                let call_id = callback.tool_use_id.as_deref().or(input_id).filter(|id| {
                    input
                        .get("tool_use_id")
                        .is_none_or(|value| value.is_null() || value.as_str() == Some(*id))
                        && (agent_id.is_some() || input.get("agent_id").is_none_or(Value::is_null))
                });
                let delivered = read_non_empty_string(&input, "tool_name");
                let source = input
                    .get("mcp_server")
                    .and_then(|server| server.get("source"))
                    .and_then(Value::as_str);
                let mode = read_non_empty_string(&input, "permission_mode")
                    .and_then(|word| word.parse().ok())
                    .unwrap_or_else(|| session.live.permission_mode.running());
                if let (Some(id), Some(name)) = (call_id, server)
                    && (name != DAEMON_TOOL_SERVER_NAME || source != Some("sdk"))
                    && agent_id.is_none()
                {
                    session
                        .stream
                        .name_server(session.live, id, name, delivered);
                }
                let (answer, guard) = session
                    .live
                    .mcp_tool_check(server, source, call_id, agent_id, delivered, mode)
                    .await;
                let mut request_id = request_id;
                request_id.tool = guard;
                self.answer(session, request_id, &answer).await;
            }
            Some(RegisteredHook::QuestionBridge) => {
                let (input, run) = read_attributed();
                if input.get("tool_name").and_then(Value::as_str) != Some(CLAUDE_QUESTION_TOOL_NAME)
                {
                    // The matcher uses a normalized name. Trust only our actual SDK server.
                    let daemon = input.get("mcp_server").is_some_and(|server| {
                        server.get("name").and_then(Value::as_str) == Some(DAEMON_TOOL_SERVER_NAME)
                            && server.get("source").and_then(Value::as_str) == Some("sdk")
                    });
                    let answer = if daemon {
                        compose_pre_tool_use_allow(None)
                    } else {
                        Value::Object(Map::new())
                    };
                    self.answer(session, request_id, &answer).await;
                    return;
                }
                let Some(run) = run else {
                    record_unattributed(session, "hook_callback", &request_id.wire);
                    return;
                };
                let tool_input = input
                    .get("tool_input")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                self.ask_question(
                    session,
                    request_id,
                    &run,
                    ClaudeQuestionRoute::Hook,
                    tool_input,
                )
                .await;
            }
            Some(RegisteredHook::PermissionDenied) => {
                let (input, run) = read_attributed();
                // Auto mode refused the call before it ran.
                let input_id = read_non_empty_string(&input, "tool_use_id");
                let windows = &self.dependencies.command_windows;
                if let Some(id) = hooked_call_id(callback, input_id)
                    && let Some(closing) = windows.take_unrun(session_id, &id)
                {
                    windows.close(closing);
                }
                if let (Some(report), Some(run)) = (read_claude_hook_denial(&input), run) {
                    self.dependencies
                        .reviewer
                        .capture(session_id, run.run_id, report);
                }
                self.answer(session, request_id, &Value::Object(Map::new()))
                    .await;
            }
            Some(
                RegisteredHook::ResupplyPlan
                | RegisteredHook::PauseBeforeTool
                | RegisteredHook::PauseAfterBatch
                | RegisteredHook::BackgroundWork
                | RegisteredHook::DeliveryAtPrompt
                | RegisteredHook::DeliveryAfterFailure
                | RegisteredHook::HelperSteerAfterTool
                | RegisteredHook::CaptureAfterTool
                | RegisteredHook::CaptureAfterFailedTool
                | RegisteredHook::HelperSteerAtStop
                | RegisteredHook::HelperCallFailed
                | RegisteredHook::SettingsChanged
                | RegisteredHook::PeerSend,
            )
            | None => record_unattributed(session, "hook_callback", &request_id.wire),
        }
    }

    async fn ask_question(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: ClaudeInboundRequestId,
        run: &ClaudeBoundRun,
        route: ClaudeQuestionRoute,
        input: Map<String, Value>,
    ) {
        let session_id = session.stream.session_id();
        let questions = read_question_prompts(session_id, &input);
        let held = HeldRequest::Question(ClaudeHeldQuestion {
            route,
            input,
            questions: questions.clone(),
        });
        let wire = match route {
            ClaudeQuestionRoute::Ask => "control_request/can_use_tool",
            ClaudeQuestionRoute::Hook => "control_request/hook_callback",
        };
        let admitted = match self
            .admit(session, &request_id, run, None, held, wire)
            .await
        {
            Ok(admitted) => admitted,
            // Its run did not take it, yet Claude Code still waits on it, so the agent is refused.
            Err(AdmitRefusal::Refused) => {
                self.answer(session, request_id, &compose_claude_question_refusal(route))
                    .await;
                return;
            }
            Err(AdmitRefusal::LetGo) => return,
        };
        let question = ProviderQuestion {
            session_id,
            run_id: run.run_id,
            request_id: request_id.wire,
            recovery_request_id: None,
            // The pages themselves contain Claude Code's answer keys (the question texts).
            answer_mapping_digest: Some(
                sidekicks_contracts::canonical_json::digest_canonical_json(&serde_json::json!([
                    DESCRIPTOR.provider_id(),
                    wire
                ]))
                .expect("a provider id and route are canonical JSON strings"),
            ),
            questions,
            is_agent_waiting: true,
            is_tool_server_form: false,
        };
        self.put_on_card(
            session,
            question,
            admitted,
            compose_claude_question_refusal(route),
        )
        .await;
    }

    // Hands an admitted question to the questions card, as `admit` answered it; with no card
    // registered, or once its take failed, Claude Code is answered `refusal` rather than left
    // waiting.
    async fn put_on_card(
        &self,
        session: &ClaudeRequestSession<'_>,
        mut question: ProviderQuestion,
        (admitted, admission, let_go): (&'static str, Uuid, CancellationToken),
        refusal: Value,
    ) {
        let session_id = question.session_id;
        let Some(port) = self.dependencies.questions.port().cloned() else {
            let refused = write_answer(
                &self.tables,
                &*session.channel,
                session_id,
                &question.request_id,
                admission,
                &refusal,
                UnsentAnswer::StopProcess,
            )
            .await;
            if let Err(error) = refused {
                record_hand_off_failure(session_id, admitted, &error);
            }
            return;
        };
        // Taken in its run's turn, its place in the run's line taken before its task runs: asked
        // while the run waits on something else, it waits on the card for the run; withdrawn or
        // ended with its run meanwhile, it is never taken, and once Claude Code let it go its take
        // withdraws it after its record's write.
        let place = QuestionLinePlace::line_up(question.run_id);
        let request_id = std::mem::replace(&mut question.request_id, admission.to_string());
        question.recovery_request_id = Some(request_id.clone());
        let (tables, channel) = (Arc::clone(&self.tables), Arc::clone(&session.channel));
        tokio::spawn(async move {
            let taken = take_question_in_turn(
                port.as_ref(),
                question,
                None,
                place,
                let_go.clone().cancelled_owned(),
            )
            .await;
            let Err(error) = taken else {
                return;
            };
            record_hand_off_failure(session_id, admitted, &error);
            // Withdrawn from the card by its take, so Claude Code is answered `refusal` rather than
            // left waiting on a request no card holds; one Claude Code let go of meanwhile is not
            // answered, since its id may already name a new request.
            if let QuestionTurnError::Take { .. } = error
                && !let_go.is_cancelled()
            {
                let refused = write_answer(
                    &tables,
                    &*channel,
                    session_id,
                    &request_id,
                    admission,
                    &refusal,
                    UnsentAnswer::StopProcess,
                )
                .await;
                if let Err(refused_error) = refused {
                    record_hand_off_failure(session_id, admitted, &refused_error);
                }
            }
        });
    }

    // The service receives a new key only after this run admits
    // the request and only if that admission still owns the pending entry.
    async fn admit(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: &ClaudeInboundRequestId,
        run: &ClaudeBoundRun,
        tool_call_id: Option<&str>,
        held: HeldRequest,
        wire: &str,
    ) -> Result<(&'static str, Uuid, CancellationToken), AdmitRefusal> {
        let session_id = session.stream.session_id();
        let kind = held.kind();
        let (admission, prior) = self.lock().record(session_id, run.run_id, request_id, held);
        if let Some(prior) = prior {
            self.hand_on_withdrawal(session_id, &prior);
        }
        let delivery = InboundDelivery::PermissionAsk {
            binding: DeliveryBinding {
                binding_id: run.binding_id.clone(),
                operation: tool_call_id.map(|correlation_key| DeliveryOperation {
                    correlation_key,
                    is_opening: false,
                }),
            },
        };
        let origin = claude_delivery_origin(Some(session.stream.provider_account_id()), Some(wire));
        let outcome = dispatch_delivery(&*self.dependencies.dispatch, origin, delivery).await;
        let is_admitted = outcome == Some(InboundOutcome::AskAdmitted);
        let mut tables = self.lock();
        let withdrawn = request_id.withdrawn.is_cancelled();
        let request_id = &request_id.wire;
        if is_admitted && !withdrawn {
            return tables
                .mark_handed_on(session_id, request_id, admission)
                .map(|let_go| (kind, admission, let_go))
                .ok_or(AdmitRefusal::LetGo);
        }
        if tables.is_pending(session_id, request_id, admission) {
            tables.close(session_id, request_id);
            if !withdrawn {
                return Err(AdmitRefusal::Refused);
            }
        }
        Err(AdmitRefusal::LetGo)
    }

    // Answers a hook's request on the session's process.
    async fn answer(
        &self,
        session: &ClaudeRequestSession<'_>,
        request_id: ClaudeInboundRequestId,
        answer: &Value,
    ) -> bool {
        answer_claude_request(
            &*session.channel,
            &session.stream.session_id(),
            &session.stream.provider_account_id(),
            request_id,
            answer,
        )
        .await
    }

    fn lock(&self) -> MutexGuard<'_, RequestTables> {
        lock(&self.tables)
    }
}

impl From<ClaudeRequestAnswerError> for DriverError {
    /// An unwritable answer is the session's failure; a rule not kept stays its own error, which
    /// the approval pipeline reads; anything else is the driver's.
    fn from(error: ClaudeRequestAnswerError) -> Self {
        match error {
            ClaudeRequestAnswerError::Session(error) => error.into(),
            ClaudeRequestAnswerError::RuleNotKept(error) => Self::RuleNotKept(error),
            error @ (ClaudeRequestAnswerError::NotHeld { sent: true, .. }
            | ClaudeRequestAnswerError::WriteCut(_)) => Self::from(RequestUnanswered {
                refusal: provider_failure_refusal(
                    &crate::DESCRIPTOR.provider_id(),
                    "Claude Code did not confirm the answer",
                    RefusalCode::ProviderUnavailable,
                    None,
                    error,
                ),
            }),
            error @ (ClaudeRequestAnswerError::NotHeld { sent: false, .. }
            | ClaudeRequestAnswerError::KindMismatch
            | ClaudeRequestAnswerError::Compose(_)) => Self::Internal(Box::new(error)),
        }
    }
}

/// The run a request or a block belongs to: the helper's child run by its `agent_id`, else the
/// lead's; `None` for a helper with no child run, or a session no run holds.
pub(crate) fn attribute_claude_request(
    routes: &ClaudeRunRoutes,
    session_id: SessionId,
    agent_id: Option<&str>,
) -> Option<ClaudeBoundRun> {
    let Some(agent_id) = agent_id.filter(|id| !id.is_empty()) else {
        return routes.lead_run_on(session_id);
    };
    let (run_id, route) = routes.child_route_for(session_id, agent_id)?;
    Some(ClaudeBoundRun {
        run_id,
        binding_id: route.binding_id,
    })
}

// The rule an ask's answer made, kept once the answer went.
fn made_rule_of(answer: ProviderPermissionAnswer) -> Option<ProviderAnswerRule> {
    match answer {
        ProviderPermissionAnswer::Allow { made_rule, .. }
        | ProviderPermissionAnswer::Refuse { made_rule, .. } => made_rule,
    }
}

// A request's relayed input as an object; any other JSON reads as none.
fn read_input(input: Option<&RawValue>) -> Map<String, Value> {
    input
        .and_then(|input| serde_json::from_str::<Map<String, Value>>(input.get()).ok())
        .unwrap_or_default()
}

fn record_hand_off_failure(session_id: SessionId, kind: &str, error: &(dyn Error + 'static)) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: None,
        kind: DriverDiagnosticKind::DeliveryDispatchFailed,
        raw_wire_type: None,
        disposition_reason: describe_error(error),
        details: Map::from_iter([
            ("deliveryKind".to_owned(), Value::from(kind)),
            ("sessionId".to_owned(), Value::from(session_id.to_string())),
        ]),
    });
}

// A request with no run to hold, or of a kind the daemon does not answer, stays pending at Claude
// Code; the record says so.
fn record_unattributed(session: &ClaudeRequestSession<'_>, subtype: &str, request_id: &str) {
    let request_id = sidekicks_provider::driver::diagnostics::bound_diagnostic_token(request_id);
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(session.stream.provider_account_id()),
        kind: DriverDiagnosticKind::UnmappedWireKind,
        raw_wire_type: Some(format!("control_request/{subtype}")),
        disposition_reason: "a request Claude Code holds no daemon run on, or of a kind the \
                             daemon does not answer, is left pending at the provider"
            .to_owned(),
        details: Map::from_iter([
            (
                "sessionId".to_owned(),
                Value::from(session.stream.session_id().to_string()),
            ),
            ("requestId".to_owned(), Value::from(request_id)),
        ]),
    });
}

#[cfg(test)]
mod tests;
