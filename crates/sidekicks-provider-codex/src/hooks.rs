//! The answers the daemon gives Codex's hooks: the hooks entry's table, the dispatch to the
//! answerers, the daemon's own call checks over the runs the calls belong to, and the pauses.

use futures::FutureExt;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_provider::driver::contract::hook_command::HookCommandAnswering;
use tokio_util::sync::CancellationToken;

use crate::lifecycle::CodexDriver;

pub(super) mod call_checks;
pub(super) mod pause;
pub(super) mod server;
pub(super) mod tools;

impl HookCommandAnswering for CodexDriver {
    fn answer_hook_command(
        &self,
        event: String,
        input: Map<String, Value>,
        token: CancellationToken,
    ) -> BoxFuture<'_, String> {
        async move {
            let services = self.registry.services();
            (self.hook_tools)
                .answer_command(&services, &event, input, &token)
                .await
        }
        .boxed()
    }
}
