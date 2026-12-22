//! The check a workflow step the daemon runs itself passes before it writes a file, calls a tool
//! server's tool, runs a command or runs a program: the run's level gates the action, and where the
//! level asks, the person answers on the daemon's own card. The approval service answers it through
//! [`StepActionApproval`].

use crate::engine::ports::StepAdmissionTicket;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::mcp::server::{McpApprovalMode, McpServerBindingRef, McpToolName};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use tokio_util::sync::CancellationToken;

/// One action a workflow step takes that the daemon gates by the run's level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepAction {
    /// Writes one file. The paths are canonical: the step refused any `..` before resolving them.
    FileWrite {
        /// The file written.
        target: PathBuf,
        /// Whether the resolved file is inside the checkout on its own filesystem.
        is_inside: bool,
        /// Whether writing here changes Git hooks or configuration.
        changes_git: bool,
    },
    /// Calls one tool of a tool server.
    McpCall {
        /// The binding selected and checked for this workflow's project.
        binding: McpServerBindingRef,
        /// The tool's name on that server.
        tool: McpToolName,
        /// The binding's approval mode for the tool.
        approval_mode: McpApprovalMode,
        /// The tool's annotations as the server's tool listing gave them.
        annotations: McpToolAnnotations,
    },
    /// Runs one command line in the step's shell.
    Command {
        /// The line as the shell runs it, each filled value a `SIDEKICKS_VALUE_<n>` reference and
        /// never the value; the session rule over the command is read from it, so no filled value
        /// can change which command the rule sees.
        line: String,
        /// The line with each filled value in place and every secret masked, which the card shows
        /// so the person approves what will run.
        shown_line: String,
    },
    /// Runs a program with host access: the interpreter and its code file. A program with no host
    /// access asks nothing.
    Code {
        /// The program's launch line, as the card shows it.
        command: String,
    },
}

/// The annotations a tool server lists for one tool that decide whether a call under the `auto` or
/// `writes` approval mode asks, each `None` where the server left it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpToolAnnotations {
    /// `readOnlyHint`: the tool does not change its environment.
    pub read_only_hint: Option<bool>,
    /// `destructiveHint`: the tool may destroy what it changes, rather than only add to it.
    pub destructive_hint: Option<bool>,
    /// `openWorldHint`: the tool reaches entities outside a closed domain.
    pub open_world_hint: Option<bool>,
}

/// One step action to check: the session and run the card is raised on, the agent or step that
/// asks on it, and the run's own level.
#[derive(Clone)]
pub struct StepActionCheck {
    /// The session the workflow runs in.
    pub session_id: SessionId,
    /// The step and its workflow run.
    pub step: WorkflowStepKey,
    /// The workflow's provider, when selected.
    pub provider: Option<ProviderId>,
    /// Ends the card when the step stops waiting.
    pub cancel: CancellationToken,
    /// Releases the reservation while an approval card is open.
    pub admission: Option<Arc<dyn StepAdmissionTicket>>,
    /// Who asks on the card.
    pub requested_by: NonEmptyText,
    /// The run's level.
    pub level: PermissionLevel,
    /// The action.
    pub action: StepAction,
}

/// How a step action's check settled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepActionVerdict {
    /// The action runs.
    Allowed,
    /// The person declined the step's own card: the step fails and is never retried.
    Declined {
        /// The `why not` words, where the person typed any.
        words: Option<NonEmptyText>,
        /// When the decline was recorded.
        at: WireInstant,
    },
    /// The action is refused by the level, a blocking rule or a card that ended unanswered, and
    /// the step fails with `reason`.
    Refused {
        /// What the failed step reads.
        reason: String,
    },
}

/// Decides a workflow step's action before it runs, waiting on the person's answer where the
/// run's level asks.
pub trait StepActionApproval: Send + Sync {
    /// Decides `check`. Fails as a read or the card's create fails, and when the daemon stops
    /// before the card settles.
    fn check_step_action(
        &self,
        check: StepActionCheck,
    ) -> BoxFuture<'_, Result<StepActionVerdict, Box<dyn Error + Send + Sync>>>;
}
