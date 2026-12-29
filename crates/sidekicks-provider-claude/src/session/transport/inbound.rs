//! The control frames a Claude Code process writes: the requests it sends the daemon and waits on,
//! its withdrawal of one, and its answers to the daemon's own requests. Each is read into structs
//! that name only the members read, the members relayed unread kept as raw JSON, so a frame nested
//! at any depth reads; a request is read by its `subtype` first, then by that subtype's own struct.
//! A malformed or unsupported request with an id receives a native error under that id.

use std::sync::{Arc, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_json::value::RawValue;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics, bound_diagnostic_token,
    emit_driver_diagnostic,
};
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use sidekicks_provider::port::permission_ask::AgentNoteGrant;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::DESCRIPTOR;
use crate::capability_probe::UNSUPPORTED_REQUEST;
use crate::event_normalizer::CLAUDE_PLAN_EXIT_TOOL_NAME;
use crate::hooks::registration::ClaudeHookCallback as RegisteredHook;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::control::ClaudePermissionMode;

pub(crate) mod notes;

/// What arrives on a process's request stream: a request, or Claude Code withdrawing one. It
/// crosses from the process's reader to the session's task by value, the reader never waiting.
#[derive(Debug)]
pub(crate) enum ClaudeInboundRequestEvent {
    /// A request the process waits on.
    Request(ClaudeInboundRequest),
    /// The process withdrew the request `request_id`.
    Cancel {
        /// The withdrawn request's id.
        request_id: String,
    },
}

/// One occurrence of a wire id. Clones share the reader's withdrawal signal through delivery.
#[derive(Clone)]
pub(crate) struct ClaudeInboundRequestId {
    /// The unchanged id the process expects back.
    pub(crate) wire: String,
    /// Set as soon as the reader observes withdrawal, replacement or process exit.
    pub(crate) withdrawn: CancellationToken,
    /// The failure the writer selected for this occurrence before sending its reply.
    pub(crate) failure: Arc<OnceLock<ClaudeInboundError>>,
    /// The exact hook answer the process can acknowledge for this occurrence.
    pub(crate) notes: notes::ClaudeNoteEcho,
    /// Set only for an automatic answer to a note request.
    pub(crate) agent_notes: Option<Arc<AgentNoteGrant>>,
    /// A held tool approval can expire while its reply waits for stdin.
    pub(crate) tool: Option<ClaudeControlGuard>,
}

impl PartialEq for ClaudeInboundRequestId {
    fn eq(&self, other: &Self) -> bool {
        self.wire == other.wire
            && self.withdrawn == other.withdrawn
            && self.agent_notes == other.agent_notes
            && match (&self.tool, &other.tool) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for ClaudeInboundRequestId {}

impl std::fmt::Debug for ClaudeInboundRequestId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClaudeInboundRequestId")
            .field("wire", &self.wire)
            .finish_non_exhaustive()
    }
}

impl ClaudeInboundRequestId {
    /// Starts tracking one request at the point it is read.
    pub(crate) fn new(wire: String) -> Self {
        Self::held(wire, CancellationToken::new())
    }

    /// Answers an existing admission under its original withdrawal token.
    pub(crate) fn held(wire: String, withdrawn: CancellationToken) -> Self {
        Self {
            wire,
            withdrawn,
            failure: Arc::default(),
            notes: notes::ClaudeNoteEcho::default(),
            agent_notes: None,
            tool: None,
        }
    }
}

/// One request Claude Code sent, under the id its answer goes back with; untrusted.
#[derive(Debug)]
pub(crate) struct ClaudeInboundRequest {
    /// The id the answer goes back under.
    pub(crate) request_id: ClaudeInboundRequestId,
    /// What it asks.
    pub(crate) body: ClaudeInboundRequestBody,
}

/// What a request asks, by its subtype.
#[derive(Debug)]
pub(crate) enum ClaudeInboundRequestBody {
    /// Whether a tool call may run.
    CanUseTool(Box<ClaudeToolUseAsk>),
    /// One of the daemon's own hooks fired.
    HookCallback(ClaudeHookCallback),
    /// A choice Claude Code asks the person.
    RequestUserDialog(ClaudeUserDialog),
    /// A message for a tool server the daemon hosts in-process, answered with a
    /// [`ClaudeMcpMessageAnswer`].
    McpMessage(ClaudeMcpMessage),
    /// A form a tool server Claude Code connects to itself asks the person to fill in.
    Elicitation(ClaudeElicitation),
    /// A request for which only a negative answer is valid.
    Rejected(ClaudeInboundError),
}

/// A reply to a request from Claude Code, preserving its native error branch.
pub(crate) type ClaudeInboundAnswer = Result<Box<RawValue>, ClaudeInboundError>;

/// Serialize a successful payload without adding a second layer of JSON.
pub(crate) fn raw_answer(answer: &impl Serialize) -> Box<RawValue> {
    serde_json::value::to_raw_value(answer)
        .expect("an answer the daemon composes always serializes")
}

/// Only an unknown subtype establishes an unsupported control. A malformed known
/// request or a callback the host cannot supply is an ordinary control error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeInboundError {
    /// The provider asked for a control the host does not recognize.
    Unsupported(String),
    /// The request lacks its required fields.
    Malformed,
    /// No callback is available on this process.
    Unavailable,
}

impl ClaudeInboundError {
    /// Match the writer's response after the same bounded reading as every other reply.
    pub(crate) fn echoed(&self, outcome: &ClaudeControlOutcome) -> bool {
        let ClaudeControlOutcome::Refused { error, error_code } = outcome else {
            return false;
        };
        let (words, code) = self.detail();
        code == error_code.as_deref()
            && read_provider_words(&words).is_some_and(|expected| expected.as_str() == error)
    }

    /// The bounded failure description and optional code echoed to Claude Code.
    pub(crate) fn detail(&self) -> (String, Option<&'static str>) {
        match self {
            Self::Unsupported(subtype) => (
                format!("Unsupported control request subtype: {subtype}"),
                Some(UNSUPPORTED_REQUEST),
            ),
            Self::Malformed => ("Malformed control request".to_owned(), None),
            Self::Unavailable => ("Control callback unavailable".to_owned(), None),
        }
    }
}

/// The original server name on a tool call, independent of the delivered tool name.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeAskServer {
    /// The provider's name of the server.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) name: Option<String>,
    /// The source of this specific tool, including SDK and native entries of the same name.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) source: Option<String>,
}

/// The members of a `can_use_tool` request a tool ask reads.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeToolUseAsk {
    /// The tool.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) tool_name: Option<String>,
    /// The original MCP server when this ask names one.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) mcp_server: Option<ClaudeAskServer>,
    /// The call's input, relayed as sent unless it is a plan.
    #[serde(default)]
    pub(crate) input: Option<Box<RawValue>>,
    /// A plan's input, read once for replay detection and delivery.
    #[serde(skip)]
    pub(crate) plan: Option<Box<ClaudePlanInput>>,
    /// The call's id.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) tool_use_id: Option<String>,
    /// The helper that asks, absent for the lead.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) agent_id: Option<String>,
    /// The ask's own words, where Claude Code wrote any.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) title: Option<String>,
    /// The ask's description, where Claude Code wrote one.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) description: Option<String>,
    /// The provider's proposed permission changes, relayed only for a command the person grants.
    #[serde(default)]
    pub(crate) permission_suggestions: Option<Box<RawValue>>,
    /// Whether Claude Code's own safety check flagged the call, so no standing allow answers it.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) suppress_always_allow_rule: Option<bool>,
    /// What raised the ask, in Claude Code's word: `rule` for one of its ask rules.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) decision_reason_type: Option<String>,
}

/// The fields Claude Code adds to a request to leave plan mode.
#[derive(Debug, Default, Deserialize, Serialize)]
pub(crate) struct ClaudePlanInput {
    /// The proposed markdown.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) plan: Option<String>,
    /// The provider's path beside the plan.
    #[serde(default, rename = "planFilePath", deserialize_with = "read_lenient")]
    pub(crate) plan_file_path: Option<String>,
}

/// The members of a `hook_callback` request the daemon's hooks read.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeHookCallback {
    /// The callback id the hook was registered under.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) callback_id: Option<String>,
    /// The call the hook fired for.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) tool_use_id: Option<String>,
    /// The hook's input, relayed as sent.
    #[serde(default)]
    pub(crate) input: Option<Box<RawValue>>,
}

/// The members of a `request_user_dialog` request.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeUserDialog {
    /// Which choice it asks, one of the kinds `initialize` declared.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) dialog_kind: Option<String>,
    /// What the choice shows, relayed as sent.
    #[serde(default)]
    pub(crate) payload: Option<Box<RawValue>>,
}

/// The members of an `mcp_message` request.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeMcpMessage {
    /// Unlike the outer request lifetime, this ends only on an explicit cancellation or replay.
    #[serde(skip)]
    pub(crate) withdrawal: CancellationToken,
    /// The server, as `initialize` or `mcp_set_servers` named it.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) server_name: Option<String>,
    /// The JSON-RPC message for it, relayed as sent.
    #[serde(default)]
    pub(crate) message: Option<Box<RawValue>>,
}

/// The members of an `elicitation` request: the asking server's own form, its schema relayed as
/// the server sent it.
#[derive(Debug, Deserialize)]
pub(crate) struct ClaudeElicitation {
    /// The server, as Claude Code's configuration names it.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) mcp_server_name: Option<String>,
    /// What the server asks.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) message: Option<String>,
    /// `form` or `url`, as the server sent it.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) mode: Option<String>,
    /// Where the person completes a URL elicitation.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) url: Option<String>,
    /// The form's fields, the server's `requestedSchema` as sent.
    #[serde(default)]
    pub(crate) requested_schema: Option<Box<RawValue>>,
    /// The fields' names in the order the server listed them.
    #[serde(default, deserialize_with = "read_lenient")]
    pub(crate) property_order: Option<LenientList<String>>,
}

/// The success an `mcp_message` request is answered with: the server's JSON-RPC reply.
#[derive(Debug, Serialize)]
pub(crate) struct ClaudeMcpMessageAnswer {
    /// The reply, relayed as the server wrote it.
    pub(crate) mcp_response: Box<RawValue>,
}

/// One answer Claude Code sent to a control request of the daemon's.
#[derive(Debug)]
pub(crate) struct ClaudeControlResponse {
    /// The id the request was written under, as sent.
    pub(crate) request_id: String,
    /// The answer.
    pub(crate) outcome: ClaudeControlOutcome,
}

/// A control request's answer. A malformed reply proves neither success nor refusal.
#[derive(Debug)]
pub(crate) enum ClaudeControlOutcome {
    /// The request was carried out.
    Success(ClaudeControlAnswer),
    /// The response names our request but does not report a recognized outcome.
    Malformed,
    /// A refusal. Only the exact code can establish that the control is unsupported.
    Refused {
        /// Claude Code's words.
        error: String,
        /// The native reason when supplied.
        error_code: Option<String>,
    },
}

/// A successful control answer: its payload, and the dialogs the process still waits on.
#[derive(Debug, Default)]
pub(crate) struct ClaudeControlAnswer {
    /// The answer's payload, relayed as sent.
    pub(crate) response: Option<Box<RawValue>>,
    /// The ids of the dialogs the process is still blocked on, where the answer lists them.
    pub(crate) pending_user_dialog_requests: Option<Vec<String>>,
    /// Position of the session's permission watch when the reader received this answer.
    pub(crate) permission_reports: Option<watch::Receiver<Option<ClaudePermissionMode>>>,
}

#[derive(Deserialize)]
struct ControlRequestFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    request_id: Option<String>,
    #[serde(default)]
    request: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct RequestSubtype {
    #[serde(default, deserialize_with = "read_lenient")]
    subtype: Option<String>,
}

#[derive(Deserialize)]
struct ControlCancelFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct ControlResponseFrame {
    #[serde(default, deserialize_with = "read_lenient")]
    response: Option<ControlResponseBody>,
}

#[derive(Deserialize)]
struct ControlResponseBody {
    #[serde(default, deserialize_with = "read_lenient")]
    subtype: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    request_id: Option<String>,
    #[serde(default)]
    response: Option<Box<RawValue>>,
    #[serde(default)]
    error: Option<Box<RawValue>>,
    #[serde(default)]
    error_code: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "read_lenient")]
    pending_user_dialog_requests: Option<LenientList<PendingRequest>>,
}

#[derive(Deserialize)]
struct PendingRequest {
    #[serde(default, deserialize_with = "read_lenient")]
    request_id: Option<String>,
}

lenient_object!(
    ClaudeAskServer,
    ClaudeToolUseAsk,
    ClaudePlanInput,
    ClaudeHookCallback,
    ClaudeUserDialog,
    ClaudeMcpMessage,
    ClaudeElicitation,
    ControlRequestFrame,
    RequestSubtype,
    ControlCancelFrame,
    ControlResponseFrame,
    ControlResponseBody,
    PendingRequest,
);

/// Reads one process's control frames, recording each it cannot take, and each request subtype
/// it does not know once per subtype for the process's life.
pub(crate) struct ClaudeControlFrameReader {
    account: ClaudeProcessAccount,
    provider_session_id: String,
    once_reported: OnceReportedDiagnostics,
}

impl ClaudeControlResponse {
    /// Decodes a routed control response without recording diagnostics. A missing id leaves the
    /// answer unassignable, while a malformed outcome still belongs to its request.
    pub(super) fn read(frame: &str) -> Option<Self> {
        let (body, request_id) = read_object::<ControlResponseFrame>(frame)
            .and_then(|frame| frame.response)
            .and_then(|mut body| body.request_id.take().map(|request_id| (body, request_id)))?;
        // An error of the wrong type must not disappear from a contradictory success.
        let error = body
            .error
            .map(|raw| serde_json::from_str::<String>(raw.get()));
        let outcome = match (body.subtype.as_deref(), error) {
            (Some("error"), Some(Ok(error))) => ClaudeControlOutcome::Refused {
                error: read_provider_words(&error)
                    .map_or_default(|words| words.as_str().to_owned()),
                error_code: body
                    .error_code
                    .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
                    .filter(|code| {
                        !code.is_empty() && bound_diagnostic_token(code) == code.as_str()
                    }),
            },
            (Some("success"), None) if body.error_code.is_none() => {
                ClaudeControlOutcome::Success(ClaudeControlAnswer {
                    response: body.response,
                    permission_reports: None,
                    pending_user_dialog_requests: body.pending_user_dialog_requests.map(
                        |pending| {
                            pending
                                .0
                                .into_iter()
                                .filter_map(|entry| entry.request_id)
                                .collect()
                        },
                    ),
                })
            }
            _ => ClaudeControlOutcome::Malformed,
        };
        Some(Self {
            request_id,
            outcome,
        })
    }
}

impl ClaudeControlFrameReader {
    /// A reader for the process running `provider_session_id` on `account`, its diagnostics naming
    /// the account as it is at each one; empty for a short read that names no account.
    pub(crate) fn new(account: ClaudeProcessAccount, provider_session_id: String) -> Self {
        Self {
            account,
            provider_session_id,
            once_reported: OnceReportedDiagnostics::default(),
        }
    }

    /// A request with no usable id cannot be answered.
    pub(crate) fn read_request(&mut self, frame: &str) -> Option<ClaudeInboundRequestEvent> {
        let (request_id, request) = read_object::<ControlRequestFrame>(frame)
            .map_or_default(|frame| (frame.request_id, frame.request));
        let subtype = request
            .as_deref()
            .and_then(|request| read_object::<RequestSubtype>(request.get()))
            .and_then(|request| request.subtype);
        // The SDK leaves these controls to the machine hosting the remote tools.
        if matches!(
            subtype.as_deref(),
            Some(
                "remote_tool_call"
                    | "remote_plumbing_call"
                    | "remote_tools_probe"
                    | "remote_tools_reannounce"
            )
        ) {
            return None;
        }
        let Some(request_id) = request_id.filter(|id| !id.trim().is_empty()) else {
            self.report_malformed("control_request");
            return None;
        };
        let body = subtype
            .filter(|name| !name.trim().is_empty())
            .zip(request)
            .and_then(|(subtype, request)| self.read_request_body(&subtype, &request))
            .unwrap_or_else(|| {
                self.report_malformed("control_request");
                ClaudeInboundRequestBody::Rejected(ClaudeInboundError::Malformed)
            });
        Some(ClaudeInboundRequestEvent::Request(ClaudeInboundRequest {
            request_id: ClaudeInboundRequestId::new(request_id),
            body,
        }))
    }

    fn read_request_body(
        &mut self,
        subtype: &str,
        request: &RawValue,
    ) -> Option<ClaudeInboundRequestBody> {
        let body = match subtype {
            "can_use_tool" => read_body(request, |mut ask: ClaudeToolUseAsk| {
                if ask.tool_name.as_deref() == Some(CLAUDE_PLAN_EXIT_TOOL_NAME) {
                    ask.plan = ask
                        .input
                        .take()
                        .and_then(|input| read_object::<ClaudePlanInput>(input.get()))
                        .map(Box::new);
                }
                ClaudeInboundRequestBody::CanUseTool(Box::new(ask))
            }),
            "hook_callback" => read_body(request, ClaudeInboundRequestBody::HookCallback),
            "request_user_dialog" => {
                read_body(request, ClaudeInboundRequestBody::RequestUserDialog)
            }
            "mcp_message" => read_body(request, ClaudeInboundRequestBody::McpMessage),
            "elicitation" => read_body(request, ClaudeInboundRequestBody::Elicitation),
            _ => {
                let cleaned = read_provider_words(subtype)?;
                let subtype = bound_diagnostic_token(cleaned.as_str());
                self.once_reported.report(&self.record(
                    DriverDiagnosticKind::UnmappedWireKind,
                    format!("control_request/{subtype}"),
                    "an unsupported control request was refused",
                ));
                Some(ClaudeInboundRequestBody::Rejected(
                    ClaudeInboundError::Unsupported(subtype.to_owned()),
                ))
            }
        }?;
        // The subtype is known. Keep invalid required fields distinct from a missing
        // callback. Never settle an undeclared dialog on another client's behalf.
        let named = |value: &Option<String>| value.as_ref().is_some_and(|v| !v.trim().is_empty());
        let object = |value: &Option<Box<RawValue>>| {
            value.as_ref().is_some_and(|v| v.get().starts_with('{'))
        };
        match &body {
            ClaudeInboundRequestBody::HookCallback(hook) => {
                if !named(&hook.callback_id) || !object(&hook.input) {
                    return None;
                }
                if hook
                    .callback_id
                    .as_deref()
                    .and_then(RegisteredHook::of)
                    .is_none()
                {
                    return Some(ClaudeInboundRequestBody::Rejected(
                        ClaudeInboundError::Unavailable,
                    ));
                }
            }
            ClaudeInboundRequestBody::CanUseTool(ask)
                if !named(&ask.tool_name) || (ask.plan.is_none() && !object(&ask.input)) =>
            {
                return None;
            }
            ClaudeInboundRequestBody::McpMessage(message)
                if !named(&message.server_name) || !object(&message.message) =>
            {
                return None;
            }
            ClaudeInboundRequestBody::Elicitation(form)
                if !named(&form.mcp_server_name) || form.message.is_none() =>
            {
                return None;
            }
            ClaudeInboundRequestBody::CanUseTool(_)
            | ClaudeInboundRequestBody::McpMessage(_)
            | ClaudeInboundRequestBody::Elicitation(_)
            | ClaudeInboundRequestBody::RequestUserDialog(_)
            | ClaudeInboundRequestBody::Rejected(_) => {}
        }
        Some(body)
    }

    /// Reads a `control_cancel_request` frame's text; `None`, recorded, when it names no id.
    pub(crate) fn read_cancel(&mut self, frame: &str) -> Option<ClaudeInboundRequestEvent> {
        if let Some(request_id) =
            read_object::<ControlCancelFrame>(frame).and_then(|frame| frame.request_id)
        {
            return Some(ClaudeInboundRequestEvent::Cancel { request_id });
        }
        self.report_malformed("control_cancel_request");
        None
    }

    /// Reads a `control_response` frame's text; `None`, recorded, when it names no request id.
    pub(crate) fn read_response(&mut self, frame: &str) -> Option<ClaudeControlResponse> {
        let Some(answer) = ClaudeControlResponse::read(frame) else {
            self.report_malformed("control_response");
            return None;
        };
        if matches!(answer.outcome, ClaudeControlOutcome::Malformed) {
            emit_driver_diagnostic(&self.record(
                DriverDiagnosticKind::ControlFrameMalformed,
                "control_response".to_owned(),
                "a control response did not identify a valid outcome",
            ));
        }
        Some(answer)
    }

    /// Records an answer for an id this process never issued, which says the process is broken.
    pub(crate) fn report_unissued_answer(&self) {
        emit_driver_diagnostic(&self.record(
            DriverDiagnosticKind::ControlFrameMalformed,
            "control_response".to_owned(),
            "an answer for a control request id this process never issued was dropped",
        ));
    }

    fn report_malformed(&self, raw_wire_type: &str) {
        emit_driver_diagnostic(&self.record(
            DriverDiagnosticKind::ControlFrameMalformed,
            raw_wire_type.to_owned(),
            "a control frame with no request id or subtype was dropped",
        ));
    }

    fn record(
        &self,
        kind: DriverDiagnosticKind,
        raw_wire_type: String,
        disposition_reason: &str,
    ) -> DriverDiagnosticRecord {
        let mut details = Map::new();
        details.insert(
            "providerSessionId".to_owned(),
            self.provider_session_id.clone().into(),
        );
        DriverDiagnosticRecord {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: self.account.read(),
            kind,
            raw_wire_type: Some(raw_wire_type),
            disposition_reason: disposition_reason.to_owned(),
            details,
        }
    }
}

// A request's own struct, read from its whole `request` member.
fn read_body<Body: Lenient>(
    request: &RawValue,
    arm: impl FnOnce(Body) -> ClaudeInboundRequestBody,
) -> Option<ClaudeInboundRequestBody> {
    read_object::<Body>(request.get()).map(arm)
}

/// Reads exactly one provider object, excluding positional arrays accepted by serde structs.
pub(crate) fn read_object<Shape: Lenient>(text: &str) -> Option<Shape> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    Shape::read(&mut deserializer)
        .ok()
        .flatten()
        .filter(|_| deserializer.end().is_ok())
}
