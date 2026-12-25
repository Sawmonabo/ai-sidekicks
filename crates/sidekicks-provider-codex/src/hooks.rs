//! The answers the daemon gives Codex's hooks: the hooks entry's table, the dispatch to the
//! answerers, the daemon's own call checks over the runs the calls belong to, and the pauses.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::hook_command::{HookCommandAnswering, HookModelRequest};
use sidekicks_provider::port::raw_provider_messages::RawProviderMessages;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::sync::CancellationToken;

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
        event: String,
        input: Map<String, Value>,
        token: CancellationToken,
    ) -> BoxFuture<'_, String> {
        async move {
            record_hook_input(&self.ports.raw_provider_messages, &input).await;
            let services = self.registry.services();
            (self.sessions.hook_tools)
                .answer_command(&services, &event, input, &token)
                .await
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
        messages
            .record(
                crate::DESCRIPTOR.provider_id(),
                serde_json::to_string(input).expect("a JSON object serializes"),
            )
            .await;
    }
}
