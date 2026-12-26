//! A driver's answer to the daemon's `hook provider` mode, which a provider's own hook command
//! starts and which dials the daemon's `provider.hook.call`.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::caller_process::provider_services::ProviderHookOrigin;
use tokio_util::sync::CancellationToken;

use super::error::DriverError;
use crate::port::agent_hook::HookDispatch;

/// A short-lived check on the requesting agent's account. Its answer is a JSON decision,
/// and its usage belongs to the session on the supplied binding.
pub struct HookModelRequest {
    /// The session owning the hook.
    pub session_id: SessionId,
    /// Check the originating conversation immediately before sending the turn.
    pub dispatch: HookDispatch,
    /// The binding on which to record provider usage.
    pub binding_id: RuntimeBindingId,
    /// The hook's own model or its agent's.
    pub model: String,
    /// Working folder for a read-only agent check.
    pub working_folder: PathBuf,
    /// Instructions including this occurrence of the hook.
    pub prompt: String,
    /// Only agent checks may use read-only tools.
    pub is_agent: bool,
}

/// The decision both providers enforce on the output of a hook evaluation.
pub fn hook_decision_schema() -> Map<String, Value> {
    Map::from_iter([
        ("type".to_owned(), json!("object")),
        (
            "properties".to_owned(),
            json!({
                "ok": {"type":"boolean"},
                "reason": {"type":"string"}
            }),
        ),
        ("required".to_owned(), json!(["ok", "reason"])),
        ("additionalProperties".to_owned(), Value::Bool(false)),
    ])
}

/// The hook calls a provider's own hook commands make through the daemon; every driver carries
/// it, and one whose hooks never start the mode keeps the default.
pub trait HookCommandAnswering {
    /// Runs a single prompt or a read-only agent on a separate conversation.
    fn answer_hook_model(
        &self,
        request: HookModelRequest,
    ) -> BoxFuture<'_, Result<String, DriverError>>;

    /// Matches `origin` to a live connection before acting on the call. Answers with the text
    /// the hook prints, empty for no decision. The driver reads `event` as the
    /// hook's command line names it and `input` the object the provider wrote on the hook's
    /// standard input, in its own shape, read tolerant. `token` cancels once the mode stopped
    /// waiting. The default prints nothing.
    #[expect(
        unused_variables,
        reason = "only a driver whose hooks start the daemon's hook mode reads the call"
    )]
    fn answer_hook_command(
        &self,
        origin: Arc<ProviderHookOrigin>,
        event: String,
        input: Map<String, Value>,
        token: CancellationToken,
    ) -> BoxFuture<'_, String> {
        Box::pin(async { String::new() })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl HookCommandAnswering for super::MockProviderDriver {
    fn answer_hook_model(
        &self,
        _request: HookModelRequest,
    ) -> BoxFuture<'_, Result<String, DriverError>> {
        Box::pin(async {
            Err(DriverError::Internal(
                "unexpected hook pass on a mock provider".into(),
            ))
        })
    }
}
