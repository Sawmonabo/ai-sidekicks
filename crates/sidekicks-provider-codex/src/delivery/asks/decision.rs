//! Translate a permission decision and the kind of tool it covers to Codex's own vocabulary.

use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_provider::port::permission_ask::{
    DECLINED_REFUSAL, ProviderAskAction, ProviderPermissionAnswer,
};

use crate::app_server_protocol::{COMMAND_EXECUTION_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE};
use crate::server_requests::{CodexRoutedMethod, CodexServerRequestAnswer};

/// The approval pipeline's answer as Codex's own decision: an allow a rule made or answered is
/// kept for the conversation, unless Codex could keep it only as a prefix that also lets a force
/// push through; a corrected one is a decline that the steer after it carries, and a refusal is a
/// decline.
pub(super) fn compose_codex_answer(answer: &ProviderPermissionAnswer) -> CodexServerRequestAnswer {
    match answer {
        ProviderPermissionAnswer::Refuse { reason, .. } => CodexServerRequestAnswer::Refuse {
            reason: reason.as_deref().unwrap_or(DECLINED_REFUSAL).to_owned(),
        },
        ProviderPermissionAnswer::Allow {
            correction: Some(_),
            ..
        } => CodexServerRequestAnswer::Refuse {
            reason: String::new(),
        },
        ProviderPermissionAnswer::Allow {
            correction: None,
            made_rule,
            answered_by_rule,
        } => {
            let rule = made_rule
                .as_ref()
                .map(|made| &made.rule)
                .or(answered_by_rule.as_ref());
            CodexServerRequestAnswer::Allow {
                is_for_session: rule.is_some_and(|rule| !covers_destructive_git(rule)),
                payload: None,
            }
        }
    }
}

/// What a corrected action is matched by when Codex asks for it again in the turn it was made in.
pub(super) fn compose_correction_key(action: &ProviderAskAction) -> Option<String> {
    match action {
        ProviderAskAction::Command { command } => Some(format!("command\0{command}")),
        ProviderAskAction::FileChange { paths } => match paths.as_slice() {
            [path] => Some(format!("file_change\0{path}")),
            _ => None,
        },
        ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::FileRead { .. }
        | ProviderAskAction::Search { .. }
        | ProviderAskAction::Network { .. }
        | ProviderAskAction::Tool { .. } => None,
    }
}

/// The tool each built-in approval asks about, by its item type.
pub(super) fn codex_approval_tool(method: CodexRoutedMethod) -> Option<&'static str> {
    match method {
        CodexRoutedMethod::CommandExecutionApproval => Some(COMMAND_EXECUTION_ITEM_TYPE),
        CodexRoutedMethod::FileChangeApproval => Some(FILE_CHANGE_ITEM_TYPE),
        CodexRoutedMethod::PermissionsApproval => Some("permissions"),
        CodexRoutedMethod::ToolCall
        | CodexRoutedMethod::UserInputRequest
        | CodexRoutedMethod::ElicitationRequest => None,
    }
}
