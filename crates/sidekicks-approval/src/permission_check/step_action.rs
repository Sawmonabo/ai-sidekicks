//! What a workflow step the daemon runs itself asks of the run's level before it acts.
//!
//! - A file write follows the session levels' own table: inside the step's checkout it asks only at
//!   Read-only; outside it asks at Read-only, Ask and Reviewed, is refused at Sandboxed and is free
//!   at YOLO. Sandboxed also keeps the repository's hooks and config closed.
//! - A tool server's tool follows the binding's approval mode, read by the daemon itself since no
//!   provider takes part in the call, against the tool's own annotations: a call the mode lets run
//!   without asking runs at every level, and a call that asks asks at each level but Sandboxed,
//!   which never asks and so refuses it.
//! - A command and a program with host access ask at Read-only, Ask and Reviewed, since no
//!   provider's reviewer sees a step the daemon runs, and run free at Sandboxed, inside the
//!   provider's sandbox. At YOLO only selected Git commands can ask. A card shows the masked
//!   line. Only a plain command can have a rule. A program's launch line names no rule.
//! - A command whose line starts a provider's background work is refused at every level, before
//!   any card, in the provider's own words, as a provider's command ask is.

use std::sync::Arc;

use sidekicks_contracts::approval::ApprovalCategory;
use sidekicks_contracts::machine::settings::GitApprovalSettings;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_policy::tool_call_approval::{ASKING_TOOL_REFUSAL, requires_tool_call_approval};
use sidekicks_provider::background_work::{BackgroundWorkForms, refuse_shell_command};
use sidekicks_provider::port::permission_ask::ProviderAskAction;
use sidekicks_workflow::runs::step_action::StepAction;
use tokio::task::JoinError;

use crate::ask_description::{category_of, read_command_line};

/// What the failed step reads when Sandboxed refuses a write outside the step's checkout.
pub(crate) const OUTSIDE_CHECKOUT_REFUSAL: &str =
    "This write is outside the step's checkout, which Sandboxed keeps closed.";

/// What the failed step reads when Sandboxed refuses a write to the repository's hooks or config.
pub(crate) const GIT_FOLDER_REFUSAL: &str =
    "This write reaches the repository's hooks or config, which Sandboxed keeps closed.";

/// What the run's level asks of a step action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepGate {
    /// It runs without asking.
    Free,
    /// It waits on the daemon's own card.
    Card,
    /// It is refused.
    Refused {
        /// What the failed step reads.
        refusal: &'static str,
    },
}

/// What a step action's card is about, the words a session rule over it names, and the refusal of
/// a command that starts a provider's background work.
#[derive(Debug)]
pub(crate) struct StepActionReading {
    /// What the card is about.
    pub(crate) category: ApprovalCategory,
    /// The words a session rule over the action names, `None` where no rule may name it.
    pub(crate) rule_subject: Option<String>,
    /// The provider's own words refusing a command whose line starts its background work, `None`
    /// for every other action.
    pub(crate) background_work_refusal: Option<&'static str>,
}

/// How the daemon reads a step action for its gate, its card and the session rule over it.
pub(crate) trait StepActionAsk {
    /// What `level` asks of this action.
    fn gate_at(&self, level: PermissionLevel) -> StepGate;

    /// The words the card names: the written file's path, the tool's own name, the
    /// filled, masked command line, or the program's launch line.
    fn subject(&self) -> String;

    /// The binding a tool rule covers, so a same-named tool on another binding still asks.
    fn tool_server(&self) -> Option<McpServerBindingRef>;

    /// The action as the card shows it and a session rule names its kind.
    fn ask_action(&self) -> ProviderAskAction;

    /// What the card is about, the rule's words and a background-work refusal: a command's line of
    /// value references is read once under `shell_lines` for all three, judged against
    /// `background_work`, and a program names no rule. Fails when the line's read panics.
    async fn read(
        &self,
        shell_lines: &ShellLineReadingBound,
        background_work: &Arc<BackgroundWorkForms>,
        provider: Option<&ProviderId>,
        git: GitApprovalSettings,
    ) -> Result<StepActionReading, JoinError>;
}

impl StepActionAsk for StepAction {
    fn gate_at(&self, level: PermissionLevel) -> StepGate {
        match self {
            Self::FileWrite {
                is_inside,
                changes_git,
                ..
            } => {
                let is_inside = *is_inside;
                match level {
                    PermissionLevel::Ask | PermissionLevel::Reviewed if is_inside => StepGate::Free,
                    PermissionLevel::Readonly
                    | PermissionLevel::Ask
                    | PermissionLevel::Reviewed => StepGate::Card,
                    PermissionLevel::Sandboxed if !is_inside => StepGate::Refused {
                        refusal: OUTSIDE_CHECKOUT_REFUSAL,
                    },
                    PermissionLevel::Sandboxed if *changes_git => StepGate::Refused {
                        refusal: GIT_FOLDER_REFUSAL,
                    },
                    PermissionLevel::Sandboxed | PermissionLevel::Yolo => StepGate::Free,
                }
            }
            Self::Command { .. } | Self::Code { .. } => match level {
                PermissionLevel::Readonly | PermissionLevel::Ask | PermissionLevel::Reviewed => {
                    StepGate::Card
                }
                PermissionLevel::Sandboxed | PermissionLevel::Yolo => StepGate::Free,
            },
            Self::McpCall {
                approval_mode,
                annotations,
                ..
            } => match (
                requires_tool_call_approval(*approval_mode, *annotations),
                level,
            ) {
                (false, _) => StepGate::Free,
                (true, PermissionLevel::Sandboxed) => StepGate::Refused {
                    refusal: ASKING_TOOL_REFUSAL,
                },
                (
                    true,
                    PermissionLevel::Readonly
                    | PermissionLevel::Ask
                    | PermissionLevel::Reviewed
                    | PermissionLevel::Yolo,
                ) => StepGate::Card,
            },
        }
    }

    fn subject(&self) -> String {
        match self {
            Self::FileWrite { target, .. } => target.to_string_lossy().into_owned(),
            Self::McpCall { tool, .. } => tool.as_str().to_owned(),
            Self::Command { shown_line, .. } => shown_line.clone(),
            Self::Code { command } => command.clone(),
        }
    }

    fn tool_server(&self) -> Option<McpServerBindingRef> {
        match self {
            Self::FileWrite { .. } | Self::Command { .. } | Self::Code { .. } => None,
            Self::McpCall { binding, .. } => Some(binding.clone()),
        }
    }

    fn ask_action(&self) -> ProviderAskAction {
        match self {
            Self::FileWrite { .. } => ProviderAskAction::FileChange {
                paths: vec![self.subject()],
            },
            Self::McpCall { .. } => ProviderAskAction::Tool {
                tool_name: self.subject(),
            },
            Self::Command { .. } | Self::Code { .. } => ProviderAskAction::Command {
                command: self.subject(),
            },
        }
    }

    async fn read(
        &self,
        shell_lines: &ShellLineReadingBound,
        background_work: &Arc<BackgroundWorkForms>,
        provider: Option<&ProviderId>,
        git: GitApprovalSettings,
    ) -> Result<StepActionReading, JoinError> {
        Ok(match self {
            Self::FileWrite { .. } => StepActionReading {
                category: ApprovalCategory::FileWrite,
                rule_subject: Some(self.subject()),
                background_work_refusal: None,
            },
            Self::McpCall { .. } => StepActionReading {
                category: ApprovalCategory::ToolExecution,
                rule_subject: Some(self.subject()),
                background_work_refusal: None,
            },
            Self::Command { line, .. } => {
                let action = ProviderAskAction::Command {
                    command: line.clone(),
                };
                let read_action = action.clone();
                let background_work = background_work.for_provider(provider);
                read_command_line(shell_lines, &action, move |reader, reading| {
                    StepActionReading {
                        background_work_refusal: reading.and_then(|reading| {
                            refuse_shell_command(&background_work, &[], reader, reading)
                        }),
                        category: category_of(reader, reading, &read_action, &git),
                        rule_subject: reading
                            .and_then(|line| line.plain_command_words())
                            .and_then(|_| read_action.command_line().map(str::to_owned)),
                    }
                })
                .await?
            }
            Self::Code { .. } => StepActionReading {
                category: ApprovalCategory::ToolExecution,
                rule_subject: None,
                background_work_refusal: None,
            },
        })
    }
}
