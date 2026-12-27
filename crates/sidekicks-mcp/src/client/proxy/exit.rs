//! A process belongs to one published transport, even across a reconnect on the same leg.

use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::error::ERROR_MESSAGE_MAX_LEN;
use sidekicks_contracts::mcp::server::McpServerStatus;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_ipc::redaction::sanitize_failure_reason;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::output_tail::{NO_OUTPUT, OutputTail};

use super::ConfiguredServer;
use crate::client::connection::{McpConnectionError, McpServerConnection};
use crate::client::stdio::process_output;

impl ConfiguredServer {
    /// Follow the supervisor once per successful stdio opening. Neither the registration nor
    /// its input pipe can be kept alive by the task waiting to report its exit.
    pub(super) fn follow_process(
        &self,
        connection: &Arc<McpServerConnection>,
        registration: Option<RuntimeBindingId>,
    ) {
        let Some(end) = connection.wait_for_process_end() else {
            return;
        };
        let front = lock(&self.services.client.standing)
            .fronts
            .get(&self.key)
            .cloned();
        let connection = Arc::downgrade(connection);
        tokio::spawn(async move {
            let result = end.await;
            let Some(front) = front.and_then(|front| front.upgrade()) else {
                return;
            };
            let _opening = front.opening.lock().await;
            let Some(connection) = connection.upgrade() else {
                return;
            };
            if front
                .check_reply(&connection, registration.as_ref())
                .is_err()
            {
                return;
            }
            let reason = match result {
                Ok(exit) => last_output(process_output(&exit))
                    .unwrap_or_else(|| "The tool server exited".to_owned()),
                Err(error) => {
                    tracing::warn!(
                        error = &*error as &(dyn Error + 'static),
                        "the tool server's exit status could not be read"
                    );
                    last_output(&error.output)
                        .unwrap_or_else(|| "Lost the connection to the tool server".to_owned())
                }
            };
            front.report(McpServerStatus::Failed, Some(reason), None);
            front.services.client.prompt_watchers.notify(front.key.0);
        });
    }
}

/// Give the person the same safe output on startup. Protocol callers keep the generic error.
pub(super) fn startup_output(error: &(dyn Error + 'static)) -> Option<String> {
    let McpConnectionError::ProcessFailedStart { exit, .. } = error.downcast_ref()? else {
        return None;
    };
    last_output(process_output(exit))
}

// Sanitize before taking the smaller status tail so the cut cannot expose part of a path,
// credential or query. Preserve the last lines even when the diagnostic fills the service log.
fn last_output(output: &str) -> Option<String> {
    if output == NO_OUTPUT {
        return None;
    }
    let safe = sanitize_failure_reason(output, usize::MAX);
    let mut tail = OutputTail::<ERROR_MESSAGE_MAX_LEN>::new();
    tail.push(safe.as_bytes());
    let text = tail.into_text();
    (text != NO_OUTPUT).then_some(text)
}
