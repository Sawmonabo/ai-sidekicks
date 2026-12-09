//! Codex compaction: `thread/compact/start` sent on a session's conversation, `applied` only once
//! the compaction item's `item/completed` proves the compacted history replaced the old one.

use serde_json::{Map, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::compaction::{
    CompactionFailure, SessionContextCompactResponse,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_std::error_description::describe_error;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{THREAD_COMPACT_START_METHOD, ThreadCompactStartParams};
use crate::transport::connection::CodexAppServerConnection;

/// The conversation one compaction runs on, and where its diagnostics name it.
pub(crate) struct CodexCompactionTarget<'target> {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The account the service runs on.
    pub(crate) provider_account_id: &'target ProviderAccountId,
    /// The session's conversation.
    pub(crate) thread_id: &'target str,
    /// The wait's key for that conversation, as the frame routing settles it.
    pub(crate) wait_key: &'target str,
}

/// Sends `thread/compact/start` on `connection` with the wait armed first, so an early frame is
/// seen, and answers `applied` only on the compaction item's completion; every other end is
/// `failed` with its reason, reported as a diagnostic.
pub(crate) async fn dispatch_codex_compaction(
    connection: &CodexAppServerConnection,
    pending_compactions: &PendingCompactionRegistry,
    target: CodexCompactionTarget<'_>,
) -> SessionContextCompactResponse {
    let wait = pending_compactions.arm(target.wait_key);
    // Codex answers the request before the compaction runs, so only the wait settles it.
    let sent = connection
        .request(
            THREAD_COMPACT_START_METHOD,
            &ThreadCompactStartParams {
                thread_id: target.thread_id.to_owned(),
            },
        )
        .await;
    if let Err(error) = sent {
        drop(wait);
        report_compaction_end(
            &target,
            &describe_error(&error),
            CompactionFailure::ProviderError,
        );
        return SessionContextCompactResponse::Failed {
            reason: CompactionFailure::ProviderError,
            detail: None,
        };
    }
    let terminal = wait.settled().await;
    let failure_detail = terminal.failure_detail();
    let answer = terminal.into_response();
    if let (Some(failure_detail), SessionContextCompactResponse::Failed { reason, .. }) =
        (failure_detail, &answer)
    {
        report_compaction_end(&target, failure_detail, *reason);
    }
    answer
}

// Records a compaction that did not apply under its failure's wire word.
fn report_compaction_end(
    target: &CodexCompactionTarget<'_>,
    detail: &str,
    failure: CompactionFailure,
) {
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(target.provider_account_id.clone()),
        kind: DriverDiagnosticKind::CompactionWaitTerminal,
        raw_wire_type: Some(THREAD_COMPACT_START_METHOD.to_owned()),
        disposition_reason: detail.to_owned(),
        details: Map::from_iter([
            ("sessionId".to_owned(), json!(target.session_id.to_string())),
            ("terminal".to_owned(), json!(failure)),
        ]),
    });
}
