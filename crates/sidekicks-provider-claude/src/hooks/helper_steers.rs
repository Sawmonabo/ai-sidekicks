//! The words for each helper until its next tool finishes, it tries to finish, or a message
//! releases a held tool. A new run of the same helper starts with no messages.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::native_helpers::{HelperMessage, HelperMessages};
use sidekicks_provider::driver::ports::MessageReceipt;
use sidekicks_provider::driver::run_control::{HelperStopReason, SteerRank};
use sidekicks_std::mutex_lock::lock;

use super::callbacks::finish_claude_answer;
use super::pause::{ClaudeHookAnswer, ClaudeRunPauses};
use crate::run::routes::ClaudeChildRunRoute;
use crate::session::mcp_server_readings::ClaudeMcpGrant;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::inbound::{ClaudeInboundRequestId, raw_answer};
use crate::session::transport::user_message::{ClaudeWriteAttempt, ClaudeWriteDelivery};

/// Each running helper's waiting words, by session and agent id.
#[derive(Default)]
pub(crate) struct ClaudeHelperSteers {
    waiting: HashMap<(SessionId, String), HelperMessages>,
}

/// The native callback carrying the helper's pending messages.
#[derive(Debug)]
pub(crate) enum ClaudeHelperHook {
    /// Deny the held call even if all redirected words have expired.
    Held,
    /// Add context after the current operation.
    AfterTool,
    /// Block completion only when there is still input to read.
    Stop,
}

/// A hook owns each claimed hand until its answer leaves or fails.
#[derive(Debug)]
pub(crate) struct PendingAnswer {
    messages: HelperMessages,
    changed: bool,
    receipt: MessageReceipt,
}

impl Drop for PendingAnswer {
    fn drop(&mut self) {
        self.messages.settle(self.receipt);
    }
}

impl ClaudeHelperSteers {
    /// Keeps the messages for this run only, in the order the next hook should read them.
    pub(crate) fn push(
        &mut self,
        route: &ClaudeChildRunRoute,
        run_id: RunId,
        messages: impl IntoIterator<Item = HelperMessage>,
        rank: SteerRank,
    ) -> &HelperMessages {
        let waiting = self
            .waiting
            .entry((route.session_id, route.agent_id.as_str().to_owned()))
            .or_insert_with(|| HelperMessages::new(route.session_id, run_id));
        if waiting.run_id != run_id {
            *waiting = HelperMessages::new(route.session_id, run_id);
        }
        for message in messages {
            waiting.push(message, rank);
        }
        waiting
    }

    /// Withdraws one queued message until a hook takes it.
    pub(crate) fn withdraw(&mut self, run_id: RunId, id: &QueueItemId) -> bool {
        self.waiting
            .values_mut()
            .any(|waiting| waiting.run_id == run_id && waiting.withdraw(id))
    }

    /// A delayed callback cannot release a pause or restart a stopped helper.
    pub(super) fn take_ready(
        &mut self,
        pauses: &ClaudeRunPauses,
        session_id: SessionId,
        agent_id: &str,
    ) -> Option<PendingAnswer> {
        if pauses.is_helper_held(&session_id, agent_id)
            || matches!(
                pauses.helper_stop_reason(&session_id, agent_id),
                Some(HelperStopReason::StopAll)
            )
        {
            return None;
        }
        self.claim(session_id, agent_id)
    }

    /// Mark the hands pending before a withdrawal can see an empty waiting list.
    pub(crate) fn claim(&mut self, session_id: SessionId, agent_id: &str) -> Option<PendingAnswer> {
        let mut messages = self.take(session_id, agent_id)?;
        messages.claim();
        Some(PendingAnswer {
            messages,
            changed: false,
            receipt: MessageReceipt::Returned,
        })
    }

    /// Remove the waiting list for a hook or a finished helper.
    pub(crate) fn take(&mut self, session_id: SessionId, agent_id: &str) -> Option<HelperMessages> {
        self.waiting.remove(&(session_id, agent_id.to_owned()))
    }

    /// Forgets a session whose process is gone.
    pub(crate) fn forget_session(&mut self, session_id: SessionId) {
        self.waiting
            .retain(|(session, _), _| *session != session_id);
    }
}

impl ClaudeHelperHook {
    /// The inbound guard runs again after a blocked pipe wakes. Only rebuild a wholly
    /// unsent answer, and only when at least one item was removed from the batch.
    pub(crate) async fn write(
        self,
        live: &LiveClaudeSession,
        request: ClaudeInboundRequestId,
        messages: PendingAnswer,
    ) -> bool {
        let pending = Arc::new(Mutex::new(messages));
        let account = live.admitted_provider_account_id();
        let attempt = loop {
            let answer = {
                let mut pending = lock(&pending);
                pending.changed = false;
                // Dropping the caller after dispatch can leave a partial frame.
                pending.receipt = MessageReceipt::Unanswered { priority: false };
                self.answer(pending.messages.words())
            };
            let mut guarded = request.clone();
            let batch = Arc::clone(&pending);
            let tool = guarded.tool.take();
            guarded.tool = Some(Arc::new(move || {
                if tool.as_ref().is_some_and(|current| !current()) {
                    return false;
                }
                let mut pending = lock(&batch);
                pending.changed = pending.messages.remove_stale();
                !pending.changed
            }));
            let attempt = live
                .channel
                .answer_inbound_request(guarded, Ok(raw_answer(&answer)))
                .await;
            if let ClaudeWriteAttempt::Failed {
                delivery: ClaudeWriteDelivery::Unsent,
                cause,
            } = &attempt
            {
                // A substitute tool denial never includes these words, even if
                // the denial itself is cut short.
                let mut pending = lock(&pending);
                pending.receipt = MessageReceipt::Returned;
                if cause.kind() == std::io::ErrorKind::Interrupted
                    && !request.withdrawn.is_cancelled()
                    && pending.changed
                {
                    continue;
                }
            }
            break attempt;
        };
        let sent =
            finish_claude_answer(&*live.channel, &live.session_id, &account, request, attempt)
                .await
                == Ok(true);
        let mut pending = lock(&pending);
        if sent {
            pending.receipt = MessageReceipt::Taken(pending.messages.run_id);
        }
        let receipt = pending.receipt;
        pending.messages.settle(receipt);
        sent
    }

    fn answer(&self, words: Option<String>) -> ClaudeHookAnswer {
        match (self, words) {
            (Self::Held, words) => ClaudeHookAnswer::Deny {
                reason: words.unwrap_or_else(|| ClaudeMcpGrant::WITHHELD.to_owned()),
            },
            (Self::AfterTool, Some(context)) => ClaudeHookAnswer::AddContext {
                hook_event_name: "PostToolUse",
                context,
            },
            (Self::Stop, Some(reason)) => ClaudeHookAnswer::Block { reason },
            (Self::AfterTool | Self::Stop, None) => ClaudeHookAnswer::Pass,
        }
    }
}
