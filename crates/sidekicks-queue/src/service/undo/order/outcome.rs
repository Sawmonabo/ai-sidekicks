//! What an undo reports, including a retry that must keep a newer turn's work.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::restore::{
    SessionRestoreFailure, SessionRestoreFailures, SessionRestoreOutcome, SessionRestoreResend,
    SessionRestoreScope, SessionRestoredScope,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_session::checkpoints::restore_cuts::FilesPutBack;

use super::{ConversationCutError, HeldUndo, QueueError, UndoScope, UndoStepFailure};

/// Keeps a classified refusal when a queue step fails.
pub(super) fn queue_refusal(error: &QueueError) -> RefusalCode {
    if let QueueError::Refused(refusal) = error {
        return refusal.code;
    }
    RefusalCode::SessionRestoreFailed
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
pub(super) fn recorded_files_answer(files: FilesPutBack) -> FilesPutBack {
    let turn_since = |earlier: SessionRestoreFailure| SessionRestoreFailure {
        code: RefusalCode::SessionRestoreFailed,
        reason: NonEmptyText::new(format!(
            "{} {}",
            UndoStepFailure::SessionChanged,
            earlier.reason.as_str()
        ))
        .expect("a reason led by another has words"),
    };
    match files {
        restored @ FilesPutBack::Restored(_) => restored,
        FilesPutBack::Partial { outcome, failure } => FilesPutBack::Partial {
            outcome,
            failure: turn_since(failure),
        },
        FilesPutBack::Failed(failure) => FilesPutBack::Failed(turn_since(failure)),
    }
}

/// A failed stop prevents the cut and its file changes.
pub(super) fn failed_after_stops(scope: UndoScope<'_>, failure: &UndoStepFailure) -> HeldUndo {
    let failure = SessionRestoreFailure {
        code: RefusalCode::SessionRestoreFailed,
        reason: reason_of(failure),
    };
    let requested = scope.requested();
    let conversation = (requested != SessionRestoreScope::Files).then(|| Err(failure.clone()));
    let files = scope.files().map(|_| FilesPutBack::Failed(failure));
    HeldUndo {
        outcome: restore_outcome(requested, conversation, files),
        resend: None,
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
            resend: None,
        },
    );
    SessionRestoreOutcome::RestoreFinished {
        draft: draft.unwrap_or_default(),
        draft_files: Vec::new(),
        resend: None,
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
