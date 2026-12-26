//! An ask read back from its stored row: the columns every read of asks selects, each read as its
//! type, the holder and the answer it joined.

use rusqlite::Row;
use rusqlite::types::Type;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::approval::{
    ApprovalDecision, ApprovalRequestId, ApprovalScope, RememberedScope, RememberedScopeKind,
};
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::{ClientUuid, UuidTextForm};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowNodeId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_store::database::stored_column::{closed_word, optional_text_column, text_column};

use crate::request_create::ApprovalResourceDescriptor;
use crate::store::{StoredApprovalRequest, StoredApprovalResolution};

/// Stored text that is not a device id.
#[derive(Debug, thiserror::Error)]
#[error("the stored device id is not a device id")]
struct NotADeviceId;

/// Stored text that is not a SHA-256 in lower-case hex.
#[derive(Debug, thiserror::Error)]
#[error("the stored digest is not a SHA-256 in lower-case hex")]
struct NotASha256Hex;

/// Stored text that is empty where its column holds text.
#[derive(Debug, thiserror::Error)]
#[error("the stored text is empty")]
struct EmptyStoredText;

fn non_empty_text(text: String) -> Result<NonEmptyText, EmptyStoredText> {
    NonEmptyText::new(text).ok_or(EmptyStoredText)
}

/// The ask a row of [`SELECT_REQUESTS_SQL`](crate::store::SELECT_REQUESTS_SQL)'s columns holds;
/// fails as a column does not read.
pub(crate) fn stored_request_of(row: &Row<'_>) -> rusqlite::Result<StoredApprovalRequest> {
    // Written by the create from a typed descriptor, so it reads back as one.
    let resource_descriptor: ApprovalResourceDescriptor =
        text_column(row, 6, |text| serde_json::from_str(&text))?;
    let ask_id = optional_text_column(row, 7, non_empty_text)?;
    let session_shape: Option<SessionShape> = optional_text_column(row, 22, closed_word)?;
    let standing_allow_offered = resource_descriptor.standing_allow_offered;
    let project_scope_offered = standing_allow_offered
        && resource_descriptor.project_scope_offered
        && ask_id.is_some()
        && session_shape == Some(SessionShape::Project);
    Ok(StoredApprovalRequest {
        approval_request_id: text_column(row, 0, |text| ApprovalRequestId::new(&text))?,
        session_id: text_column(row, 1, |text| SessionId::new(&text))?,
        holder: holder_of(row)?,
        requested_by: text_column(row, 3, non_empty_text)?,
        category: text_column(row, 4, closed_word)?,
        scope: text_column(row, 5, ApprovalScope::new)?,
        resource_descriptor,
        ask_id,
        tool_call_id: optional_text_column(row, 23, ToolCallId::new)?,
        input_digest: optional_text_column(row, 24, |text| {
            Sha256Hex::new(text).ok_or(NotASha256Hex)
        })?,
        state: text_column(row, 8, closed_word)?,
        created_at: text_column(row, 9, WireInstant::try_from)?,
        updated_at: text_column(row, 10, WireInstant::try_from)?,
        standing_allow_offered,
        project_scope_offered,
        resolution: resolution_of(row)?,
    })
}

// The run, or the workflow run, wait and node, of whichever holds the ask; the table's check holds
// exactly one.
fn holder_of(row: &Row<'_>) -> rusqlite::Result<ApprovalHolder> {
    let run_id = optional_text_column(row, 2, |text| RunId::new(&text))?;
    let workflow_run_id = optional_text_column(row, 25, |text| WorkflowRunId::new(&text))?;
    let wait_id = optional_text_column(row, 26, |text| UuidTextForm::new(&text))?;
    let node_id = optional_text_column(row, 27, |text| {
        WorkflowNodeId::new(text).ok_or(EmptyStoredText)
    })?;
    match (run_id, workflow_run_id, wait_id) {
        (Some(run_id), None, None) if node_id.is_none() => Ok(ApprovalHolder::Run { run_id }),
        (None, Some(workflow_run_id), Some(wait_id)) => Ok(ApprovalHolder::Wait {
            workflow_run_id,
            wait_id,
            node_id,
        }),
        (Some(_) | None, _, _) => Err(rusqlite::Error::FromSqlConversionFailure(
            2,
            Type::Text,
            Box::new(StoredHolderError),
        )),
    }
}

/// A stored ask naming not exactly one holder, which the table's check refuses.
#[derive(Debug, thiserror::Error)]
#[error("the stored approval request names not exactly one of a run and a workflow wait")]
struct StoredHolderError;

// A resolution row's columns are all NOT NULL, so its device id tells whether it joined; once it
// did, a missing column fails the read.
fn resolution_of(row: &Row<'_>) -> rusqlite::Result<Option<StoredApprovalResolution>> {
    let Some(device_id) =
        optional_text_column(row, 11, |text| DeviceId::new(text).ok_or(NotADeviceId))?
    else {
        return Ok(None);
    };
    let decision: ApprovalDecision = text_column(row, 13, closed_word)?;
    Ok(Some(StoredApprovalResolution {
        device_id,
        client_resolution_id: text_column(row, 12, ClientUuid::new)?,
        decision,
        effective_scope: text_column(row, 14, ApprovalScope::new)?,
        remembered_scope: rule_scope_of(row, 15, decision)?,
        asked_scope: rule_scope_of(row, 17, decision)?,
        terminal: optional_text_column(row, 28, |text| serde_json::from_str(&text))?,
        edited_action: optional_text_column(row, 19, non_empty_text)?,
        decline_reason: optional_text_column(row, 20, non_empty_text)?,
        resolved_at: text_column(row, 21, WireInstant::try_from)?,
    }))
}

// A rule's reach and subject, read from the column at `kind_at` and the one after it; its sense
// follows the decision.
fn rule_scope_of(
    row: &Row<'_>,
    kind_at: usize,
    decision: ApprovalDecision,
) -> rusqlite::Result<Option<RememberedScope>> {
    let kind: Option<RememberedScopeKind> = optional_text_column(row, kind_at, closed_word)?;
    let pattern = optional_text_column(row, kind_at + 1, non_empty_text)?;
    Ok(match (kind, pattern) {
        (Some(kind), Some(pattern)) => Some(RememberedScope {
            kind,
            pattern,
            sense: decision.remembered_sense(),
        }),
        (None, _) | (_, None) => None,
    })
}
