//! A provider's cloud work. Some drivers manage attempts and patches, others return whole
//! conversations. Only the former have a task list to follow.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::cloud::{
    CloudAccountNotEntitledReason, CloudEnvironment, CloudEnvironmentLabel, CloudSession,
    CloudTaskAttempt, CloudTaskId, CloudWorkKind,
};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::text::NonBlankText;
use url::Url;

use crate::driver::contract::error::DriverError;
use crate::installation::CommandTarget;
use crate::spawned_version::ResolvedProviderExecutable;

pub mod projection;
pub mod store;
pub mod terminal;

/// Operations advertised by a verified command. A local file restore needs none of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CloudCommands {
    /// Independent commands for attempts, polling and patch review.
    Tasks {
        /// Create a task.
        submit: bool,
        /// Read environments and task status.
        list: bool,
        /// Fetch an attempt's patch.
        diff: bool,
    },
    /// Hosted conversations can be submitted and retrieved separately.
    Sessions {
        /// Create a hosted conversation.
        submit: bool,
        /// Pull the conversation into a new worktree.
        pull: bool,
    },
}

/// A driver reads the top-level help first. Only an advertised subcommand gets its own help.
pub enum CloudHelp {
    /// The top level is conclusive.
    Known(CloudCommands),
    /// The named subcommand lists the supported operations.
    Topic {
        /// The advertised subcommand.
        name: &'static str,
        /// Read its available commands.
        read: fn(&str) -> CloudCommands,
    },
}

/// A remote operation. Undo and reading stored history do not launch a command.
#[derive(Clone, Copy)]
pub enum CloudOperation {
    /// Send a task or conversation.
    Submit(CloudWorkKind),
    /// Read a page of tasks, including environment choices.
    List,
    /// Read a task's patch.
    Diff,
    /// Pull a conversation.
    Pull,
}

/// A cloud call stays on the installation that declared the requested operation.
#[derive(Clone)]
pub struct CloudTarget {
    /// The session whose place owns the work.
    pub session_id: SessionId,
    /// The submitting account.
    pub account: ProviderAccountId,
    command: CommandTarget,
    distribution: Option<WslPlace>,
    commands: CloudCommands,
}

/// A provider's cloud support, with only the actions its kind admits.
pub enum ProviderCloudTasks {
    /// A task with a choice of attempts.
    Tasks(Arc<dyn CloudAttempts>),
    /// A conversation to pull into its own worktree.
    Sessions(Arc<dyn CloudSessions>),
}

impl ProviderCloudTasks {
    /// Which controls to offer in a session.
    pub fn kind(&self) -> CloudWorkKind {
        match self {
            Self::Tasks(_) => CloudWorkKind::Task,
            Self::Sessions(_) => CloudWorkKind::Session,
        }
    }

    /// The driver's reason and remedy for an account that cannot start work.
    pub fn refusal(
        &self,
        mode: Option<ProviderAuthMode>,
    ) -> Option<(CloudAccountNotEntitledReason, &'static str)> {
        match self {
            Self::Tasks(driver) => driver.refusal(mode),
            Self::Sessions(driver) => driver.refusal(mode),
        }
    }
}

/// The sign-in a driver's cloud accepts. An unknown sign-in is left to the provider.
pub trait CloudEntitlement: Send + Sync {
    /// Why this sign-in is ineligible, with the driver's advice for the menu.
    fn refusal(
        &self,
        mode: Option<ProviderAuthMode>,
    ) -> Option<(CloudAccountNotEntitledReason, &'static str)>;
}

impl CloudCommands {
    /// Whether the command supports this particular action.
    pub fn supports(self, operation: CloudOperation) -> bool {
        match (self, operation) {
            (Self::Tasks { submit, .. }, CloudOperation::Submit(CloudWorkKind::Task))
            | (Self::Sessions { submit, .. }, CloudOperation::Submit(CloudWorkKind::Session)) => {
                submit
            }
            (Self::Tasks { list, .. }, CloudOperation::List) => list,
            (Self::Tasks { diff, .. }, CloudOperation::Diff) => diff,
            (Self::Sessions { pull, .. }, CloudOperation::Pull) => pull,
            (
                Self::Sessions { .. },
                CloudOperation::List
                | CloudOperation::Diff
                | CloudOperation::Submit(CloudWorkKind::Task),
            )
            | (
                Self::Tasks { .. },
                CloudOperation::Pull | CloudOperation::Submit(CloudWorkKind::Session),
            ) => false,
        }
    }
}

impl CloudTarget {
    /// The selected guest, absent for a native command.
    pub fn distribution(&self) -> Option<&WslPlace> {
        self.distribution.as_ref()
    }

    /// Whether this same installation can also perform another operation.
    pub fn supports(&self, operation: CloudOperation) -> bool {
        self.commands.supports(operation)
    }

    /// Check the actual account's resolved program before handing over any input.
    pub fn verify(
        &self,
        executable: &ResolvedProviderExecutable,
        operation: CloudOperation,
    ) -> Result<(), DriverError> {
        if self.supports(operation)
            && self.distribution.as_ref() == executable.guest.as_ref().map(|guest| &guest.place)
            && executable
                .selection
                .as_ref()
                .is_some_and(|selected| selected.target.as_ref() == &self.command)
        {
            return Ok(());
        }
        Err(DriverError::Internal(
            "The installed cloud command changed.".into(),
        ))
    }
}

/// The message a provider's cloud receives on one account.
pub struct CloudPrompt {
    /// The original session, account and launch selection.
    pub target: CloudTarget,
    /// The person's message, sent only to the cloud.
    pub prompt: NonBlankText,
    /// The session's working folder.
    pub folder: PathBuf,
}

/// The result of submitting a task, before the provider lists it.
pub struct CloudSubmission {
    /// The id in the last path component of the task address.
    pub task_id: CloudTaskId,
    /// The address printed by the provider.
    pub url: HttpsAddress<{ usize::MAX }>,
}

impl CloudSubmission {
    /// Reads the provider's HTTPS task address and its last path component.
    pub fn from_address(address: &str) -> Option<Self> {
        let url = HttpsAddress::new(address)?;
        let parsed = Url::parse(address).ok()?;
        let task_id = CloudTaskId::new(parsed.path_segments()?.next_back()?.to_owned())?;
        Some(Self { task_id, url })
    }
}

/// One state the provider can report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskReport {
    /// The provider is still working on the task.
    Pending,
    /// The attempts can be read.
    Ready,
    /// The provider reports the result was applied.
    Applied,
    /// The task failed. Its page holds the explanation.
    Failed,
}

/// A listed task. The label can be missing and a new status need not be understood.
pub struct ListedTask {
    /// The task's id.
    pub id: CloudTaskId,
    /// Its environment, when named.
    pub environment: Option<CloudEnvironment>,
    /// A recognized state, if any.
    pub report: Option<TaskReport>,
}

/// One page of the provider's task list.
pub struct TaskPage {
    /// The tasks in this page.
    pub tasks: Vec<ListedTask>,
    /// Where the next page begins.
    pub cursor: Option<String>,
}

/// Cloud work that produces one patch per attempt.
pub trait CloudAttempts: CloudEntitlement {
    /// Whether a local repository needs a GitHub remote for this driver.
    fn requires_github_remote(&self) -> bool;

    /// Sends the prompt to the selected environment, returning the task's address or the failure.
    fn submit(
        &self,
        prompt: CloudPrompt,
        environment: CloudEnvironmentLabel,
        attempts: CloudTaskAttempt,
        git_folder: PathBuf,
        branch: Option<String>,
    ) -> BoxFuture<'_, Result<CloudSubmission, DriverError>>;

    /// Reads a filtered page from the session's installation or returns the provider's failure.
    fn list(
        &self,
        target: CloudTarget,
        environment: Option<CloudEnvironmentLabel>,
        cursor: Option<String>,
    ) -> BoxFuture<'_, Result<TaskPage, DriverError>>;

    /// Reads the submitting session's attempt verbatim or returns the provider's failure.
    fn diff(
        &self,
        target: CloudTarget,
        task: CloudTaskId,
        attempt: CloudTaskAttempt,
    ) -> BoxFuture<'_, Result<String, DriverError>>;
}

/// Cloud work that returns a whole conversation.
pub trait CloudSessions: CloudEntitlement {
    /// Opens a conversation, returning its receipt or the provider's failure.
    fn submit(
        &self,
        terminal: terminal::CloudTerminal,
        prompt: CloudPrompt,
    ) -> BoxFuture<'_, Result<CloudSession, DriverError>>;

    /// Pulls a conversation into a fresh worktree, returning its local id or the failure.
    fn pull(
        &self,
        terminal: terminal::CloudTerminal,
        target: CloudTarget,
        task: CloudTaskId,
        worktree: PathBuf,
    ) -> BoxFuture<'_, Result<String, DriverError>>;
}
