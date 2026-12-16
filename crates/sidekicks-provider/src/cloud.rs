//! A provider's cloud work. Some drivers manage attempts and patches, others return whole
//! conversations. Only the former have a task list to follow.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::cloud::{
    CloudAccountNotEntitledReason, CloudEnvironmentLabel, CloudSession, CloudTaskAttempt,
    CloudTaskId, CloudWorkKind,
};
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::text::NonBlankText;
use url::Url;

use crate::driver::contract::error::DriverError;

pub mod projection;
pub mod store;
pub mod terminal;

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

/// The message a provider's cloud receives on one account.
pub struct CloudPrompt {
    /// The local session.
    pub session_id: SessionId,
    /// The account to start on.
    pub account: ProviderAccountId,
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
    pub environment: Option<CloudEnvironmentLabel>,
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
        session_id: SessionId,
        account: ProviderAccountId,
        environment: Option<CloudEnvironmentLabel>,
        cursor: Option<String>,
    ) -> BoxFuture<'_, Result<TaskPage, DriverError>>;

    /// Reads the submitting session's attempt verbatim or returns the provider's failure.
    fn diff(
        &self,
        session_id: SessionId,
        account: ProviderAccountId,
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
        session_id: SessionId,
        account: ProviderAccountId,
        task: CloudTaskId,
        worktree: PathBuf,
    ) -> BoxFuture<'_, Result<String, DriverError>>;
}
