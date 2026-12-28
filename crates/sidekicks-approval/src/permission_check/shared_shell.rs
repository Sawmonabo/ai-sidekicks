//! Terminal direction comes from a single answer by the person, regardless
//! of whether the current level normally allows a command without asking.

use serde_json::Value;
use sidekicks_agent::tools::shell::{self, ShellReadArguments, ShellRunArguments};
use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::machine::settings::SharedShellMode;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::terminal::{TerminalAction, TerminalDirection};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_policy::shell_commands::ShellVisit;
use sidekicks_provider::driver::callback_tool::{CallbackToolInvocation, CallbackToolStanding};
use sidekicks_provider::port::permission_ask::{CommandSyntax, ProviderAskAction};

use super::{
    DaemonCardAsk, PermissionCheck, PermissionCheckError, ToolCallVerdict, review_command,
};
use crate::ask_description::read_command_line;
use crate::callback_tool_approvals::deny_by_policy;

impl PermissionCheck {
    /// Recheck the switch with the original caller before each delayed effect.
    pub(crate) fn shell_standing(&self, standing: CallbackToolStanding) -> CallbackToolStanding {
        let settings = self.deps.live_settings.clone();
        let mut updates = settings.clone();
        standing
            .requiring(move || {
                settings.borrow().command_approvals.shared_shell != SharedShellMode::Disabled
            })
            .until(async move {
                // Either a disabled setting or a closed channel ends the wait.
                drop(
                    updates
                        .wait_for(|settings| {
                            settings.command_approvals.shared_shell == SharedShellMode::Disabled
                        })
                        .await,
                );
            })
    }

    /// Keep the exact line shown on the card. Neither a standing rule nor a
    /// recovered tool call may supply the person's terminal choice.
    pub(crate) async fn check_shared_shell(
        &self,
        invocation: &CallbackToolInvocation,
        provider: &ProviderId,
        level: PermissionLevel,
        standing: &CallbackToolStanding,
    ) -> Result<(ToolCallVerdict, Option<NonEmptyText>), PermissionCheckError> {
        let deny = |reason: &str| Ok((ToolCallVerdict::Settled(deny_by_policy(reason)), None));
        let name = invocation.tool_name.as_str();
        let input = Value::Object(invocation.arguments.clone());
        let mut category = ApprovalCategory::ToolExecution;
        let (operation, target, command, card_words) = match name {
            shell::LIST if invocation.arguments.is_empty() => (
                TerminalAction::List,
                None,
                None,
                "Share one terminal’s name, ID, who controls it and command tracking status"
                    .to_owned(),
            ),
            shell::READ => {
                let Ok(args) = serde_json::from_value::<ShellReadArguments>(input) else {
                    return deny("Specify an existing terminal or ask the person to choose one.");
                };
                (
                    TerminalAction::Read,
                    args.terminal_id,
                    None,
                    "Share the last command’s retained output, up to 30,000 characters".to_owned(),
                )
            }
            shell::RUN => {
                let Ok(args) = serde_json::from_value::<ShellRunArguments>(input) else {
                    return deny("Specify one command and its terminal.");
                };
                if args.open_new && args.terminal_id.is_some() {
                    return deny("Choose an existing terminal or request a new one.");
                }
                if let Err(reason) = args.validate_line() {
                    return deny(reason);
                }
                let operation = if args.open_new {
                    TerminalAction::OpenAndRun
                } else {
                    TerminalAction::Run
                };
                let words = args.command.as_str().to_owned();
                (operation, args.terminal_id, Some(args.command), words)
            }
            _ => return deny("Unknown terminal request."),
        };
        if target
            .as_ref()
            .is_some_and(|id| id.as_str().chars().any(char::is_control))
        {
            return deny("The terminal id contains a control character.");
        }
        if card_words.chars().count() > FILE_PATH_MAX_LEN {
            return deny("The command must fit in full on one approval.");
        }
        let mut prompt = None;
        let action = if command.is_some() {
            let action = ProviderAskAction::Command {
                syntax: CommandSyntax::Shell,
                command: card_words.clone(),
            };
            let forms = self.deps.background_work.for_provider(Some(provider));
            let choices = self.deps.live_settings.borrow().command_approvals;
            let (review, warning) =
                read_command_line(&self.deps.shell_lines, &action, move |reader, line| {
                    let mut unknown = false;
                    let mut removal = false;
                    let review =
                        review_command(reader, line, &forms, &choices.git, |visit| match visit {
                            ShellVisit::IncompleteLine => unknown = true,
                            ShellVisit::PossibleCommand { .. } => {}
                            ShellVisit::Command { command, .. } => {
                                unknown |= command.is_program_undecided();
                                removal |= command.removes_files();
                            }
                        });
                    let warning = match (
                        removal && choices.yolo_confirm_removals,
                        unknown && choices.yolo_confirm_unknown,
                    ) {
                        (true, true) => {
                            Some("This can delete files. Some commands couldn’t be identified.")
                        }
                        (true, false) => Some("This command can delete files."),
                        (false, true) => Some("Parts of this command couldn’t be identified."),
                        (false, false) => None,
                    };
                    (review, warning)
                })
                .await?;
            if level == PermissionLevel::Yolo && choices.shared_shell == SharedShellMode::ByLevel {
                prompt = warning.and_then(|warning| NonEmptyText::new(warning.to_owned()));
            }
            if let Some(reason) = review.refusal {
                return deny(reason);
            }
            category = review.category;
            action
        } else {
            ProviderAskAction::Tool {
                tool_name: name.to_owned(),
            }
        };
        let verdict = self
            .ask_by_daemon_card(DaemonCardAsk {
                confirm_once: false,
                prompt,
                terminal: Some(TerminalDirection {
                    action: operation,
                    terminal_id: target,
                    output: None,
                }),
                standing: Some(standing.clone()),
                step_cancel: None,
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
                input_digest: None,
            })
            .await?;
        Ok((verdict, command))
    }
}
