//! Deleting Codex's own copy of a session's conversations, each on the service of the home that
//! holds it, the switching home or its account's, and the session's helper role files. Codex
//! refuses to delete a conversation a fork still builds on, so they go newest first, as the daemon
//! lists them. Each is let go before its delete, and a delete Codex does not answer in time has its
//! service restarted, which stays wedged on that conversation otherwise; no purge sends a
//! conversation to that service until the restart ends.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::PurgeSessionParams;
use sidekicks_std::elapsed::elapsed_ms_since;
use sidekicks_std::error_description::describe_error;
use tokio::time::Instant;

use crate::app_server_protocol::ThreadDeleteParams;
use crate::service::home::CodexConversationHome;
use crate::service::registry::account_home_read::HeldServiceOnHome;
use crate::service::registry::{CodexServiceRegistry, PurgeSelection};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::errors::CodexError;
use crate::session::helper_roles::remove_codex_helper_roles;
use crate::session::recovery::CodexServiceRecovery;
use crate::session::recovery::build_move::CodexServiceRestart;
use crate::transport::connection::CodexAppServerConnection;

/// How long a conversation's `thread/delete` may wait for Codex's answer before the purge fails
/// and restarts the service.
const CODEX_THREAD_DELETE_TIMEOUT: Duration = Duration::from_secs(60);

/// Every step of a purge that failed, each tried before the purge answered, so one refusal leaves
/// nothing else behind.
#[derive(Debug, thiserror::Error)]
#[error(
    "{} of the session's Codex conversations or role files were not deleted: {}",
    .failures.len(),
    .failures.iter().map(|failure| describe_error(failure)).collect::<Vec<_>>().join("; ")
)]
pub(crate) struct CodexPurgeFailed {
    /// Each failure, in the order the purge met it.
    pub(crate) failures: Vec<DriverError>,
}

/// What a purge restarts a service through when the service leaves a delete unanswered.
pub(crate) trait CodexServiceRestarts: Sync {
    /// Whether a restart of the service `service_id` is under way.
    fn is_restarting(&self, service_id: CodexServiceId) -> bool;

    /// Restarts `service` without waiting for it, joining a restart already under way.
    fn restart(&self, service: &Arc<CodexService>);
}

/// Deletes every conversation the session opened with `thread/delete`, newest first, on the
/// service of the home its binding's recovery data names, started within `start_bound` where it
/// is not running, and the session's role files under `roles_folder`. Each conversation is let go
/// first; a delete unanswered within [`CODEX_THREAD_DELETE_TIMEOUT`] fails and has `restarts`
/// restart its service, and a conversation on a service `restarts` is restarting fails unsent.
/// Fails with every step that failed.
pub(crate) async fn purge_codex_conversations(
    services: &CodexServiceRegistry,
    restarts: &dyn CodexServiceRestarts,
    roles_folder: &Path,
    start_bound: Duration,
    params: &PurgeSessionParams,
) -> Result<(), CodexPurgeFailed> {
    let mut failures = Vec::new();
    if let Err(error) = remove_codex_helper_roles(roles_folder, params.session_id).await {
        failures.push(error);
    }
    for conversation in &params.conversations {
        let account = &conversation.provider_account_id;
        let home = match CodexConversationHome::checked(&conversation.runtime_metadata) {
            Ok(home) => home,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        let (held, selected) = match services
            .purge_service(params.place.as_ref(), account, home)
            .await
        {
            Ok(selection) => selection,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        let service = held.service();
        let thread_id = &conversation.resume_handle;
        if restarts.is_restarting(service.id()) {
            failures.push(
                CodexError::Transport {
                    detail: format!(
                        "Codex conversation \"{thread_id}\" was not deleted: its service is \
                         restarting after a delete it did not answer."
                    ),
                    cause: None,
                }
                .into(),
            );
        } else if let Err(error) =
            delete_conversation(&held, selected, start_bound, thread_id).await
        {
            if error.is_past_deadline() && !held.is_transient() {
                restarts.restart(service);
            }
            failures.push(error.into());
        }
        if let Err(error) = held.release().await {
            failures.push(error.into());
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(CodexPurgeFailed { failures })
    }
}

impl CodexServiceRestarts for Arc<CodexServiceRecovery> {
    fn is_restarting(&self, service_id: CodexServiceId) -> bool {
        CodexServiceRecovery::is_restarting(self, service_id)
    }

    fn restart(&self, service: &Arc<CodexService>) {
        self.request_restart(service, CodexServiceRestart::InPlace);
    }
}

impl From<CodexPurgeFailed> for DriverError {
    fn from(error: CodexPurgeFailed) -> Self {
        Self::Internal(Box::new(error))
    }
}

/// Unloads and deletes a conversation. Fails on a service error or a refusal from Codex.
async fn delete_conversation(
    held: &HeldServiceOnHome,
    selected: PurgeSelection,
    start_bound: Duration,
    thread_id: &str,
) -> Result<(), CodexError> {
    let service = held.service();
    if !held.is_transient() {
        service.ensure_started(start_bound).await?;
        held.verify().await?;
    }
    let connection = service.connection()?;
    service
        .reserve_dormant(&connection, thread_id, Some(selected))?
        .delete()
        .await?;
    held.verify().await
}

/// Delete only through the dial on which the caller unloaded the conversation.
pub(crate) async fn delete_conversation_on(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    selected: Option<&PurgeSelection>,
) -> Result<(), CodexError> {
    let began = Instant::now();
    let deleted = connection
        .delete_thread(
            &ThreadDeleteParams {
                saved_side_chat_ids: None,
                thread_id: thread_id.to_owned(),
            },
            CODEX_THREAD_DELETE_TIMEOUT,
            selected,
        )
        .await;
    tracing::debug!(
        thread_id,
        elapsed_ms = elapsed_ms_since(began).get(),
        "a codex conversation's delete ended"
    );
    deleted
}

#[cfg(test)]
mod tests;
