//! An approved edit is permission for the exact new subject once. It cannot turn off
//! restrictions that no approval can lift.

use std::sync::Arc;

use sidekicks_contracts::approval::{ApprovalResolutionInvalidReason, ApprovalState};
use sidekicks_provider::port::permission_ask::{CommandSyntax, ProviderAskAction};

use super::{PermissionCheck, PermissionCheckError, review_command};
use crate::ask_description::read_command_line;
use crate::permission_asks::PermissionAskError;
use crate::refusals::approval_resolution_invalid;
use crate::service::ResolveAnswer;

impl PermissionCheck {
    /// Reject a forbidden replacement before storing the decision, including while no
    /// provider is attached. A repeat of a settled answer keeps its original receipt.
    pub(crate) async fn check_edit(
        &self,
        answer: &ResolveAnswer<'_>,
    ) -> Result<(), PermissionAskError> {
        let Some(edit) = answer.edited_action else {
            return Ok(());
        };
        let id = answer.approval_request_id;
        let Some(card) = self.deps.approvals.read_request(id).await? else {
            return Ok(());
        };
        if card.state == ApprovalState::Pending
            && card.resource_descriptor.editable
            && let Some(ProviderAskAction::Command { syntax, .. }) =
                &card.resource_descriptor.action
            && let Some(reason) = self.edited_command_refusal(*syntax, edit.as_str()).await?
        {
            let mut refusal = approval_resolution_invalid(
                id,
                ApprovalResolutionInvalidReason::EditedCommandBlocked,
            );
            reason.clone_into(&mut refusal.message);
            return Err(refusal.into());
        }
        Ok(())
    }

    /// Reuse the normal command check. The person confirms this line once, even if the
    /// replacement needs Git confirmation. A correction never supplies a standing rule.
    pub(crate) async fn edited_command_refusal(
        &self,
        syntax: CommandSyntax,
        command: &str,
    ) -> Result<Option<&'static str>, PermissionCheckError> {
        let git = self.deps.live_settings.borrow().command_approvals.git;
        let forms = Arc::clone(&self.deps.background_work);
        let action = ProviderAskAction::Command {
            syntax,
            command: command.to_owned(),
        };
        if action.corrected_subject().is_none() {
            return Ok(Some(
                "The provider could not check a replacement command for this tool.",
            ));
        }
        Ok(
            read_command_line(&self.deps.shell_lines, &action, move |reader, line| {
                review_command(reader, line, &forms, &git, |_| {}).refusal
            })
            .await?,
        )
    }
}
