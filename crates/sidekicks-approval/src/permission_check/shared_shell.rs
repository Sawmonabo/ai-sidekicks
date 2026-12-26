//! Check the command against the run's captured level. A sandbox grant can start only a
//! protected terminal. A card names the entire command and its destination.

use serde_json::Value;
use sidekicks_agent::tools::shell::ShellRunArguments;
use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::machine::settings::{CommandApprovalSettings, SharedShellMode};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_policy::shell_commands::ShellVisit;
use sidekicks_provider::callback_tools::host::{
    CallbackToolApprovalBasis, CallbackToolApprovalOutcome,
};
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_provider::port::permission_ask::ProviderAskAction;

use super::{
    DaemonCardAsk, PermissionCheck, PermissionCheckError, ToolCallVerdict, digest_call_input,
    review_command,
};
use crate::ask_description::read_command_line;
use crate::callback_tool_approvals::deny_by_policy;

impl PermissionCheck {
    /// Judge the actual command before a terminal can be opened or its control taken.
    pub(crate) async fn check_shared_shell(
        &self,
        invocation: &CallbackToolInvocation,
        provider: &ProviderId,
        level: PermissionLevel,
        standing: &CallbackToolStanding,
    ) -> Result<ToolCallVerdict, PermissionCheckError> {
        let deny = |reason: &str| Ok(ToolCallVerdict::Settled(deny_by_policy(reason)));
        let choices = self.deps.live_settings.borrow().command_approvals;
        if choices.shared_shell == SharedShellMode::Disabled {
            return deny("Agent commands in shared terminals are off in Settings.");
        }
        if invocation.terminal.is_some() {
            return deny("Only a hosted session has shared shells.");
        }
        let input = Value::Object(invocation.arguments.clone());
        let Ok(args) = serde_json::from_value::<ShellRunArguments>(input.clone()) else {
            return deny("Specify the command and, for an open shell, its terminal id.");
        };
        if let Err(reason) = args.validate_line() {
            return deny(reason);
        }
        let target = args
            .terminal_id
            .as_ref()
            .map_or("new terminal", |id| id.as_str());
        if target.chars().any(char::is_control) {
            return deny("The terminal id contains a control character.");
        }
        let action = ProviderAskAction::Command {
            command: args.command.into_string(),
        };
        let forms = self.deps.background_work.for_provider(Some(provider));
        let (review, may_run_unasked) =
            read_command_line(&self.deps.shell_lines, &action, move |reader, reading| {
                let mut may_run_unasked = level == PermissionLevel::Yolo
                    && choices.shared_shell == SharedShellMode::ByLevel;
                let review = review_command(reader, reading, &forms, &choices.git, |visit| {
                    may_run_unasked =
                        may_run_unasked && !requires_terminal_confirmation(visit, &choices);
                });
                (review, may_run_unasked)
            })
            .await?;
        if let Some(reason) = review.refusal {
            return deny(reason);
        }
        if level == PermissionLevel::Sandboxed {
            return Ok(ToolCallVerdict::Settled(
                CallbackToolApprovalOutcome::Allow {
                    basis: CallbackToolApprovalBasis::ProviderSandbox,
                },
            ));
        }
        if may_run_unasked
            && !(choices.yolo_confirm_git && review.category == ApprovalCategory::DestructiveGit)
        {
            return Ok(ToolCallVerdict::Settled(
                CallbackToolApprovalOutcome::Allow {
                    basis: CallbackToolApprovalBasis::Policy,
                },
            ));
        }
        let card_words = format!("{} · {target}", action.command_line().expect("a command"));
        if card_words.chars().count() > FILE_PATH_MAX_LEN {
            return deny("The terminal and command must fit in full on one approval.");
        }
        self.ask_by_daemon_card(DaemonCardAsk {
            standing: Some(standing.clone()),
            step_cancel: None,
            session_id: invocation.session_id,
            holder: ApprovalHolder::Run {
                run_id: invocation.run_id,
            },
            category: review.category,
            action,
            card_words,
            rule_subject: None,
            tool_server: None,
            requested_by: None,
            tool_call_id: Some(invocation.tool_call_id.clone()),
            input_digest: digest_call_input(invocation.tool_name.as_str(), input),
        })
        .await
    }
}

fn requires_terminal_confirmation(
    visit: ShellVisit<'_>,
    choices: &CommandApprovalSettings,
) -> bool {
    match visit {
        ShellVisit::IncompleteLine => choices.yolo_confirm_unknown,
        ShellVisit::PossibleCommand { .. } => false,
        ShellVisit::Command { command, .. } => {
            choices.yolo_confirm_unknown && command.is_program_undecided()
                || choices.yolo_confirm_removals && command.removes_files()
        }
    }
}
