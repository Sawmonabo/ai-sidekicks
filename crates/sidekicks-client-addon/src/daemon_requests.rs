//! The daemon's requests handed to main: each one goes to the JavaScript answer main handed over
//! for its method, and main's outcome goes back to the daemon as its reply or its error.

use std::sync::Arc;

use futures::future::BoxFuture;
use napi::bindgen_prelude::Promise;
use napi::threadsafe_function::ThreadsafeFunction;
use napi_derive::napi;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_client::transport::daemon_requests::{DaemonRequest, DaemonRequestAnswer};
use sidekicks_client::transport::json_rpc::RawReply;
use sidekicks_contracts::jsonrpc::message::JsonRpcError;

use crate::{WireReply, attachment_bytes, buffers};

/// Main's answer to a daemon's request: its reply, or its error in the wire's shape (`code`,
/// `message`, `data`).
#[napi(object)]
pub struct DaemonRequestOutcome {
    /// The reply, when main answered with a result.
    pub reply: Option<WireReply>,
    /// The error, when main refused the request.
    pub error: Option<Value>,
}

/// Main's answer to one method's requests: it takes the params' JSON text and attachments and
/// resolves to its outcome. It must match the type `DaemonClient::answer_daemon_requests` spells
/// out for the binding generator.
pub(crate) type DaemonRequestHandler =
    ThreadsafeFunction<WireReply, Promise<DaemonRequestOutcome>, WireReply, napi::Status, false>;

/// The client's answer that hands each request to `on_request` and reads main's outcome; a call
/// into JavaScript that fails, or a promise that rejects, answers the daemon with an internal
/// error.
pub(crate) fn answer_through(on_request: DaemonRequestHandler) -> DaemonRequestAnswer {
    let on_request = Arc::new(on_request);
    Arc::new(
        move |request: DaemonRequest| -> BoxFuture<'static, Result<RawReply, JsonRpcError>> {
            let on_request = Arc::clone(&on_request);
            Box::pin(async move {
                let unanswered = |error: napi::Error| JsonRpcError::internal(error.reason);
                let request = WireReply {
                    json: request
                        .params
                        .map_or_else(|| "null".to_owned(), |params| params.get().to_owned()),
                    attachments: buffers(request.attachments),
                };
                // A synchronous throw comes back as an error here rather than ending the helper.
                let outcome = on_request
                    .call_async_catch(request)
                    .await
                    .map_err(unanswered)?
                    .await
                    .map_err(unanswered)?;
                daemon_request_answer(outcome)
            })
        },
    )
}

/// Main's outcome as the answer the daemon reads; one that holds both a reply and an error or
/// neither, or a reply whose JSON does not parse, is an internal error.
fn daemon_request_answer(outcome: DaemonRequestOutcome) -> Result<RawReply, JsonRpcError> {
    match outcome {
        DaemonRequestOutcome {
            reply: Some(_),
            error: Some(_),
        } => Err(JsonRpcError::internal(
            "Main answered with both a reply and an error".to_owned(),
        )),
        DaemonRequestOutcome {
            reply: Some(reply),
            error: None,
        } => {
            let json = RawValue::from_string(reply.json)
                .map_err(|error| JsonRpcError::internal(error.to_string()))?;
            Ok(RawReply {
                json,
                attachments: attachment_bytes(reply.attachments),
            })
        }
        DaemonRequestOutcome {
            reply: None,
            error: Some(error),
        } => Err(serde_json::from_value(error)
            .unwrap_or_else(|error| JsonRpcError::internal(error.to_string()))),
        DaemonRequestOutcome {
            reply: None,
            error: None,
        } => Err(JsonRpcError::internal(
            "Main answered with neither a reply nor an error".to_owned(),
        )),
    }
}
