//! A shared login shell is outside the provider sandbox. An approval names both the terminal
//! and the entire command. A general tool grant cannot cover a later, different line.

use serde_json::Value;
use sidekicks_agent::tools::shell::ShellRunArguments;
use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::machine::settings::SharedShellMode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::background_work::check_shared_shell_line;
use sidekicks_provider::callback_tools::host::{
    CallbackToolApprovalBasis, CallbackToolApprovalOutcome,
};
use sidekicks_provider::driver::callback_tool::CallbackToolInvocation;
use sidekicks_provider::port::permission_ask::ProviderAskAction;

use super::{
    DaemonCardAsk, NO_LEVEL_REFUSAL, PermissionCheck, PermissionCheckError, ToolCallVerdict,
    digest_call_input,
};
use crate::ask_description::{category_of, read_command_line};
use crate::callback_tool_approvals::deny_by_policy;

impl PermissionCheck {
    /// Judge the actual command before a terminal can be opened or its control taken.
    pub(crate) async fn check_shared_shell(
        &self,
        invocation: &CallbackToolInvocation,
        provider: &ProviderId,
    ) -> Result<ToolCallVerdict, PermissionCheckError> {
        let deny = |reason: &str| Ok(ToolCallVerdict::Settled(deny_by_policy(reason)));
        let Some(posture) = self.deps.postures.resolved_posture_for(&invocation.run_id) else {
            return deny(NO_LEVEL_REFUSAL);
        };
        let level = posture.permission_level();
        let choices = self.deps.live_settings.borrow().command_approvals;
        if choices.shared_shell == SharedShellMode::Disabled {
            return deny("Agent commands in shared terminals are off in Settings.");
        }
        if level == PermissionLevel::Sandboxed {
            return deny(
                "This shared terminal is outside the sandbox. Use your native sandboxed command tool.",
            );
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
        let command = action.clone();
        let (review, category) =
            read_command_line(&self.deps.shell_lines, &action, move |reader, reading| {
                let line = reading.expect("a shell command has a command line");
                (
                    check_shared_shell_line(&forms, reader, line, &choices),
                    category_of(reader, reading, &command, &choices.git),
                )
            })
            .await?;
        match review {
            Err(reason) => return deny(reason),
            Ok(false)
                if level == PermissionLevel::Yolo
                    && choices.shared_shell == SharedShellMode::ByLevel
                    && !(choices.yolo_confirm_git
                        && category == ApprovalCategory::DestructiveGit) =>
            {
                return Ok(ToolCallVerdict::Settled(
                    CallbackToolApprovalOutcome::Allow {
                        basis: CallbackToolApprovalBasis::Policy,
                    },
                ));
            }
            Ok(_) => {}
        }
        let card_words = format!("{} · {target}", action.command_line().expect("a command"));
        if card_words.chars().count() > FILE_PATH_MAX_LEN {
            return deny("The terminal and command must fit in full on one approval.");
        }
        self.ask_by_daemon_card(DaemonCardAsk {
            session_id: invocation.session_id,
            holder: ApprovalHolder::Run {
                run_id: invocation.run_id,
            },
            category,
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
