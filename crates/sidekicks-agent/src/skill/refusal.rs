//! The refusals an editor can answer, with a path or cause for its own row.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::skill::{
    SkillPathRefusedDetails, SkillPathRefusedReason, SkillWriteRefusedDetails,
    SkillWriteRefusedReason,
};
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;

/// A fault in the store or service. Only the daemon log receives its detail.
pub(super) fn internal(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> HandlerError {
    HandlerError::Internal(error.into())
}

/// A skill that no longer has a record.
pub(super) fn missing() -> HandlerError {
    DomainError::new(
        "This skill is no longer in the list.",
        RefusalCode::SkillNotFound,
    )
    .into()
}

/// A file that the editor cannot open.
pub(super) fn unreadable() -> HandlerError {
    DomainError::new(
        "This file could not be read.",
        RefusalCode::SkillFileUnreadable,
    )
    .into()
}

/// A listed file that cannot be shown as text.
pub(super) fn not_utf8() -> HandlerError {
    DomainError::new("This file is not UTF-8 text.", RefusalCode::SkillNotUtf8).into()
}

/// An invalid filename or folder supplied by the editor.
pub(super) fn path_refused(path: &str, reason: SkillPathRefusedReason) -> HandlerError {
    let message = match reason {
        SkillPathRefusedReason::EmptyName => {
            "Choose a name that includes a letter from A to Z or a number."
        }
        SkillPathRefusedReason::EscapesFolder => "The file must stay inside the skill folder.",
        SkillPathRefusedReason::DuplicatePath => "That path is already in use.",
        SkillPathRefusedReason::NamesEntryFile => "Edit SKILL.md in the skill editor.",
        SkillPathRefusedReason::NotListed => "That file or folder is no longer listed.",
    };
    DomainError::new(message, RefusalCode::SkillPathRefused)
        .with_detail(SkillPathRefusedDetails {
            path: BoundedText::new(path.to_owned()).expect("the request already bounds the path"),
            reason,
        })
        .into()
}

/// A write that would replace another edit or change a read-only field.
pub(super) fn write_refused(reason: SkillWriteRefusedReason) -> HandlerError {
    let message = match reason {
        SkillWriteRefusedReason::FolderChanged => "This folder changed. Reopen it before saving.",
        SkillWriteRefusedReason::NameReadOnly => "Rename this folder in its provider.",
        SkillWriteRefusedReason::PluginReadOnly => {
            "This skill belongs to a plugin and is read-only."
        }
        SkillWriteRefusedReason::NotOrphaned => "This skill already has a folder.",
    };
    DomainError::new(message, RefusalCode::SkillWriteRefused)
        .with_detail(SkillWriteRefusedDetails { reason })
        .into()
}
