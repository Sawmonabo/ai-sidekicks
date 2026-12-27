//! Where the session of a tool call receipt the stop left in flight stands, as the recovery pass
//! knows it: the restart's sweep resumes each receipt by this answer.

use std::collections::BTreeSet;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_mcp::client::dispatch::restart_sweep::McpReceiptSession;
use sidekicks_session::run::read::RunRead;

use crate::stop_intent::StopIntent;

/// Where the session of a receipt's `run` stands: missing with no row, damaged when it is among
/// `damaged`, stopped when `snapshot`, the intent the pass read at its start, names it, and
/// otherwise continuing, possibly beyond the end of the particular calling run.
pub(super) fn receipt_session(
    run: Option<&RunRead>,
    snapshot: Option<&StopIntent>,
    damaged: &BTreeSet<SessionId>,
) -> McpReceiptSession {
    match run {
        None => McpReceiptSession::Missing,
        Some(run) if damaged.contains(&run.session_id) => McpReceiptSession::Damaged,
        Some(run) if snapshot.is_some_and(|intent| intent.names(&run.session_id)) => {
            McpReceiptSession::Stopped(run.session_id)
        }
        Some(run) if run.state.is_terminal() => McpReceiptSession::Ended(run.session_id),
        Some(run) => McpReceiptSession::Continues(run.session_id),
    }
}
