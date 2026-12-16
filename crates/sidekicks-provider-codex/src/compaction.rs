//! Codex compaction: the person's `/compact` sent as `thread/compact/start` on a session's
//! conversation, which Codex answers at once and runs in a turn of its own, `applied` only once the
//! compaction item's `item/completed` in that turn proves the compacted history replaced the old
//! one; that compaction on the session's task, from its mark through the turns it holds until one
//! is proven its, to that turn's end (`turn`); and every compaction item of the session's
//! conversation, with its row and the readings it holds back (`item`).

use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Map, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::compaction::{CompactionAnswer, CompactionFailure};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::compaction_wait::PendingCompactionRegistry;
use sidekicks_provider::driver::contract::error::read_provider_words;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_std::error_description::describe_error;
use tokio::sync::oneshot;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{THREAD_COMPACT_START_METHOD, ThreadCompactStartParams};
use crate::compaction::turn::CodexCompactionWithdrawal;
use crate::delivery::memory::CodexDeliveryMemory;
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::session::calls::wait_for_codex_turns;
use crate::session::errors::CodexError;
use crate::session::inbound::{CodexSessionInbound, CodexSessionInboundSender};
use crate::session::lifecycle_call::{
    CodexConversationReading, CodexLifecycleCall, call_codex_lifecycle,
};
use crate::transport::connection::CodexAppServerConnection;

pub(crate) mod bound;
pub(crate) mod item;
pub(crate) mod turn;

/// The id the next compaction call marks its compaction with.
static NEXT_COMPACTION_ID: AtomicU64 = AtomicU64::new(1);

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

/// One call's compaction mark on its session's task, held from before the mark is asked for:
/// dropped while still owed, as a call dropped before its wait settled is, it withdraws its mark,
/// a turn the mark holds staying held with no call waiting.
pub(crate) struct CodexCompactionMark<'inbound> {
    inbound: &'inbound CodexSessionInboundSender,
    // The id the mark carries, so this call's withdrawal never clears another call's mark.
    compaction_id: u64,
    // Cleared once nothing was marked, once the wait settled, since the mark is then gone or its
    // turn's, or once the call withdrew it itself.
    is_owed: bool,
}

impl<'inbound> CodexCompactionMark<'inbound> {
    /// Asks the session's task `inbound` reaches to mark a compaction, the mark held before the
    /// ask goes, and answers it with the conversation's reading; `None` while a turn of the
    /// session is in flight, nothing marked. Fails as the session's task let its record go.
    pub(crate) async fn begin(
        inbound: &'inbound CodexSessionInboundSender,
    ) -> Result<Option<(Self, CodexConversationReading)>, CodexError> {
        let compaction_id = NEXT_COMPACTION_ID.fetch_add(1, Ordering::Relaxed);
        let mut mark = Self {
            inbound,
            compaction_id,
            is_owed: true,
        };
        let begun = call_codex_lifecycle(inbound, |reply| CodexLifecycleCall::BeginCompaction {
            compaction_id,
            reply,
        })
        .await;
        // The task marks only a reading it can send on; a task that let its record go holds none.
        mark.is_owed = matches!(&begun, Ok(Some(reading)) if reading.connection.is_ok());
        Ok(begun?.map(|reading| (mark, reading)))
    }
}

/// Sends `thread/compact/start` on `connection`, the wait armed first, for the compaction `mark`
/// holds, and answers `applied` only on the compaction item's completion in its proven turn. While
/// it waits for a turn, none taken within the request deadline, counted from the end of a turn it
/// gave back while that turn ran, ends it `failed {providerError}`,
/// or in the words of the turn it last gave back where that turn failed; every other end is
/// `failed` with its reason, reported as a diagnostic.
pub(crate) async fn dispatch_codex_compaction(
    connection: &CodexAppServerConnection,
    mut mark: CodexCompactionMark<'_>,
    pending_compactions: &PendingCompactionRegistry,
    target: CodexCompactionTarget<'_>,
) -> CompactionAnswer {
    let wait = pending_compactions.arm(target.wait_key);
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
        // A request written but unanswered may still have queued the compaction; any other
        // failure is Codex's refusal or never reached Codex, so none was queued.
        let withdrawal = if matches!(error, CodexError::Unanswered { .. }) {
            CodexCompactionWithdrawal::CallEnded
        } else {
            CodexCompactionWithdrawal::SendFailed
        };
        request_compaction_withdrawal(mark.inbound, mark.compaction_id, withdrawal).await;
        mark.is_owed = false;
        report_compaction_end(
            &target,
            &describe_error(&error),
            CompactionFailure::ProviderError,
        );
        return CompactionAnswer::Failed {
            reason: CompactionFailure::ProviderError,
            detail: read_request_refusal(&error),
        };
    }
    let mut settled = pin!(wait.settled());
    let compaction_id = mark.compaction_id;
    // The settle is read first: the session's task settles the wait before it clears the mark,
    // which answers the turn waits.
    let terminal = loop {
        // A turn given back while it still ran is Codex's own to finish: the deadline starts at
        // its end, so a compaction Codex still runs is never failed by this clock.
        let given_back_ended = tokio::select! {
            biased;
            terminal = &mut settled => break terminal,
            ended = wait_for_codex_turns(
                mark.inbound,
                CodexTurnWait::CompactionGivenBackTurnEnded { compaction_id },
                None,
            ) => ended,
        };
        if !matches!(given_back_ended, Ok(true)) {
            break (&mut settled).await;
        }
        let deadline = CodexTurnEndDeadline::for_request();
        let taken = tokio::select! {
            biased;
            terminal = &mut settled => break terminal,
            taken = wait_for_codex_turns(
                mark.inbound,
                CodexTurnWait::CompactionTurnTaken { compaction_id },
                Some(&deadline),
            ) => taken,
        };
        if !matches!(taken, Ok(true))
            && request_compaction_withdrawal(
                mark.inbound,
                compaction_id,
                CodexCompactionWithdrawal::TurnOverdue,
            )
            .await
        {
            mark.is_owed = false;
            report_compaction_end(
                &target,
                "codex started no compaction turn within the request deadline",
                CompactionFailure::ProviderError,
            );
            return CompactionAnswer::Failed {
                reason: CompactionFailure::ProviderError,
                detail: None,
            };
        }
        // A turn was taken, or the compaction ended, its wait settled: the wait rides that turn
        // until its give-back.
        let given_back = tokio::select! {
            biased;
            terminal = &mut settled => break terminal,
            given_back = wait_for_codex_turns(
                mark.inbound,
                CodexTurnWait::CompactionTurnGivenBack { compaction_id },
                None,
            ) => given_back,
        };
        // A task that let its record go released the wait as it went.
        if !matches!(given_back, Ok(true)) {
            break (&mut settled).await;
        }
    };
    mark.is_owed = false;
    let failure_detail = terminal.failure_detail();
    let answer = terminal.into_answer();
    if let (Some(failure_detail), CompactionAnswer::Failed { reason, .. }) =
        (failure_detail, &answer)
    {
        report_compaction_end(&target, failure_detail, *reason);
    }
    answer
}

impl Drop for CodexCompactionMark<'_> {
    fn drop(&mut self) {
        if !self.is_owed {
            return;
        }
        let (reply, _unheard) = oneshot::channel();
        // A task that ended let its record go, and the compaction with it.
        let _gone = self.inbound.push(CodexSessionInbound::Lifecycle(
            CodexLifecycleCall::WithdrawCompaction {
                compaction_id: self.compaction_id,
                withdrawal: CodexCompactionWithdrawal::CallEnded,
                reply,
            },
        ));
    }
}

/// Forgets the session's compaction, its open compaction item and a turn it let go whose run is
/// still owed its opening, which no frame of theirs ends any longer: the session's process ended,
/// or the session moved off the conversation.
pub(crate) fn forget_codex_compaction(memory: &mut CodexDeliveryMemory) {
    memory.compaction = None;
    memory.compaction_item = None;
    memory.self_started_turn_opening = None;
}

// Asks the session's task to withdraw the compaction `compaction_id` as `withdrawal` allows;
// `true` when it did, `false` once it holds a turn or ended, its wait settled.
async fn request_compaction_withdrawal(
    inbound: &CodexSessionInboundSender,
    compaction_id: u64,
    withdrawal: CodexCompactionWithdrawal,
) -> bool {
    let withdrawn = call_codex_lifecycle(inbound, |reply| CodexLifecycleCall::WithdrawCompaction {
        compaction_id,
        withdrawal,
        reply,
    })
    .await;
    // A task that let its record go released the wait as it went, which the caller then reads.
    matches!(withdrawn, Ok(true))
}

// Codex's words in its error answer to the request; `None` for a request that failed otherwise.
fn read_request_refusal(
    error: &CodexError,
) -> Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    let CodexError::ProviderRequest { message, .. } = error else {
        return None;
    };
    read_provider_words(message)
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
