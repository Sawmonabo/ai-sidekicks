//! Eligibility for one app-authored continuation, checked on read and in the queue write.
//! A daemon restart never derives a grant from this history.

use std::borrow::Cow;
use std::sync::LazyLock;

use sidekicks_contracts::agent::provider_binding::AgentBindingChangeSource;
use sidekicks_contracts::approval::ApprovalState;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{QueueItemId, QueueItemState};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_store::database::sql_list::sql_list_of;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use crate::questions::schema::QuestionState;

// Queuing takes its own position before the guard runs. A previous auto-Continue can never
// create another wait, even if the provider immediately reports a second exhausted account.
static UNTOUCHED: LazyLock<String> = LazyLock::new(|| {
    let changed = sql_list_of(
        [
            SessionEventType::SessionArchived,
            SessionEventType::SessionClosed,
            SessionEventType::SessionRestoreCompleted,
            SessionEventType::SessionConverted,
            SessionEventType::SessionSpendLimitReached,
            SessionEventType::AgentRunRolledBack,
            SessionEventType::AgentRunCompleted,
            SessionEventType::AgentRunFailed,
            SessionEventType::AgentRunInterrupted,
            SessionEventType::AgentRunStopped,
            SessionEventType::AgentTurnStarted,
            SessionEventType::AgentInterventionRequested,
            SessionEventType::UserMessageSent,
            SessionEventType::UserMessageMoved,
            SessionEventType::QuestionAsked,
            SessionEventType::ApprovalRequested,
            SessionEventType::AgentRunRecoveryRequested,
            SessionEventType::AgentRunUsageCreditsChoiceRequested,
        ]
        .map(SessionEventType::as_str),
    );
    let following = serde_json::to_value(AgentBindingChangeSource::CurrentAccount)
        .expect("an account change source serializes");
    format!(
        "SELECT 1 FROM sessions s JOIN session_events e ON e.session_id = s.id
         WHERE s.id = @session AND s.state = '{}' AND s.workflow_definition_id IS NULL
           AND s.scratch_for_definition_id IS NULL
           AND e.sequence = @sequence AND e.type = '{}' AND e.historical = 0
           AND e.run_id = @run
           AND EXISTS (SELECT 1 FROM queue_items WHERE target_run_id = @run
             AND device_id IS NOT NULL AND child_handle IS NULL
             AND state = '{}' AND json_extract(payload,'$.kind') = 'message')
           AND NOT EXISTS (SELECT 1 FROM queue_items WHERE target_run_id = @run
             AND json_type(payload, '$.quota') IS NOT NULL)
           AND NOT EXISTS (SELECT 1 FROM queue_items WHERE session_id = @session
             AND child_handle IS NULL AND state = '{}' AND id <> @item)
           AND NOT EXISTS (SELECT 1 FROM questions WHERE session_id = @session
             AND state IN ('{}','{}'))
           AND NOT EXISTS (SELECT 1 FROM approval_requests WHERE session_id = @session
             AND state = '{}')
           AND NOT EXISTS (SELECT 1 FROM session_events later
             WHERE later.session_id = @session AND later.sequence > @sequence AND (
               later.type IN ({changed}) OR (later.type = '{}' AND later.run_id IS NOT
                 (SELECT target_run_id FROM queue_items WHERE id = @item))
               OR (later.type = '{}' AND json_extract(later.payload, '$.queueItemId') IS NOT @item)
               OR (later.type = '{}'
                 AND json_extract(later.payload, '$.source') IS NOT '{}')))",
        <&'static str>::from(SessionState::Active),
        SessionEventType::AgentRunFailed.as_str(),
        <&'static str>::from(QueueItemState::Admitted),
        <&'static str>::from(QueueItemState::Queued),
        <&'static str>::from(QuestionState::Open),
        <&'static str>::from(QuestionState::WaitingForRun),
        <&'static str>::from(ApprovalState::Pending),
        SessionEventType::AgentRunQueued.as_str(),
        SessionEventType::AgentQueueItemCreated.as_str(),
        SessionEventType::AgentProviderBindingChanged.as_str(),
        following
            .as_str()
            .expect("a change source is a closed word"),
    )
});

/// The exact lead failure is still eligible and no one has intervened in the meantime.
pub fn quota_wait_guard(
    session_id: SessionId,
    run_id: RunId,
    sequence: i64,
    item: QueueItemId,
) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(UNTOUCHED.as_str()),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session_id.text().as_str()),
            text_binding("@run", run_id.text().as_str()),
            ("@sequence".into(), sequence.into()),
            text_binding("@item", item.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}
