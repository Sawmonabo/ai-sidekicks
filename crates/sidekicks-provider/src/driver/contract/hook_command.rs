//! A driver's answer to the daemon's `hook provider` mode, which a provider's own hook command
//! starts and which dials the daemon's `provider.hook.call`.

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

/// The hook calls a provider's own hook commands make through the daemon; every driver carries
/// it, and one whose hooks never start the mode keeps the default.
pub trait HookCommandAnswering {
    /// Answers one call with the text the hook prints, empty for no decision: `event` as the
    /// hook's command line names it and `input` the object the provider wrote on the hook's
    /// standard input, in its own shape, read tolerant. `token` cancels once the mode stopped
    /// waiting. The default prints nothing.
    #[expect(
        unused_variables,
        reason = "only a driver whose hooks start the daemon's hook mode reads the call"
    )]
    fn answer_hook_command(
        &self,
        event: String,
        input: Map<String, Value>,
        token: CancellationToken,
    ) -> BoxFuture<'_, String> {
        Box::pin(async { String::new() })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl HookCommandAnswering for super::MockProviderDriver {}
