//! Receiving Codex frames in socket order. A response can take a request only
//! after its first write and before cancellation or a timeout has withdrawn it.

use std::sync::Arc;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::message::JsonRpcId;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::inbound_json::decode_inbound_json;
use tokio::time::Instant;

use super::{
    ConnectionShared, ErrorAnswer, PendingRequest, is_json_object_text, permits_recording,
    read_codex_object, read_member,
};
use crate::app_server_protocol::{
    ACCOUNT_LOGIN_COMPLETED_METHOD, MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD,
    SERVER_REQUEST_RESOLVED_METHOD,
};
use crate::server_requests::CodexRoutedMethod;
use crate::transport::diagnostics::{CodexTransportDiagnostic, CodexUnparsableMessageReason};

// The members of a frame the connection reads, each kept raw so one unreadable member never
// drops the frame. A null result counts as a result, a missing result does not.
#[derive(Deserialize)]
struct InboundFrame {
    id: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present_member")]
    method: Option<Box<RawValue>>,
    params: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present_member")]
    result: Option<Box<RawValue>>,
    #[serde(default, deserialize_with = "present_member")]
    error: Option<Box<RawValue>>,
}

fn present_member<'de, D: serde::Deserializer<'de>>(
    reader: D,
) -> Result<Option<Box<RawValue>>, D::Error> {
    Box::<RawValue>::deserialize(reader).map(Some)
}

// The members of an error answer the connection reads.
#[derive(Deserialize)]
struct InboundError {
    code: i64,
    message: String,
    data: Option<Box<RawValue>>,
}

impl ConnectionShared {
    /// Reads one message and hands it on; one that is no JSON-RPC message is reported by why and
    /// how long it is, never by its content.
    pub(super) async fn receive(self: &Arc<Self>, bytes: &[u8], written: u64) {
        {
            let mut state = self.lock_state();
            if state.close_reason.is_some() || self.retired.is_cancelled() {
                return;
            }
            state.last_frame_at = Some(Instant::now());
            // Reported under the lock, so it can never pass the timeout it answers.
            if std::mem::take(&mut state.is_awaiting_answer) {
                self.events.answered_after_timeout();
            }
        }
        let text = decode_inbound_json(bytes);
        let frame = match read_frame(&text) {
            Ok(frame) => frame,
            Err(reason) => {
                report_unparsable(reason, &text);
                return;
            }
        };
        let Some(raw_method) = &frame.method else {
            self.receive_response(frame, &text, bytes, written).await;
            return;
        };
        let Some(method) = read_member::<String>(Some(raw_method))
            .filter(|_| frame.result.is_none() && frame.error.is_none())
        else {
            report_unparsable(CodexUnparsableMessageReason::InvalidEnvelope, &text);
            return;
        };
        // Broadcast completions belong only to a login socket.
        let completion = matches!(
            method.as_str(),
            ACCOUNT_LOGIN_COMPLETED_METHOD | MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD
        );
        if completion && !self.events.is_private() && frame.id.is_none() {
            return;
        }
        if permits_recording(&method) {
            self.record(bytes, &text).await;
            if self.retired.is_cancelled() {
                return;
            }
        }
        let params = frame.params.unwrap_or_else(|| RawValue::NULL.to_owned());
        let Some(id) = frame.id else {
            if method == SERVER_REQUEST_RESOLVED_METHOD {
                self.resolve_ask(&params);
            } else {
                self.events.notification(&method, params);
            }
            return;
        };
        match CodexRoutedMethod::from_method(&method) {
            Some(routed) => {
                tokio::spawn(self.route_ask(id, routed, params));
            }
            None => self.route_automatic(id, method, &params),
        }
    }

    async fn receive_response(&self, frame: InboundFrame, text: &str, bytes: &[u8], written: u64) {
        let id = frame
            .id
            .and_then(|id| serde_json::from_str::<JsonRpcId>(id.get()).ok());
        let response_id = match id {
            Some(JsonRpcId::Number(number)) => number.to_string(),
            Some(JsonRpcId::String(id_text)) => id_text,
            Some(JsonRpcId::Null) | None => {
                report_unparsable(CodexUnparsableMessageReason::ResponseWithoutId, text);
                return;
            }
        };
        let Some(response_id) = response_id
            .parse::<u64>()
            .ok()
            .filter(|id| id.to_string() == response_id)
        else {
            report_unparsable(CodexUnparsableMessageReason::InvalidEnvelope, text);
            return;
        };
        let answer = match (frame.error, frame.result) {
            (Some(error), None) => {
                let Some(error) = read_codex_object::<InboundError>(error.get()) else {
                    report_unparsable(CodexUnparsableMessageReason::InvalidEnvelope, text);
                    return;
                };
                let data = read_member::<Value>(error.data.as_deref());
                let reason = data
                    .as_ref()
                    .and_then(|data| data.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Err(ErrorAnswer {
                    code: error.code,
                    // A refusal can quote the key it refused, so its words are scrubbed here.
                    message: scrub_credentials(&error.message),
                    reason,
                    data: data.map(Box::new),
                })
            }
            (None, Some(result)) => Ok(result),
            _ => {
                report_unparsable(CodexUnparsableMessageReason::InvalidEnvelope, text);
                return;
            }
        };
        // A late or unrecognized reply may carry credentials too. Keep the
        // slot pending during recording so cancellation still wins there.
        let private = self
            .lock_state()
            .pending
            .get(&response_id)
            .filter(|request| request.sent_at.is_some_and(|(order, _)| order <= written))
            .map(|request| request.is_private);
        let Some(private) = private else {
            CodexTransportDiagnostic::UnknownResponseId { response_id }.report();
            return;
        };
        if !private {
            self.record(bytes, text).await;
        }
        // Ids only increase on this socket. After recording, a withdrawn
        // slot cannot belong to a later request.
        let pending = self.lock_state().pending.remove(&response_id);
        let Some(PendingRequest {
            answer_sender,
            on_answered,
            loads_thread,
            ..
        }) = pending
        else {
            CodexTransportDiagnostic::UnknownResponseId { response_id }.report();
            return;
        };
        if loads_thread && let Ok(reply) = &answer {
            self.events.thread_loaded(reply);
        }
        if let Some(on_answered) = on_answered {
            on_answered(answer.as_deref().ok());
        }
        if answer_sender.send(answer).is_err() {
            // The request stopped waiting between its answer's arrival and its delivery.
            CodexTransportDiagnostic::UnknownResponseId { response_id }.report();
        }
    }
}

// A message read as a frame, or why it is none. serde's own error is dropped on purpose: it can
// quote the frame's content, which no diagnostic carries.
fn read_frame(text: &str) -> Result<InboundFrame, CodexUnparsableMessageReason> {
    if !is_json_object_text(text) {
        return Err(match serde_json::from_str::<IgnoredAny>(text) {
            Ok(_) => CodexUnparsableMessageReason::NotAnObject,
            Err(_not_json) => CodexUnparsableMessageReason::NotJson,
        });
    }
    match serde_json::from_str(text) {
        Ok(frame) => Ok(frame),
        Err(_not_json) => Err(CodexUnparsableMessageReason::NotJson),
    }
}

fn report_unparsable(reason: CodexUnparsableMessageReason, text: &str) {
    CodexTransportDiagnostic::UnparsableMessage {
        reason,
        character_count: text.chars().count(),
    }
    .report();
}
