//! Reclaiming and settling daemon cards under their original live authority.

use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_provider::driver::callback_tool::CallbackToolStanding;
use sidekicks_std::keyed_wait::WaitInUse;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventLinkage,
};

use super::{ApprovalService, ApprovalServiceError, CardWait, RaisedCardKey};
use crate::store::StoredApprovalRequest;

impl ApprovalService {
    /// Check the actual waiter after rule preparation, including a waiter that
    /// rejoined during the read. Refusal before enqueue covers the rule too.
    pub(super) async fn append_answer(
        &self,
        key: &RaisedCardKey,
        mut appends: Vec<(SessionEventDraft, SessionEventLinkage)>,
    ) -> Result<(), SessionEventAppendError> {
        let Some(standing) = self.raised_cards.context(key).flatten() else {
            return self.events.append_together(appends).await.map(drop);
        };
        let cancel = standing.before_answer();
        appends[0].1.cancel_before_queue = Some(cancel.clone());
        let write = self.events.append_together(appends);
        tokio::pin!(write);
        tokio::select! {
            biased;
            _ = standing.end_of_wait() => {
                // The store still answers a write already admitted. Never
                // abandon it or undo a decision that reached the queue.
                cancel.cancel();
                write.await.map(drop)
            }
            result = &mut write => result.map(drop),
        }
    }

    /// Reserve a new card or rejoin one left pending after a disconnect.
    /// A recognized withdrawal survives a failed cancellation write or a
    /// dropped caller. Only settlement or run cleanup releases its key.
    pub(crate) fn arm_card(
        &self,
        key: RaisedCardKey,
        standing: Option<CallbackToolStanding>,
    ) -> Result<CardWait, WaitInUse> {
        self.raised_cards.arm_unless_armed(key, standing, |held| {
            held.as_ref()
                .is_some_and(CallbackToolStanding::is_withdrawn)
        })
    }

    /// The run's pending asks a call made again may return to, in one read: the oldest that holds
    /// `tool_call_id` where one does, else every one of `input_digest`, oldest first. Fails as the
    /// read fails.
    pub(crate) async fn read_pending_call_requests(
        &self,
        run_id: RunId,
        tool_call_id: Option<ToolCallId>,
        input_digest: Option<Sha256Hex>,
    ) -> Result<Vec<StoredApprovalRequest>, ApprovalServiceError> {
        let mut pending = self
            .read(move |reader| reader.list_pending_for_run(&run_id))
            .await?;
        if let Some(tool_call_id) = tool_call_id
            && let Some(at) = pending
                .iter()
                .position(|stored| stored.tool_call_id.as_ref() == Some(&tool_call_id))
        {
            return Ok(vec![pending.swap_remove(at)]);
        }
        let Some(input_digest) = input_digest else {
            return Ok(Vec::new());
        };
        pending.retain(|stored| stored.input_digest.as_ref() == Some(&input_digest));
        Ok(pending)
    }
}
