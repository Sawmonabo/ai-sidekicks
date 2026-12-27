//! The answers the daemon gives Codex's hooks: the hooks entry's table, the dispatch to the
//! answerers, the daemon's own call checks over the runs the calls belong to, and the pauses.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_ipc::caller_process::provider_services::ProviderHookOrigin;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::hook_command::{HookCommandAnswering, HookModelRequest};
use sidekicks_provider::port::raw_provider_messages::RawProviderMessages;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;

use self::pause::targets::COPY_TOOLS;
use self::server::{CodexHookEvent, HOOK_INPUT_UNREADABLE_REASON, failure_answer};
use crate::lifecycle::CodexDriver;

pub(super) mod agents;
pub(super) mod call_checks;
pub(super) mod command;
pub(super) mod pause;
pub(super) mod server;
pub(super) mod tools;

impl HookCommandAnswering for CodexDriver {
    fn answer_hook_model(
        &self,
        request: HookModelRequest,
    ) -> BoxFuture<'_, Result<String, DriverError>> {
        Box::pin(self.run_hook_model(request))
    }

    fn answer_hook_command(
        &self,
        origin: Arc<ProviderHookOrigin>,
        event: String,
        input: Map<String, Value>,
        token: CancellationToken,
    ) -> BoxFuture<'_, String> {
        async move {
            let Some(event) = CodexHookEvent::ALL
                .into_iter()
                .find(|kind| kind.config_name() == event)
            else {
                return String::new();
            };
            let unavailable = || {
                failure_answer(event, HOOK_INPUT_UNREADABLE_REASON.to_owned()).to_hook_output(event)
            };
            // Copies without inherited commands install only this pre-tool gate.
            let copy_thread = input
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|_| !input.contains_key("agent_id"));
            let copy_gate = event == CodexHookEvent::PreToolUse
                && input
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| COPY_TOOLS.contains(&name));
            let Some(hook) = self.registry.hook_service(&origin, copy_thread, copy_gate) else {
                return unavailable();
            };
            let scope = token.child_token();
            let _end = scope.clone().drop_guard();
            let answer = async {
                record_hook_input(&self.ports.raw_provider_messages, &input).await;
                if !hook.is_current() {
                    return unavailable();
                }
                self.sessions
                    .hook_tools
                    .answer_command(
                        &hook.service,
                        &hook.connection,
                        hook.copy.as_ref(),
                        event,
                        input,
                        &scope,
                    )
                    .await
            };
            tokio::select! {
                biased;
                () = token.cancelled() => String::new(),
                () = hook.revoked() => unavailable(),
                output = answer => if hook.is_current() { output } else { unavailable() },
            }
        }
        .boxed()
    }
}

// Both the hook command and the tool server receive decoded objects. Serialize them only
// while recording is on, before a dispatch can change their fields.
async fn record_hook_input(
    messages: &PortRegistration<Arc<dyn RawProviderMessages>>,
    input: &Map<String, Value>,
) {
    if let Some(messages) = messages.port()
        && messages.is_recording()
    {
        let text = serde_json::to_string(input).expect("a JSON object serializes");
        if !crate::realtime::contains_handoff(&text) {
            messages.record(crate::DESCRIPTOR.provider_id(), text).await;
        }
    }
}
