//! What an undo reports, including a retry that must keep a newer turn's work.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreFailures, SessionRestoreOutcome, SessionRestoreResend,
    SessionRestoreScope, SessionRestoredScope,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_session::checkpoints::restore_cuts::FilesPutBack;

use super::{
    ConversationCutError, HeldUndo, QueueError, RecordedConversation, UndoScope, UndoStepFailure,
};

/// Keeps a classified refusal when a queue step fails.
pub(super) fn queue_refusal(error: &QueueError) -> RefusalCode {
    if let QueueError::Refused(refusal) = error {
        return refusal.code;
    }
    RefusalCode::SessionRestoreFailed
}

/// Preserve the restore result when opening the next lead turn failed separately.
pub(super) fn after_release(
    session_id: SessionId,
    outcome: SessionRestoreOutcome,
    is_resent: bool,
    released: Result<(), QueueError>,
) -> SessionRestoreOutcome {
    match released {
        Ok(()) => outcome,
        Err(error) if is_resent => SessionRestoreOutcome::ResendUnapplied {
            code: queue_refusal(&error),
            reason: reason_of(&error),
        },
        Err(error) => {
            // The hold is let go whatever the release answers; what failed is the opening of the
            // lead's next turn, which the session's next send opens.
            tracing::error!(
                session_id = %session_id,
                error = &error as &(dyn std::error::Error + 'static),
                "opening the lead's next turn after an undo failed"
            );
            outcome
        }
    }
}

/// Selects the same refusal for a failed cut before or after other work stopped.
pub(super) fn cut_refusal(error: &ConversationCutError) -> RefusalCode {
    match error {
        ConversationCutError::Queue(error) => queue_refusal(error),
        ConversationCutError::MessageMissing(_) => RefusalCode::SessionRestoreMessageMissing,
        ConversationCutError::FileGone(_) => RefusalCode::SessionRestoreFileGone,
        ConversationCutError::Superseded => RefusalCode::SessionCheckpointSuperseded,
        ConversationCutError::Damaged => RefusalCode::SessionCheckpointDamaged,
        ConversationCutError::NoCheckpoint { source: Some(_) } => {
            RefusalCode::SessionEventCursorUnresolvable
        }
        ConversationCutError::NoCheckpoint { source: None }
        | ConversationCutError::MessageNotQueued => RefusalCode::SessionCheckpointNotFound,
        ConversationCutError::Rollback(_)
        | ConversationCutError::TurnOpen { .. }
        | ConversationCutError::CompanionRefused { .. }
        | ConversationCutError::CutPastPoint
        | ConversationCutError::NoLiveBinding
        | ConversationCutError::Fence(_)
        | ConversationCutError::Unrecorded(_)
        | ConversationCutError::ForkUnrecorded(_) => RefusalCode::SessionRestoreFailed,
    }
}

/// Answers a retry from its recorded file results once a newer turn could own those paths.
pub(super) fn recorded_files_answer(
    files: Option<FilesPutBack>,
    is_lead_turn_started_since: bool,
) -> Option<FilesPutBack> {
    let turn_since = |earlier: Option<SessionRestoreFailure>| SessionRestoreFailure {
        code: RefusalCode::SessionRestoreFailed,
        reason: match earlier {
            Some(earlier) => NonEmptyText::new(format!(
                "{}: {}",
                UndoStepFailure::TurnSinceCut,
                earlier.reason.as_str()
            ))
            .expect("a reason led by another has words"),
            None => reason_of(&UndoStepFailure::TurnSinceCut),
        },
    };
    match (files, is_lead_turn_started_since) {
        (Some(restored @ FilesPutBack::Restored(_)), _) => Some(restored),
        (_, false) => None,
        (Some(FilesPutBack::Partial { outcome, failure }), true) => Some(FilesPutBack::Partial {
            outcome,
            failure: turn_since(Some(failure)),
        }),
        (Some(FilesPutBack::Failed(failure)), true) => {
            Some(FilesPutBack::Failed(turn_since(Some(failure))))
        }
        (None, true) => Some(FilesPutBack::Failed(turn_since(None))),
    }
}

/// Reports a failed step without losing the draft of a completed conversation cut.
pub(super) fn failed_after_stops(
    scope: UndoScope<'_>,
    failure: &UndoStepFailure,
    recorded: Option<RecordedConversation>,
) -> HeldUndo {
    let failure = SessionRestoreFailure {
        code: RefusalCode::SessionRestoreFailed,
        reason: reason_of(failure),
    };
    let requested = scope.requested();
    let conversation = (requested != SessionRestoreScope::Files).then(|| {
        if let Some(recorded) = &recorded {
            Ok(recorded.draft.clone())
        } else {
            Err(failure.clone())
        }
    });
    let files = scope.files().map(|_| FilesPutBack::Failed(failure));
    HeldUndo {
        outcome: restore_outcome(requested, conversation, files),
        resend: recorded.and_then(|recorded| recorded.resend),
    }
}

/// Combines the independent results of both restore legs.
pub(super) fn restore_outcome(
    requested: SessionRestoreScope,
    conversation: Option<Result<Vec<SessionRestoreResend>, SessionRestoreFailure>>,
    files: Option<FilesPutBack>,
) -> SessionRestoreOutcome {
    let (draft, conversation_failure) = match conversation {
        Some(Ok(draft)) => (Some(draft), None),
        Some(Err(failure)) => (None, Some(failure)),
        None => (None, None),
    };
    let (files, files_failure) = match files {
        Some(FilesPutBack::Restored(outcome)) => (Some(outcome), None),
        Some(FilesPutBack::Partial { outcome, failure }) => (Some(outcome), Some(failure)),
        Some(FilesPutBack::Failed(failure)) => (None, Some(failure)),
        None => (None, None),
    };
    let restored = match (draft.is_some(), files.is_some()) {
        (true, true) => SessionRestoredScope::ConversationAndFiles,
        (true, false) => SessionRestoredScope::Conversation,
        (false, true) => SessionRestoredScope::Files,
        (false, false) => SessionRestoredScope::Nothing,
    };
    let failures = (conversation_failure.is_some() || files_failure.is_some()).then_some(
        SessionRestoreFailures {
            conversation: conversation_failure,
            files: files_failure,
        },
    );
    SessionRestoreOutcome::RestoreFinished {
        draft: draft.unwrap_or_default(),
        draft_files: Vec::new(),
        requested,
        restored,
        files,
        failures,
    }
}

/// The error's own words for a refused step.
pub(super) fn reason_of(error: &dyn std::error::Error) -> NonEmptyText {
    NonEmptyText::new(error.to_string()).expect("every error the undo meets says why in words")
}
