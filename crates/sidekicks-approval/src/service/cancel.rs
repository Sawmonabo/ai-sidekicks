//! The cancels of pending asks: a run's end, a session's close and a provider's take-back each
//! settle the asks they leave open with one `approval.canceled` apiece, and every wait on a
//! canceled run's card hears it. Removing a server cancels its pending tool calls too.

use std::borrow::Cow;

use sidekicks_contracts::approval::events::ApprovalCanceledPayload;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::approval::{ApprovalRequestId, ApprovalState};
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::driver::session_control::ResumedRequests;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, json_list_binding};
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventDraftError, SessionEventLinkage,
};
use sidekicks_workflow::runs::record::chain_question_waiting_condition;

use super::{
    ApprovalService, ApprovalServiceError, PENDING_GUARD_INDEX, RaisedCardKey,
    RaisedRequestSettlement,
};
use crate::refusals::approval_persistence_unavailable;
use crate::store::{ApprovalSettlement, StoredApprovalRequest, settle_pending_statement};

impl ApprovalService {
    /// Cancels every ask the run still holds pending, one `approval.canceled` each and no
    /// resolution row; an ask answered meanwhile keeps its answer. A failed cancel does not stop
    /// the rest, and whatever the cancels returned, every wait on a card of the run settles
    /// canceled, a card whose row is gone among them. Fails with every cancel's failure once all
    /// have run.
    pub async fn cancel_pending_for_run(
        &self,
        run_id: RunId,
    ) -> Result<(), SettleFailures<ApprovalServiceError>> {
        let canceled = match self
            .read(move |reader| reader.list_pending_for_run(&run_id))
            .await
        {
            Ok(pending) => self.cancel_all(&pending).await,
            Err(failure) => Err(SettleFailures::One(failure)),
        };
        self.release_canceled_waits(run_id);
        canceled
    }

    fn release_canceled_waits(&self, run_id: RunId) {
        self.raised_cards.settle_where(
            |key| key.run_id == Some(run_id),
            RaisedRequestSettlement::Canceled,
        );
    }

    /// Wake only the cards the committed recovery write canceled. Reattached cards and
    /// arrivals after the read still have their own answer.
    pub fn release_canceled_card_wait(
        &self,
        run_id: impl Into<Option<RunId>>,
        approval_request_id: ApprovalRequestId,
    ) {
        self.raised_cards.settle_all(
            &RaisedCardKey {
                run_id: run_id.into(),
                approval_request_id,
            },
            RaisedRequestSettlement::Canceled,
        );
    }

    /// Cancels every ask the session's runs still hold pending, as
    /// [`ApprovalService::cancel_pending_for_run`] does for one run; its runs are not moved, since
    /// every provider leg of a closed session ended before its close. A workflow wait's card is
    /// left to its wait, which closes it with its answer, its withdraw or the restart settle.
    pub(crate) async fn cancel_pending_for_session(
        &self,
        session_id: SessionId,
    ) -> Result<(), SettleFailures<ApprovalServiceError>> {
        let pending = self
            .read(move |reader| reader.list_pending_for_session(&session_id))
            .await
            .map_err(SettleFailures::One)?;
        self.cancel_all(&pending).await
    }

    /// On restart settle unheld workflow cards and terminal cards with no original caller.
    /// Attempt each cancellation even after a failure.
    pub async fn cancel_unheld_wait_asks(
        &self,
        session_id: SessionId,
    ) -> Result<(), SettleFailures<ApprovalServiceError>> {
        let mut unheld = self
            .read(move |reader| reader.list_unheld_wait_requests(&session_id))
            .await
            .map_err(SettleFailures::One)?;
        unheld.retain(|card| {
            card.resource_descriptor.terminal.is_none()
                || !self.raised_cards.is_armed(&super::RaisedCardKey {
                    run_id: card.holder.run_id(),
                    approval_request_id: card.approval_request_id,
                })
        });
        self.cancel_all(&unheld).await
    }

    async fn cancel_all(
        &self,
        pending: &[StoredApprovalRequest],
    ) -> Result<(), SettleFailures<ApprovalServiceError>> {
        let mut outcomes = Vec::with_capacity(pending.len());
        for request in pending {
            outcomes.push(self.cancel(request).await.map(drop));
        }
        settle_all(outcomes, "canceling pending approval requests").map(drop)
    }

    /// Cancels one pending ask with one `approval.canceled`, and answers whether this cancel
    /// settled it; an answer that landed first keeps it. Fails when the cancel was not kept.
    pub(crate) async fn cancel(
        &self,
        request: &StoredApprovalRequest,
    ) -> Result<bool, ApprovalServiceError> {
        let (statement, draft) = cancellation(request)?;
        let linkage = SessionEventLinkage {
            transactional_prelude: vec![statement],
            ..SessionEventLinkage::default()
        };
        match self.events.append(draft, linkage).await {
            Ok(_receipt) => {
                self.release_canceled_card_wait(
                    request.holder.run_id(),
                    request.approval_request_id,
                );
                Ok(true)
            }
            Err(failure) if failure.refused_statement_index() == Some(PENDING_GUARD_INDEX) => {
                Ok(false)
            }
            Err(failure) => Err(ApprovalServiceError::Cancel(failure)),
        }
    }

    /// Cancels every pending card and discards orphaned answers for this binding in the
    /// removal's write. Fails without releasing waiters if that write fails.
    pub(crate) async fn commit_server_removal(
        &self,
        binding: &McpServerBindingRef,
        rows: &[WriteStatement],
        revocations: &[SessionEventDraft],
    ) -> Result<(), ApprovalServiceError> {
        loop {
            let name = binding.server_name().as_str().to_owned();
            let cards = self
                .read(move |reader| reader.list_server_cards(&name))
                .await?;
            let (pending, orphaned): (Vec<_>, Vec<_>) = cards
                .into_iter()
                .filter(|card| card.resource_descriptor.tool_server.as_ref() == Some(binding))
                .partition(|card| card.state == ApprovalState::Pending);
            let (mut statements, mut drafts): (Vec<_>, Vec<_>) = pending
                .iter()
                .map(cancellation)
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .unzip();
            if !orphaned.is_empty() {
                let ids: Vec<_> = orphaned
                    .iter()
                    .map(|card| card.approval_request_id)
                    .collect();
                statements.push(WriteStatement {
                    sql: Cow::Borrowed(
                        "DELETE FROM approval_orphaned_answers
                         WHERE approval_request_id IN (SELECT value FROM json_each(@ids))",
                    ),
                    bindings: StatementBindings::Named(vec![json_list_binding("@ids", &ids)]),
                    expected_row_count: None,
                });
            }
            statements.extend_from_slice(rows);
            drafts.extend_from_slice(revocations);
            if drafts.is_empty() {
                self.writer
                    .write(statements)
                    .await
                    .map_err(approval_persistence_unavailable)?;
                return Ok(());
            }
            let appends = drafts
                .into_iter()
                .map(|draft| {
                    let linkage = SessionEventLinkage {
                        transactional_prelude: std::mem::take(&mut statements),
                        ..SessionEventLinkage::default()
                    };
                    (draft, linkage)
                })
                .collect();
            match self.events.append_together(appends).await {
                Ok(_) => {
                    for card in &pending {
                        self.release_canceled_card_wait(
                            card.holder.run_id(),
                            card.approval_request_id,
                        );
                        if let Some(run_id) = card.holder.run_id() {
                            self.run_holds.spawn_reconcile(run_id);
                        }
                    }
                    return Ok(());
                }
                // Each lost guard removes at least one pending card. The rule writer prevents
                // new cards on this binding until the commit completes.
                Err(error)
                    if error
                        .refused_statement_index()
                        .is_some_and(|i| i < pending.len()) => {}
                Err(error) => return Err(ApprovalServiceError::Cancel(error)),
            }
        }
    }
}

/// Prepares each pending run ask's guarded cancellation for the write replacing those waits.
pub fn pending_run_cancellations(
    reader: &rusqlite::Connection,
    run_id: RunId,
    retained: &ResumedRequests,
) -> Result<Vec<(ApprovalRequestId, WriteStatement, SessionEventDraft)>, ApprovalServiceError> {
    crate::store::ApprovalRequestReader::new(reader)
        .list_pending_for_run(&run_id)?
        .iter()
        .filter(|request| {
            !request
                .ask_id
                .as_ref()
                .is_some_and(|id| retained.approvals.contains(id))
        })
        .map(|request| {
            let (statement, event) = cancellation(request)?;
            Ok((request.approval_request_id, statement, event))
        })
        .collect()
}

fn cancellation(
    request: &StoredApprovalRequest,
) -> Result<(WriteStatement, SessionEventDraft), SessionEventDraftError> {
    let canceled_at = WireInstant::now();
    let payload = ApprovalCanceledPayload {
        session_id: request.session_id,
        holder: request.holder.clone(),
        approval_request_id: request.approval_request_id,
        category: request.category,
        scope: request.scope.clone(),
    };
    let draft = SessionEventDraft::new(payload, SessionEvent::ApprovalCanceled)?;

    let mut statement = settle_pending_statement(
        &request.approval_request_id,
        ApprovalSettlement::Canceled,
        &canceled_at,
    );
    // A step or trigger can join the chain between the withdrawal read and its write.
    if matches!(request.holder, ApprovalHolder::Wait { node_id: None, .. }) {
        statement.sql = Cow::Owned(format!(
            "{} AND NOT {}",
            statement.sql,
            chain_question_waiting_condition("approval_requests.workflow_run_id"),
        ));
    }
    Ok((statement, draft.with_occurred_at(canceled_at)))
}
