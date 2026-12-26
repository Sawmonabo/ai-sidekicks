//! The requests the Codex service sends the daemon: which methods are routed to a person or the
//! callback-tool host, how each ask is classified and answered in its own method's shape, the
//! token refresh a refresher answers and its one refusal, the `-32601` every other method gets,
//! and the turn a routed ask names.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};
use sidekicks_contracts::jsonrpc::error_code::JsonRpcErrorCode;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::mcp::elicitation_form::compose_elicitation_result;
use sidekicks_provider::port::question::QuestionReply;
use sidekicks_std::text_cut::cut_to_code_points;
use tokio_util::sync::CancellationToken;

use crate::account::auth_file::CodexAuthTokens;
use crate::account::token_refresh::CredentialObservation;
use crate::app_server_protocol::{
    ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD, ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD,
    ITEM_PERMISSIONS_REQUEST_APPROVAL_METHOD, ITEM_TOOL_CALL_METHOD,
    ITEM_TOOL_REQUEST_USER_INPUT_METHOD, MCP_SERVER_ELICITATION_REQUEST_METHOD,
    SERVER_REQUEST_METHODS,
};
use crate::delivery::question_answers::compose_codex_user_input_answers;
use crate::event_normalizer::is_codex_tool_call_approval_elicitation;

/// The refusal reason that stands in for an answer larger than the service takes, past which it
/// would close the socket: the answer is refused, never cut, since a cut tool output reads as
/// whole.
pub(crate) const CODEX_OUTBOUND_ANSWER_TOO_LARGE_REASON: &str = "The daemon composed an answer \
     larger than this transport will send; refusing rather than delivering a truncated result.";

/// The JSON-RPC code of a refused token refresh: the first of the server-error range, since no
/// standard code says a renewal failed.
const CODEX_TOKEN_REFRESH_REFUSED_CODE: i64 = -32_000;

/// The most code points of a turn id a routed ask names that the daemon resolves or records, the
/// same bound as a tool call's id, the same kind of opaque handle.
const CODEX_ROUTED_ASK_TURN_ID_MAX_CODE_POINTS: usize = 256;

/// Who answers a routed ask: the callback-tool host, the approvals, or the questions card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexAskKind {
    /// A daemon tool's call, answered by the callback-tool host.
    CallbackTool,
    /// An approval, answered on the approvals card.
    Approval,
    /// A question, answered on the questions card.
    Question,
}

/// A server request the daemon routes to a person or the callback-tool host, by its method. A
/// token refresh goes to the connection's [`CodexTokenRefresher`] where it has one; every other
/// method, including `attestation/generate`, and a token refresh on a
/// connection with no refresher, is answered `-32601` through [`compose_unrouted_request_error`].
/// A refusal answers `decline`, never `cancel`, which would interrupt the turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexRoutedMethod {
    /// `item/tool/call`: a daemon tool's call.
    ToolCall,
    /// `item/commandExecution/requestApproval`.
    CommandExecutionApproval,
    /// `item/fileChange/requestApproval`.
    FileChangeApproval,
    /// `item/permissions/requestApproval`, which has no decline: its refusal is an empty grant.
    PermissionsApproval,
    /// `item/tool/requestUserInput`: a question, answered with its answers.
    UserInputRequest,
    /// `mcpServer/elicitation/request`: Codex's own approval of a tool-server call, or a tool
    /// server's question.
    ElicitationRequest,
}

/// What answers a service's token refresh with the tokens of the login it runs on.
pub(crate) trait CodexTokenRefresher: Send + Sync {
    /// Read the current login before the reader can accept a later login's
    /// answer. The future renews only that login, or yields a plain refusal.
    fn refresh_tokens(
        self: Arc<Self>,
        previous_workspace: Option<&str>,
    ) -> BoxFuture<'static, Option<CodexRefresh>>;
}

/// A refresh reply keeps its login held until delivery succeeds or is abandoned.
pub(crate) struct CodexRefresh {
    /// The renewed tokens, or a refusal before a separate login.
    pub(crate) tokens: Option<CodexAuthTokens>,
    /// Retirement of the primary connection also cancels a detached reply.
    pub(crate) disconnected: CancellationToken,
    /// Removing the account revokes a prepared reply even before the socket closes.
    pub(crate) withdrawn: CancellationToken,
    /// A newer home reading invalidates this result while the socket is busy.
    pub(crate) observation: Arc<CredentialObservation>,
    /// Commit the renewal or begin the previous login only after the reply was sent.
    pub(crate) delivered: Box<dyn FnOnce() + Send>,
}

/// Why a routed ask was never decided, so it answers its method's refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CodexUnadjudicatedAsk<'detail> {
    /// The daemon bound no responder.
    NoResponder,
    /// The responder failed; `detail` is its failure, bounded by the caller.
    ResponderFailed {
        /// The failure, in words.
        detail: &'detail str,
    },
}

/// The daemon's answer to one routed ask.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexServerRequestAnswer {
    /// Allowed, kept for the rest of the conversation where `is_for_session`.
    Allow {
        /// Whether the allow holds for the rest of the conversation.
        is_for_session: bool,
        /// Data the daemon supplies, read by the methods whose answer carries it: a tool call's
        /// `contentItems`, a granted permission profile under `permissions`, or an elicitation's
        /// content.
        payload: Option<Map<String, Value>>,
    },
    /// Refused, with the reason the methods that carry one send.
    Refuse {
        /// Why, in words.
        reason: String,
    },
    /// A question replied to on the questions card: its answers, one per question in order, or a
    /// tool server's form closed unanswered.
    Replied {
        /// The person's reply.
        reply: QuestionReply,
    },
}

/// Runs once after a successful write with the exact result sent on that connection.
pub(crate) type CodexAnswerSent = Box<dyn FnOnce(Value) + Send>;

/// What a responder did with one ask: answered it now, or held it for the person, who answers it
/// later by its request id; a held ask stays pending at the service until then.
pub(crate) enum CodexServerRequestDecision {
    /// Answered now.
    Answer {
        /// The intended answer, before the transport checks its size.
        answer: CodexServerRequestAnswer,
        /// The observer of the result actually sent.
        on_sent: Option<CodexAnswerSent>,
    },
    /// Held for the person.
    Held {
        /// Runs once the connection holds the ask, so an answer the daemon reaches at once finds
        /// it held; a connection that closed first runs none.
        on_held: Option<Box<dyn FnOnce() + Send>>,
        /// Remains attached to this ask through failed writes.
        on_sent: Option<CodexAnswerSent>,
    },
}

/// One routed ask as the daemon's responder sees it.
#[derive(Debug)]
pub(crate) struct CodexInboundServerRequest {
    /// The delivery key accepted by the original connection for an answer.
    pub(crate) request_id: String,
    /// The service's id, used only to recognize a question after reconnecting.
    pub(crate) wire_id: JsonRpcId,
    /// The routed method.
    pub(crate) method: CodexRoutedMethod,
    /// Who answers it.
    pub(crate) ask_kind: CodexAskKind,
    /// The ask's params as the service sent them, untrusted, `null` when it sent none.
    pub(crate) params: Box<RawValue>,
}

/// The port the daemon binds to answer routed asks. With none bound every routed ask answers its
/// own refusal.
pub(crate) trait CodexServerRequestResponder: Send + Sync {
    /// Answers or holds one ask; a failure leaves the ask undecided, so it is refused. Called on
    /// the connection's reader in arrival order, so whatever it does before it returns happens
    /// between the frames around the ask; the future it returns is awaited off the reader.
    fn answer(
        &self,
        request: CodexInboundServerRequest,
    ) -> BoxFuture<'static, Result<CodexServerRequestDecision, DriverError>>;
}

/// The turn a routed ask names. An over-long id is never resolved, since a cut prefix could match
/// a shorter live turn, but is recorded cut, since no id would read as an ask that named none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexRoutedAskTurnId {
    /// The ask named no turn.
    Absent,
    /// The id as sent, usable for a route lookup.
    Resolvable(String),
    /// An id past the bound, cut to it for a record.
    Unresolvable {
        /// The id cut to the bound.
        recorded: String,
    },
}

// The one member of a routed ask's params the turn reading reads.
#[derive(Deserialize)]
struct RoutedAskParams {
    #[serde(rename = "turnId")]
    turn_id: Option<String>,
}

/// The run an ask belongs to and the binding its permission ask is delivered on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexAskOwner {
    /// The run.
    pub(crate) run_id: RunId,
    /// The binding the run's deliveries go on.
    pub(crate) binding_id: RuntimeBindingId,
}

/// How one routed ask was attributed to a run: by its helper's child run or its named turn, by
/// the session's sole active run when it named no usable turn, or refused when its named turn
/// cannot be resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexRoutedAskAttribution {
    /// The ask's own child run or turn named its run.
    Attributed {
        /// The run and binding.
        owner: CodexAskOwner,
    },
    /// No usable turn was named; the session's sole active run, if one, takes it.
    Unattributed {
        /// The sole active run and its binding, or `None`.
        owner: Option<CodexAskOwner>,
    },
    /// The named turn cannot be resolved, so the ask is refused.
    Refused {
        /// The refusal reason.
        reason: String,
    },
}

impl CodexRoutedMethod {
    /// The routed method `method` names, or `None` for a method the daemon answers `-32601`.
    pub(crate) fn from_method(method: &str) -> Option<Self> {
        match method {
            ITEM_TOOL_CALL_METHOD => Some(Self::ToolCall),
            ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD => Some(Self::CommandExecutionApproval),
            ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD => Some(Self::FileChangeApproval),
            ITEM_PERMISSIONS_REQUEST_APPROVAL_METHOD => Some(Self::PermissionsApproval),
            ITEM_TOOL_REQUEST_USER_INPUT_METHOD => Some(Self::UserInputRequest),
            MCP_SERVER_ELICITATION_REQUEST_METHOD => Some(Self::ElicitationRequest),
            _ => None,
        }
    }

    /// The method as Codex's wire spells it.
    pub(crate) const fn method(self) -> &'static str {
        match self {
            Self::ToolCall => ITEM_TOOL_CALL_METHOD,
            Self::CommandExecutionApproval => ITEM_COMMAND_EXECUTION_REQUEST_APPROVAL_METHOD,
            Self::FileChangeApproval => ITEM_FILE_CHANGE_REQUEST_APPROVAL_METHOD,
            Self::PermissionsApproval => ITEM_PERMISSIONS_REQUEST_APPROVAL_METHOD,
            Self::UserInputRequest => ITEM_TOOL_REQUEST_USER_INPUT_METHOD,
            Self::ElicitationRequest => MCP_SERVER_ELICITATION_REQUEST_METHOD,
        }
    }

    /// Who answers one ask of this method, from its untrusted `params`: an elicitation is an
    /// approval only when it is Codex's own approval of a tool-server call.
    pub(crate) fn classify_ask(self, params: &RawValue) -> CodexAskKind {
        match self {
            Self::ToolCall => CodexAskKind::CallbackTool,
            Self::CommandExecutionApproval
            | Self::FileChangeApproval
            | Self::PermissionsApproval => CodexAskKind::Approval,
            Self::UserInputRequest => CodexAskKind::Question,
            Self::ElicitationRequest => {
                if is_codex_tool_call_approval_elicitation(params.get().as_bytes()) {
                    CodexAskKind::Approval
                } else {
                    CodexAskKind::Question
                }
            }
        }
    }

    /// The refusal this method's ask answers, carrying `reason` where the method has a place for
    /// one. A refusal never carries data: it grants nothing.
    pub(crate) fn compose_refused_result(self, reason: &str) -> Value {
        match self {
            Self::ToolCall => json!({
                "success": false,
                "contentItems": [{ "type": "inputText", "text": reason }],
            }),
            Self::CommandExecutionApproval | Self::FileChangeApproval => {
                json!({ "decision": "decline" })
            }
            Self::ElicitationRequest => json!({ "action": "decline" }),
            Self::PermissionsApproval => json!({ "permissions": {}, "scope": "turn" }),
            // A question has no decline; an empty answer set is the refusal Codex reads.
            Self::UserInputRequest => json!({ "answers": {} }),
        }
    }

    /// The answer to an ask no responder decided: this method's own refusal, never `-32601`,
    /// which would be a protocol fault where a decision was asked, and never an allow.
    pub(crate) fn compose_unadjudicated_result(
        self,
        unadjudicated: CodexUnadjudicatedAsk<'_>,
    ) -> Value {
        match unadjudicated {
            CodexUnadjudicatedAsk::NoResponder => self.compose_refused_result(&format!(
                "The daemon has no responder registered for \"{}\"; refusing rather than \
                 answering without adjudication.",
                self.method()
            )),
            CodexUnadjudicatedAsk::ResponderFailed { detail } => {
                self.compose_refused_result(detail)
            }
        }
    }

    /// The result `answer` composes for one ask of this method, whose untrusted `params` the
    /// service sent. `None` when the answer does not fit the ask: an allow for a question, a
    /// reply for anything but a question, since answers sent for an approval would approve it, or
    /// a close for a question that has no decline; the caller refuses the ask instead.
    pub(crate) fn compose_answer_result(
        self,
        params: &RawValue,
        answer: &CodexServerRequestAnswer,
    ) -> Option<Value> {
        match answer {
            CodexServerRequestAnswer::Allow {
                is_for_session,
                payload,
            } => {
                if self.classify_ask(params) == CodexAskKind::Question {
                    return None;
                }
                self.compose_allowed_result(payload.as_ref(), *is_for_session)
            }
            CodexServerRequestAnswer::Refuse { reason } => {
                Some(self.compose_refused_result(reason))
            }
            CodexServerRequestAnswer::Replied { reply } => {
                self.compose_replied_result(params, reply)
            }
        }
    }

    // The allowed answer, kept for the rest of the conversation where `is_for_session`; `payload`
    // is the data the daemon supplies, merged beside the decision. A question takes no allow.
    fn compose_allowed_result(
        self,
        payload: Option<&Map<String, Value>>,
        is_for_session: bool,
    ) -> Option<Value> {
        match self {
            Self::ToolCall => {
                let content_items = payload
                    .and_then(|payload| payload.get("contentItems"))
                    .filter(|content_items| content_items.is_array())
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                Some(json!({ "success": true, "contentItems": content_items }))
            }
            Self::CommandExecutionApproval | Self::FileChangeApproval => Some(json!({
                "decision": if is_for_session { "acceptForSession" } else { "accept" },
            })),
            // The granted profile is the daemon's to compose, so an allow with none grants
            // nothing rather than guessing a widening.
            Self::PermissionsApproval => {
                let permissions = payload
                    .and_then(|payload| payload.get("permissions"))
                    .filter(|permissions| permissions.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                Some(json!({ "permissions": permissions, "scope": "turn" }))
            }
            Self::UserInputRequest => None,
            // A tool-server call allowed for the session says so in `_meta.persist`.
            Self::ElicitationRequest => {
                let mut result = Map::new();
                result.insert("action".to_owned(), json!("accept"));
                if let Some(content) = payload {
                    result.insert("content".to_owned(), Value::Object(content.clone()));
                }
                if is_for_session {
                    result.insert("_meta".to_owned(), json!({ "persist": "session" }));
                }
                Some(Value::Object(result))
            }
        }
    }

    // A question's answer from the person's reply on the questions card; `None` for an ask that is
    // no question, whose params do not read as JSON, or, for a user-input question, which has no
    // decline, a close.
    fn compose_replied_result(self, params: &RawValue, reply: &QuestionReply) -> Option<Value> {
        match self {
            Self::UserInputRequest => {
                let QuestionReply::Answers(answers) = reply else {
                    return None;
                };
                let params = read_params_value(params)?;
                Some(json!({ "answers": compose_codex_user_input_answers(&params, answers) }))
            }
            Self::ElicitationRequest => {
                if self.classify_ask(params) != CodexAskKind::Question {
                    return None;
                }
                let params = read_params_value(params)?;
                Some(compose_elicitation_result(&params, reply))
            }
            Self::ToolCall
            | Self::CommandExecutionApproval
            | Self::FileChangeApproval
            | Self::PermissionsApproval => None,
        }
    }
}

/// The JSON-RPC error object answering a server request outside the routed table: `-32601`, which
/// no service reads as consent and which, unlike silence, never hangs the turn.
pub(crate) fn compose_unrouted_request_error() -> Value {
    json!({
        "code": JsonRpcErrorCode::MethodNotFound.code(),
        "message": "The daemon does not handle this server request.",
    })
}

/// The JSON-RPC error object answering a token refresh that could not be answered with tokens: one
/// fixed refusal naming no account, path or token.
pub(crate) fn compose_token_refresh_refusal() -> Value {
    json!({
        "code": CODEX_TOKEN_REFRESH_REFUSED_CODE,
        "message": "the sign-in could not be renewed",
    })
}

/// Whether `method` is one of the server requests the service's protocol names, routed or not,
/// so a report of an unhandled one tells a known method from one a newer build added.
pub(crate) fn is_codex_server_request_method(method: &str) -> bool {
    SERVER_REQUEST_METHODS.contains(&method)
}

/// Reads the turn a routed ask's untrusted `params` name, bounded here since the text reaches a
/// refusal reason and a diagnostic. Params that are no object, or a `turnId` that is no text or
/// is empty, name no turn: an elicitation's may be `null`.
pub(crate) fn read_routed_ask_turn_id(params: &RawValue) -> CodexRoutedAskTurnId {
    let Some(turn_id) =
        serde_json::from_str::<RoutedAskParams>(&decode_inbound_json(params.get().as_bytes()))
            .ok()
            .and_then(|params| params.turn_id)
            .filter(|turn_id| !turn_id.is_empty())
    else {
        return CodexRoutedAskTurnId::Absent;
    };
    let recorded = cut_to_code_points(&turn_id, CODEX_ROUTED_ASK_TURN_ID_MAX_CODE_POINTS);
    if recorded.len() < turn_id.len() {
        return CodexRoutedAskTurnId::Unresolvable {
            recorded: recorded.to_owned(),
        };
    }
    CodexRoutedAskTurnId::Resolvable(turn_id)
}

/// The refusal reason for one routed ask that cannot be attributed to a run, composed from the
/// bounded reading so a provider turn id cannot size it.
pub(crate) fn compose_routed_ask_refusal_reason(
    method: CodexRoutedMethod,
    turn_id: &CodexRoutedAskTurnId,
) -> String {
    let method = method.method();
    match turn_id {
        CodexRoutedAskTurnId::Absent => format!(
            "The provider's \"{method}\" request named no turn, and this method's params require \
             one, so the daemon cannot say which run raised it; refusing rather than attributing \
             it to a run that did not."
        ),
        CodexRoutedAskTurnId::Unresolvable { .. } => format!(
            "The provider's \"{method}\" request named a turn id past the length this daemon \
             reads, so it cannot be resolved to a run; refusing rather than matching a truncated \
             prefix against a live turn."
        ),
        CodexRoutedAskTurnId::Resolvable(turn_id) => format!(
            "The provider's \"{method}\" request named turn \"{turn_id}\", which this daemon \
             holds no live route for; refusing rather than attributing it to a run that did not \
             raise it."
        ),
    }
}

// The ask's params as JSON for the composers that walk them; a held raw value is already JSON, so
// `None` is only a value nested past the reader's depth, which the caller refuses.
fn read_params_value(params: &RawValue) -> Option<Value> {
    serde_json::from_str(&decode_inbound_json(params.get().as_bytes())).ok()
}

#[cfg(test)]
mod tests {
    use serde_json::value::RawValue;
    use serde_json::{Value, json};
    use sidekicks_contracts::question::QuestionAnswer;
    use sidekicks_contracts::wire::text::NonEmptyText;
    use sidekicks_provider::port::question::QuestionReply;

    use super::{
        CodexRoutedAskTurnId, CodexRoutedMethod, CodexServerRequestAnswer, read_routed_ask_turn_id,
    };

    fn raw(value: &Value) -> Box<RawValue> {
        RawValue::from_string(value.to_string()).expect("a JSON value is raw JSON")
    }

    #[test]
    fn an_answer_that_does_not_fit_its_ask_composes_nothing() {
        let answers = CodexServerRequestAnswer::Replied {
            reply: QuestionReply::Answers(vec![QuestionAnswer::Typed {
                text: NonEmptyText::new("yes".to_owned()).expect("the text is not blank"),
            }]),
        };
        let allow = CodexServerRequestAnswer::Allow {
            is_for_session: false,
            payload: None,
        };
        let tool_call_approval =
            raw(&json!({"_meta": {"codex_approval_kind": "mcp_tool_call"}, "message": "Run?"}));
        let no_params = raw(&json!({}));

        assert_eq!(
            CodexRoutedMethod::CommandExecutionApproval.compose_answer_result(&no_params, &answers),
            None
        );
        assert_eq!(
            CodexRoutedMethod::ElicitationRequest
                .compose_answer_result(&tool_call_approval, &answers),
            None
        );
        assert_eq!(
            CodexRoutedMethod::UserInputRequest.compose_answer_result(&no_params, &allow),
            None
        );
        assert_eq!(
            CodexRoutedMethod::UserInputRequest.compose_answer_result(
                &raw(&json!({"questions": [{"id": "q", "question": "Go on?"}]})),
                &answers
            ),
            Some(json!({"answers": {"q": {"answers": ["yes"]}}}))
        );
    }

    #[test]
    fn a_turn_id_past_256_code_points_is_never_resolvable() {
        let at_bound = "é".repeat(256);
        let past_bound = "é".repeat(257);

        assert_eq!(
            read_routed_ask_turn_id(&raw(&json!({"turnId": at_bound}))),
            CodexRoutedAskTurnId::Resolvable(at_bound.clone())
        );
        assert_eq!(
            read_routed_ask_turn_id(&raw(&json!({"turnId": past_bound}))),
            CodexRoutedAskTurnId::Unresolvable { recorded: at_bound }
        );
        assert_eq!(
            read_routed_ask_turn_id(&raw(&json!({"turnId": 7}))),
            CodexRoutedAskTurnId::Absent
        );
        assert_eq!(
            read_routed_ask_turn_id(&raw(&json!({"turnId": ""}))),
            CodexRoutedAskTurnId::Absent
        );
    }
}
