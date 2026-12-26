//! Keep a conversation and its listener together in each binding that can resume it.
//! A fork records the previous thread once. A later run can already have its own
//! binding by then and must point at the repaired conversation before delivery.

use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_provider::driver::session_control::ProviderSessionHandle;
use sidekicks_provider::left_conversations::LeftConversation;
use sidekicks_provider::runtime_binding::store::RuntimeBindingRebind;
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter;

use super::CodexForkDependencies;
use crate::service::home::CodexConversationHome;
use crate::session::context_reading::CodexSessionContextReadings;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::thread::settings::tool_servers::recovery::live_route;

const RUNTIME_BINDING_STORE_PORT: &str = "runtime binding store";

/// A new binding may have been saved before a final permission or service repair.
/// Fail the adoption if its updated resume handle or listener cannot be recorded.
pub(crate) async fn bind_codex_opening(
    record: &mut CodexSessionRecord,
    context: &CodexSessionContextReadings,
    bindings: &dyn RuntimeBindingWriter,
    binding_id: &RuntimeBindingId,
    previous: Option<&RuntimeBindingId>,
    agent: Option<&ProviderSessionHandle>,
) -> Result<(), CodexError> {
    if previous.is_none() {
        let writes_route = !record.left_thread_ids_awaiting_binding.is_empty();
        bind_codex_first_run(record, context, bindings, binding_id).await?;
        if writes_route {
            return Ok(());
        }
    }
    let Some(opened) = agent else {
        return Ok(());
    };
    // A reconnect can replace the listener even after a fork wrote this binding.
    let route = live_route(
        record,
        &record.thread_id,
        record.daemon_tool_servers.as_ref(),
    );
    if opened.resume_handle == record.thread_id
        && LiveRoutePatch::read(&opened.runtime_metadata)
            .cloned()
            .map(LiveRoutePatch::set)
            .unwrap_or_default()
            == route
    {
        return Ok(());
    }
    rebind(
        bindings,
        RuntimeBindingRebind {
            binding_id: binding_id.clone(),
            resume_handle: record.thread_id.clone(),
            live_route: route,
            left_conversations: Vec::new(),
        },
    )
    .await
}

/// Points the binding of the session's first run at the conversation the session is on, keeping
/// on it what is known of the session's context reading and its conversation's home where either
/// is there, which every later binding of the session carries on, and recording with it each
/// conversation a fork left before the session had a binding, each row keeping the same data.
/// Fails as a binding's write does, those conversations still owed to the next write.
pub(crate) async fn bind_codex_first_run(
    record: &mut CodexSessionRecord,
    context_readings: &CodexSessionContextReadings,
    bindings: &dyn RuntimeBindingWriter,
    binding_id: &RuntimeBindingId,
) -> Result<(), CodexError> {
    context_readings
        .keep_on_first_binding(
            bindings,
            binding_id,
            CodexConversationHome::of_service(record.service.home()),
        )
        .await
        .map_err(|cause| CodexError::PortFailed {
            port: RUNTIME_BINDING_STORE_PORT,
            cause,
        })?;
    if record.left_thread_ids_awaiting_binding.is_empty() {
        return Ok(());
    }
    rebind(
        bindings,
        RuntimeBindingRebind {
            live_route: live_route(
                record,
                &record.thread_id,
                record.daemon_tool_servers.as_ref(),
            ),
            binding_id: binding_id.clone(),
            resume_handle: record.thread_id.clone(),
            left_conversations: compose_left_conversations(
                record,
                &context_readings.recovery_data(record),
                &record.left_thread_ids_awaiting_binding,
            ),
        },
    )
    .await?;
    record.left_thread_ids_awaiting_binding.clear();
    Ok(())
}

// Points the binding at the fork, recording the conversation the session leaves in the same write,
// so a daemon restart never resumes it. Before the session's first run there is no binding, so
// the first run's binding records it. A failed write lets the fork go.
pub(super) async fn record_fork_in_binding(
    record: &mut CodexSessionRecord,
    context: &CodexSessionContextReadings,
    tool_servers: Option<&CodexDaemonToolServers>,
    dependencies: &CodexForkDependencies,
    binding_id: Option<&RuntimeBindingId>,
    forked_thread_id: &str,
) -> Result<(), CodexError> {
    let pre_fork_thread_id = record.thread_id.as_str();
    let Some(binding_id) = binding_id else {
        record
            .left_thread_ids_awaiting_binding
            .push(pre_fork_thread_id.to_owned());
        return Ok(());
    };
    let mut left_thread_ids = record.left_thread_ids_awaiting_binding.clone();
    left_thread_ids.push(pre_fork_thread_id.to_owned());
    rebind(
        dependencies.bindings.as_ref(),
        RuntimeBindingRebind {
            live_route: live_route(record, forked_thread_id, tool_servers),
            binding_id: binding_id.clone(),
            resume_handle: forked_thread_id.to_owned(),
            left_conversations: compose_left_conversations(
                record,
                &context.recovery_data(record),
                &left_thread_ids,
            ),
        },
    )
    .await?;
    record.left_thread_ids_awaiting_binding.clear();
    Ok(())
}

async fn rebind(
    bindings: &dyn RuntimeBindingWriter,
    rebind: RuntimeBindingRebind,
) -> Result<(), CodexError> {
    bindings
        .rebind(rebind)
        .await
        .map_err(|cause| CodexError::PortFailed {
            port: RUNTIME_BINDING_STORE_PORT,
            cause,
        })
}

// The conversations a session left, on the account its record runs on, each keeping
// `runtime_metadata` as its recovery data.
fn compose_left_conversations(
    record: &CodexSessionRecord,
    runtime_metadata: &Map<String, Value>,
    thread_ids: &[String],
) -> Vec<LeftConversation> {
    thread_ids
        .iter()
        .map(|conversation_id| LeftConversation {
            session_id: record.session_id,
            provider_account_id: record.provider_account_id.clone(),
            conversation_id: conversation_id.clone(),
            runtime_metadata: runtime_metadata.clone(),
        })
        .collect()
}
