//! Translate a permission decision and the kind of tool it covers to Codex's own vocabulary.

use sidekicks_contracts::approval::RememberedScopeKind;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_provider::port::permission_ask::{
    DECLINED_REFUSAL, ProviderAskAction, ProviderPermissionAnswer,
};

use crate::app_server_protocol::{COMMAND_EXECUTION_ITEM_TYPE, FILE_CHANGE_ITEM_TYPE};
use crate::server_requests::{CodexRoutedMethod, CodexServerRequestAnswer};

/// Translates a card answer into Codex's decision. The daemon retains rules that could allow
/// destructive Git. A correction declines the original command before the steer carries the edit.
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
            ..
        } => {
            let rule = made_rule
                .as_ref()
                .map(|made| &made.rule)
                .or(answered_by_rule.as_ref());
            CodexServerRequestAnswer::Allow {
                // A project match answers only this invocation so a revoke takes effect.
                is_for_session: rule.is_some_and(|rule| {
                    rule.action != ToolCallActionKind::Command
                        || (made_rule.is_some() && rule.kind == RememberedScopeKind::Session)
                }),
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
