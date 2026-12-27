//! The refusals of a workflow save: a document that breaks a rule, a tool binding that does not
//! read as one, and a save based on a version that is no longer the latest.

use serde_json::json;
use sidekicks_contracts::jsonrpc::issue::{Issue, IssuePathSegment};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::refusals::{
    WorkflowDefinitionFinding, WorkflowDefinitionRefusedDetails,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::writer::WriteError;
use sidekicks_store::database::writer::messages::WriteJobFailure;

use super::store::WorkflowDefinitionStoreError;

/// A write must leave the workflow small enough for a complete definition read.
#[derive(Debug, thiserror::Error)]
#[error("This change would make the workflow too large to open.")]
pub(super) struct DefinitionTooLarge(pub(super) &'static str);

/// A field the author can change before retrying the write or import.
pub(super) fn field_issue(field: &str, message: &str) -> DomainError {
    let issue = Issue {
        path: vec![IssuePathSegment::Member(field.to_owned())],
        message: message.to_owned(),
        params: None,
    };
    DomainError::new(message, RefusalCode::RequestParamsInvalid)
        .with_detail(json!({ "issues": [issue] }))
}

/// Why a save was refused; nothing was saved for either. Each answers its own code.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DefinitionRefusal {
    /// Another draft replaced the one the builder submitted.
    #[error("The workflow draft changed")]
    DraftChanged,
    /// The original grant ended before a save reached the writer or package resolver.
    #[error(transparent)]
    Expired(DomainError),
    /// The unchanged package locks and the warnings alone cannot fit a portable workflow.
    #[error("The workflow's package locks are too large to save.")]
    PackageLocksTooLarge,
    /// The document breaks one or more rules (`workflow.definition.refused`), every finding
    /// listed in the order the check raised them; a refusal is raised only with a finding.
    #[error("The workflow was refused with {} finding(s).", .findings.len())]
    Refused {
        /// Every finding, at least one.
        findings: Vec<WorkflowDefinitionFinding>,
    },
    /// A tool binding in the document does not read as one (`request.paramsInvalid`), refused as
    /// the request's own read refuses a value: each fault at its place in the request, a member
    /// the binding does not take, such as a policy, named at its field.
    #[error("A tool binding in the workflow does not read as one.")]
    Unreadable {
        /// Each fault, at least one.
        issues: Vec<Issue>,
    },
    /// The requested version is no longer the latest (`workflow.version.stale`).
    #[error(
        "Workflow {definition_id} is at version {}. You selected version {}.",
        .latest_version_number.get(),
        .expected_version_number.get()
    )]
    VersionStale {
        /// The workflow saved.
        definition_id: WorkflowDefinitionId,
        /// The version the caller selected.
        expected_version_number: SafeInt<1>,
        /// The workflow's latest version.
        latest_version_number: SafeInt<1>,
    },
}

impl From<DefinitionRefusal> for DomainError {
    fn from(refusal: DefinitionRefusal) -> Self {
        let message = refusal.to_string();
        match refusal {
            DefinitionRefusal::DraftChanged => {
                DomainError::new(message, RefusalCode::WorkflowDraftChanged)
            }
            DefinitionRefusal::Expired(reason) => reason,
            DefinitionRefusal::PackageLocksTooLarge => field_issue("codeLocks", &message),
            DefinitionRefusal::Refused { findings } => {
                let details = WorkflowDefinitionRefusedDetails {
                    findings: BoundedVec::new(findings)
                        .expect("a save is refused only with at least one finding"),
                };
                DomainError::new(message, RefusalCode::WorkflowDefinitionRefused)
                    .with_detail(details)
            }
            DefinitionRefusal::Unreadable { issues } => {
                DomainError::new(message, RefusalCode::RequestParamsInvalid)
                    .with_detail(json!({ "issues": issues }))
            }
            DefinitionRefusal::VersionStale {
                definition_id,
                expected_version_number,
                latest_version_number,
            } => DomainError::new(message, RefusalCode::WorkflowVersionStale).with_detail(json!({
                "definitionId": definition_id,
                "expectedVersionNumber": expected_version_number,
                "latestVersionNumber": latest_version_number,
            })),
        }
    }
}

/// The finding shared by the read check and the writer’s refused name check.
pub(super) fn name_taken_finding() -> WorkflowDefinitionFinding {
    WorkflowDefinitionFinding::NameTaken {
        node_ids: Vec::new(),
    }
}

/// Refuses the findings whole, so the author sees them all at once.
pub(super) fn refuse_unless_empty(
    findings: Vec<WorkflowDefinitionFinding>,
) -> Result<(), super::store::WorkflowDefinitionStoreError> {
    if findings.is_empty() {
        Ok(())
    } else {
        Err(DefinitionRefusal::Refused { findings }.into())
    }
}

/// The refusal returned when another workflow has already taken the name.
pub(super) fn name_taken() -> DefinitionRefusal {
    DefinitionRefusal::Refused {
        findings: vec![name_taken_finding()],
    }
}

impl From<WorkflowDefinitionStoreError> for HandlerError {
    /// A refused document, a stale save and a workflow or version not in the library answer their
    /// refusals; any other failure is a fault in the daemon.
    fn from(error: WorkflowDefinitionStoreError) -> Self {
        if let WorkflowDefinitionStoreError::Write(WriteError::Failed(WriteJobFailure::Read(
            rusqlite::Error::FromSqlConversionFailure(_, _, source),
        ))) = &error
            && let Some(limit) = source.downcast_ref::<DefinitionTooLarge>()
        {
            return Self::Refused(field_issue(limit.0, &limit.to_string()));
        }
        match error {
            WorkflowDefinitionStoreError::Refused(refusal) => Self::Refused(refusal.into()),
            WorkflowDefinitionStoreError::NotFound(not_found) => Self::Refused(not_found.into()),
            fault @ (WorkflowDefinitionStoreError::Canonicalization(_)
            | WorkflowDefinitionStoreError::StoredDocument(_)
            | WorkflowDefinitionStoreError::Write(_)
            | WorkflowDefinitionStoreError::Database(_)
            | WorkflowDefinitionStoreError::Pool(_)
            | WorkflowDefinitionStoreError::Layout(_)
            | WorkflowDefinitionStoreError::LayoutInterrupted(_)
            | WorkflowDefinitionStoreError::ShellLineReading(_)
            | WorkflowDefinitionStoreError::BindingCheck(_)) => Self::Internal(Box::new(fault)),
        }
    }
}
