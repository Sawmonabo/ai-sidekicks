//! The requests the daemon sends the client on the link the client dialed. The caller registers
//! one answer per method; each request is answered on its own task under the daemon's id, and a
//! method with no answer registered is answered with the protocol's method-not-found.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use futures::future::BoxFuture;
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::framing::MessageBody;
use sidekicks_contracts::jsonrpc::message::{JsonRpcError, JsonRpcId, JsonRpcMessage};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_std::mutex_lock::lock;

use super::json_rpc::RawReply;
use super::link::LinkShared;
use crate::error::RequestError;

/// A request the daemon sent: its params' JSON and the attachments it points at.
#[derive(Debug)]
pub struct DaemonRequest {
    /// The params' JSON, absent for a method that takes none.
    pub params: Option<Box<RawValue>>,
    /// The params' attachments, in the order their placeholders index them.
    pub attachments: Vec<Bytes>,
}

/// One method's answer to the daemon's requests: the result with its attachments, or the error
/// the client answers with.
pub type DaemonRequestAnswer =
    Arc<dyn Fn(DaemonRequest) -> BoxFuture<'static, Result<RawReply, JsonRpcError>> + Send + Sync>;

/// The answers the caller registered, by method.
#[derive(Default)]
pub(crate) struct DaemonRequestAnswers {
    answers: Mutex<HashMap<String, DaemonRequestAnswer>>,
}

impl DaemonRequestAnswers {
    /// Makes `answer` the client's answer to the daemon's `method`, replacing any before it.
    pub(crate) fn register(&self, method: &str, answer: DaemonRequestAnswer) {
        lock(&self.answers).insert(method.to_owned(), answer);
    }

    /// Answers the daemon's request `method` under `id` on `link`, on its own task.
    pub(crate) fn answer(
        &self,
        link: &Arc<LinkShared>,
        id: JsonRpcId,
        method: &str,
        request: DaemonRequest,
    ) {
        let answer = lock(&self.answers).get(method).cloned();
        let Some(answer) = answer else {
            let refusal = JsonRpcError::refusal(
                RefusalCode::RequestMethodNotFound,
                format!("The client answers no {method}"),
                None,
            );
            push_answer(link, id, Err(refusal));
            return;
        };
        let link = Arc::clone(link);
        tokio::spawn(async move {
            let outcome = answer(request).await;
            push_answer(&link, id, outcome);
        });
    }
}

/// Queues the answer under `id` on lane 0; one that cannot be written is answered as an internal
/// error instead, so the daemon's call never waits on it.
fn push_answer(link: &LinkShared, id: JsonRpcId, outcome: Result<RawReply, JsonRpcError>) {
    let (message, attachments) = match outcome {
        Ok(reply) => (
            JsonRpcMessage::Response {
                id: id.clone(),
                result: reply.json,
            },
            reply.attachments,
        ),
        Err(error) => (
            JsonRpcMessage::ErrorResponse {
                id: id.clone(),
                error,
            },
            Vec::new(),
        ),
    };
    let encoded = encode(&message, attachments).or_else(|error| {
        tracing::error!(
            error = &error as &(dyn Error + 'static),
            "An answer to a daemon's request could not be written"
        );
        let internal = JsonRpcMessage::ErrorResponse {
            id,
            error: JsonRpcError::internal("The client's answer could not be written".to_owned()),
        };
        encode(&internal, Vec::new())
    });
    match encoded {
        Ok(message) => link.push_message(message),
        Err(error) => tracing::error!(
            error = &error as &(dyn Error + 'static),
            "An error answer to a daemon's request could not be written"
        ),
    }
}

/// `message` with `attachments` as one frame-codec message.
fn encode(message: &JsonRpcMessage, attachments: Vec<Bytes>) -> Result<Bytes, RequestError> {
    let json = message.to_vec().map_err(RequestError::from)?;
    MessageBody {
        json: Bytes::from(json),
        attachments,
    }
    .encode()
    .map_err(RequestError::from)
}
