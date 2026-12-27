//! A session's asks as the card reads them, pending and answered alike, read straight from this
//! machine's approval tables, a page at a time. What the card shows beyond the row, the subject its
//! standing allow names, the provider's own reason, the action it asks about, whole, and the
//! answers it may offer, is derived here from the ask as it was raised, never stored apart and
//! never read from the log. A session the daemon holds no ask for reads as none.

use rusqlite::Connection;
use sidekicks_contracts::approval::action::ApprovalAction;
use sidekicks_contracts::approval::{
    ApprovalDecision, ApprovalListRequest, ApprovalListResponse, ApprovalProjectionRow,
    ApprovalRequestId, ApprovalState, ApprovedDecision, RejectedDecision,
};
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::page::{PAGE_MAX_BYTES, count_entries_fitting_one_frame};
use sidekicks_contracts::wire::text::{NonEmptyText, is_ecmascript_whitespace};
use sidekicks_ipc::domain_error::DomainError;

use crate::refusals::approval_not_found;
use crate::store::{
    ApprovalRequestFilter, ApprovalRequestReader, StoredApprovalRequest, StoredApprovalResolution,
};

// The most asks one page carries, before its byte budget cuts it shorter.
const APPROVAL_LIST_PAGE_ROWS_MAX: usize = 256;

/// Why a session's asks could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalProjectionReadError {
    /// SQLite refused the read, or a stored column does not read as its type.
    #[error("a read of the session's approval requests failed")]
    Database(#[from] rusqlite::Error),
    /// `approval.notFound`: the ask the page continues after is not one of the session's.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// A row could not be measured for the page's byte budget.
    #[error("an approval row could not be measured")]
    Measure(#[from] serde_json::Error),
    /// The ask's state and its answer row disagree: an answered state with no answer, an answer on
    /// an unanswered state, or an answer of the other decision.
    #[error("the stored approval request {approval_request_id} is {state} with no answer to match")]
    StateAndAnswerDisagree {
        /// The ask.
        approval_request_id: ApprovalRequestId,
        /// Its stored state.
        state: &'static str,
    },
}

/// One page of the session's asks, oldest first, narrowed by state or category where `request`
/// names it and continuing after its cursor's ask: as many as fit the shared page budget, up to a
/// row bound, with the cursor of the next page where more follow. Read on `connection`, a
/// read-only connection inside a read of the daemon's read pool; the store's statement set covers
/// the read. Fails as [`ApprovalProjectionReadError`] says.
pub fn read_approval_projection(
    connection: &Connection,
    request: &ApprovalListRequest,
) -> Result<ApprovalListResponse, ApprovalProjectionReadError> {
    let filter = ApprovalRequestFilter {
        session_id: request.session_id,
        state: request.state,
        category: request.category,
        after_cursor: request.after_cursor,
    };
    // One past the bound, so a full page knows whether more follow.
    let Some(stored) = ApprovalRequestReader::new(connection)
        .list_session_requests(&filter, APPROVAL_LIST_PAGE_ROWS_MAX + 1)?
    else {
        let after_cursor = request
            .after_cursor
            .expect("only a cursor's ask can be missing from the session");
        return Err(approval_not_found(after_cursor).into());
    };
    let ids: Vec<ApprovalRequestId> = stored.iter().map(|ask| ask.approval_request_id).collect();
    let mut approvals = stored
        .into_iter()
        .map(projection_row_of)
        .collect::<Result<Vec<_>, _>>()?;
    let page_size = count_entries_fitting_one_frame(
        &approvals,
        APPROVAL_LIST_PAGE_ROWS_MAX,
        PAGE_MAX_BYTES,
        json_utf8_byte_length,
    )?;
    let has_more = approvals.len() > page_size;
    approvals.truncate(page_size);
    let next_cursor = has_more.then(|| ids[page_size - 1]);
    Ok(ApprovalListResponse {
        approvals,
        next_cursor,
    })
}

fn projection_row_of(
    stored: StoredApprovalRequest,
) -> Result<ApprovalProjectionRow, ApprovalProjectionReadError> {
    let StoredApprovalRequest {
        approval_request_id: id,
        holder,
        requested_by,
        category,
        scope,
        mut resource_descriptor,
        state,
        created_at,
        updated_at,
        standing_allow_offered,
        project_scope_offered,
        resolution,
        tool_call_id,
        session_id: _,
        ask_id: _,
        input_digest: _,
    } = stored;
    let reason = resource_descriptor
        .prompt
        .as_ref()
        .and_then(|prompt| reason_of(prompt.as_str()));
    let subject = NonEmptyText::new(resource_descriptor.subject.as_str().to_owned())
        .expect("a descriptor's subject is non-blank text");
    let project_command_prefix = resource_descriptor
        .command_rule
        .take()
        .filter(|_| project_scope_offered)
        .and_then(|offer| NonEmptyText::new(offer.project_prefix()?.to_owned()));
    // The row carries the action typed, so its descriptor record leaves it out.
    let action = resource_descriptor.action.take();
    let action = action.as_ref().map(|action| {
        let mut projected = ApprovalAction::from(action);
        projected.tool_server = resource_descriptor.tool_server.take();
        // A correction replaces the one command or path, preserving a search's pattern.
        if let Some(edit) = resolution
            .as_ref()
            .and_then(|answer| answer.edited_action.as_ref())
            && action.corrected_subject().is_some()
            && let Some(target) = projected.targets.last_mut()
        {
            edit.as_str().clone_into(target);
        }
        projected
    });
    let approval_purpose = resource_descriptor.approval_purpose.take();
    let terminal = resource_descriptor.terminal.take();
    let resource_descriptor = resource_descriptor.to_record();
    let row = match (state, resolution) {
        (ApprovalState::Pending, None) => ApprovalProjectionRow::Pending {
            id,
            holder,
            requested_by,
            category,
            scope,
            resource_descriptor,
            approval_purpose,
            terminal,
            subject,
            reason,
            action,
            tool_call_id,
            standing_allow_offered,
            project_scope_offered,
            project_command_prefix,
            created_at,
            updated_at,
            resolved_at: None,
            decision: None,
            device_id: None,
            effective_scope: None,
            remembered_scope: None,
        },
        (ApprovalState::Canceled, None) => ApprovalProjectionRow::Canceled {
            id,
            holder,
            requested_by,
            category,
            scope,
            resource_descriptor,
            approval_purpose,
            terminal,
            subject,
            reason,
            action,
            tool_call_id,
            standing_allow_offered,
            project_scope_offered,
            project_command_prefix,
            created_at,
            updated_at,
            resolved_at: None,
            decision: None,
            device_id: None,
            effective_scope: None,
            remembered_scope: None,
        },
        (
            ApprovalState::Approved,
            Some(StoredApprovalResolution {
                decision: ApprovalDecision::Approved,
                device_id,
                effective_scope,
                remembered_scope,
                resolved_at,
                terminal,
                ..
            }),
        ) => ApprovalProjectionRow::Approved {
            id,
            holder,
            requested_by,
            category,
            scope,
            resource_descriptor,
            approval_purpose,
            terminal,
            subject,
            reason,
            action,
            tool_call_id,
            standing_allow_offered,
            project_scope_offered,
            project_command_prefix,
            created_at,
            updated_at,
            resolved_at,
            decision: ApprovedDecision::Value,
            device_id,
            effective_scope,
            remembered_scope,
        },
        (
            ApprovalState::Rejected,
            Some(StoredApprovalResolution {
                decision: ApprovalDecision::Rejected,
                device_id,
                effective_scope,
                remembered_scope,
                resolved_at,
                asked_scope: _,
                client_resolution_id: _,
                terminal: _,
                edited_action: _,
                decline_reason: _,
            }),
        ) => ApprovalProjectionRow::Rejected {
            id,
            holder,
            requested_by,
            category,
            scope,
            resource_descriptor,
            approval_purpose,
            terminal,
            subject,
            reason,
            action,
            tool_call_id,
            standing_allow_offered,
            project_scope_offered,
            project_command_prefix,
            created_at,
            updated_at,
            resolved_at,
            decision: RejectedDecision::Value,
            device_id,
            effective_scope,
            remembered_scope,
        },
        (ApprovalState::Pending | ApprovalState::Canceled, Some(_))
        | (ApprovalState::Approved | ApprovalState::Rejected, Some(_) | None) => {
            return Err(ApprovalProjectionReadError::StateAndAnswerDisagree {
                approval_request_id: id,
                state: state.into(),
            });
        }
    };
    Ok(row)
}

// The provider's own line with its escape sequences and control characters taken out, so it
// cannot move the card's cursor or color it; absent where nothing readable is left.
fn reason_of(prompt: &str) -> Option<NonEmptyText> {
    let without_escapes = console::strip_ansi_codes(prompt);
    let mut readable = String::with_capacity(without_escapes.len());
    let mut is_in_control_run = false;
    // Every control character left once the escapes are gone, a line break among them.
    for character in without_escapes.chars() {
        if character.is_control() {
            if !is_in_control_run {
                readable.push(' ');
            }
            is_in_control_run = true;
        } else {
            readable.push(character);
            is_in_control_run = false;
        }
    }
    NonEmptyText::new(readable.trim_matches(is_ecmascript_whitespace).to_owned())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;
    use sidekicks_contracts::approval::holder::ApprovalHolder;
    use sidekicks_contracts::approval::{ApprovalCategory, ApprovalRequestId};
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::UuidTextForm;
    use sidekicks_contracts::wire::text::NonEmptyText;
    use sidekicks_contracts::workflow::run::id::WorkflowRunId;
    use sidekicks_provider::port::permission_ask::{CommandSyntax, ProviderAskAction};

    use super::{projection_row_of, reason_of};
    use crate::request_create::ApprovalResourceDescriptor;
    use crate::store::StoredApprovalRequest;

    #[rstest]
    #[case::osc_ended_by_bel("\u{1b}]0;title\u{7}Allow npm run", Some("Allow npm run"))]
    #[case::eight_bit_csi("\u{9b}31mred", Some("red"))]
    #[case::nul("a\u{0}b", Some("a b"))]
    #[case::run_of_line_breaks("one\r\n\n\ntwo", Some("one two"))]
    #[case::escape_and_line_break_only("\u{1b}[1m\n", None)]
    fn a_reason_line_keeps_only_readable_text(#[case] prompt: &str, #[case] reason: Option<&str>) {
        assert_eq!(reason_of(prompt).as_ref().map(NonEmptyText::as_str), reason);
    }

    // A pending ask of `category`, held by `holder`, whose descriptor holds `action`.
    fn pending_ask(
        holder: ApprovalHolder,
        category: ApprovalCategory,
        action: Option<ProviderAskAction>,
    ) -> StoredApprovalRequest {
        let ask = StoredApprovalRequest::pending_for_test(
            ApprovalRequestId::new("0190a5a0-0000-7000-8000-00000000000c").expect("an ask id"),
            SessionId::new("0190a5a0-0000-7000-8000-000000000001").expect("a session id"),
            holder,
            "echo",
            "echo",
        );
        StoredApprovalRequest {
            category,
            resource_descriptor: ApprovalResourceDescriptor {
                action,
                ..ask.resource_descriptor
            },
            ..ask
        }
    }

    #[test]
    fn a_rows_action_is_its_asks_action_whole_and_a_gate_has_none() {
        // Past the 4,096 code points a row's `scope` is cut at, so an action cut alike fails.
        let command = format!("echo {}", "a".repeat(5_000));
        let command_ask = pending_ask(
            ApprovalHolder::Run {
                run_id: RunId::new("0190a5a0-0000-7000-8000-00000000000d").expect("a run id"),
            },
            ApprovalCategory::ToolExecution,
            Some(ProviderAskAction::Command {
                syntax: CommandSyntax::Shell,
                command: command.clone(),
            }),
        );
        let gate_ask = pending_ask(
            ApprovalHolder::Wait {
                workflow_run_id: WorkflowRunId::new("0190a5a0-0000-7000-8000-00000000000e")
                    .expect("a workflow run id"),
                wait_id: UuidTextForm::new("0190a5a0-0000-7000-8000-00000000000f")
                    .expect("a wait id"),
                node_id: None,
            },
            ApprovalCategory::Gate,
            None,
        );

        let command_row = serde_json::to_value(projection_row_of(command_ask).expect("a row"))
            .expect("a row serializes");
        let gate_row = serde_json::to_value(projection_row_of(gate_ask).expect("a row"))
            .expect("a row serializes");

        assert_eq!(
            command_row["action"],
            json!({ "kind": "command", "targets": [command] })
        );
        assert_eq!(command_row["resourceDescriptor"].get("action"), None);
        assert_eq!(gate_row.get("action"), None);
    }
}
