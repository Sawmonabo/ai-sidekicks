//! Read hosting metadata through the installed CLI in the session's repository. The program's
//! own account and repository selection stay with it.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::{
    ChangeRequestDetail, ChangeRequestIdentity, ChangeRequestState, GitCheckLogReadRequest,
    GitCheckLogReadResponse, GitHostKind, GitReviewSubmitRequest, GitReviewSubmitResponse,
    ReviewContext,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostHandle, HostingAddress};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{ReviewBranch, ReviewNote, ReviewNoteSide};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::redaction::{scrub_credentials, strip_url_queries};
use sidekicks_platforms::find_executables;
use sidekicks_platforms::wsl::{Operation, WslStream};
use sidekicks_std::child_run::{ChildRunError, run_child_to_end};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use super::{GitCall, GitError, GitRunner, background_read};
use crate::clone::destination::repository_key_of;
use crate::git::diff::branch::{BranchPair, ComparisonEnd};
use crate::git::hosting::read_kind;
use crate::git::repository::RequestSource;

mod api;
mod github;
mod gitlab;
mod log;
mod merge;
mod publication;
mod requests;
mod thread;

pub use publication::{HostReview, ReviewJournal};
pub use requests::SummaryCache;

/// Why the hosting operation could not be completed.
#[derive(Debug, thiserror::Error)]
pub enum HostingError {
    /// The repository could not be read.
    #[error(transparent)]
    Git(#[from] GitError),
    /// Draft identities could not be recorded before publication.
    #[error("Could not save the review's pending drafts")]
    Journal(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The host table could not be reached.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The registered host could not be read.
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    /// No signed-in CLI answers for the remote.
    #[error("No signed-in hosting tool for this repository")]
    NotAvailable,
    /// The tool could not be run.
    #[error(transparent)]
    Run(#[from] ChildRunError),
    /// The hosting tool refused a request.
    #[error("The hosting tool could not read this request")]
    Refused,
    /// The host refused a request with a public explanation.
    #[error("{0}")]
    Host(String),
    /// A read has to wait until the host's next permitted request.
    #[error("{message}")]
    Limited {
        /// The host's explanation.
        message: String,
        /// Minimum wait before a retry.
        wait: Duration,
    },
    /// An expected field was absent or unreadable.
    #[error("The hosting tool's reply could not be read")]
    Reply(#[from] serde_json::Error),
    /// A connection failed or the host reported a transient error.
    #[error("{0}")]
    Connection(String),
    /// The tool returned invalid HTTP header lines.
    #[error("The hosting tool's headers could not be read")]
    Headers(#[from] httparse::Error),
    /// Reading the repository address or hosting tool's output failed.
    #[error("Could not read from the repository or hosting tool")]
    Address(#[from] std::io::Error),
}

impl HostingError {
    /// Whether retrying a read immediately could clear the failure.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Git(_)
                | Self::Run(_)
                | Self::Address(_)
                | Self::Reply(_)
                | Self::Connection(_)
                | Self::Headers(_)
        )
    }
}

/// Whether the host's CLI is installed and reports a signed-in account for this host.
pub async fn signed_in(
    git: &GitRunner,
    kind: GitHostKind,
    host: &str,
) -> Result<bool, HostingError> {
    let args: &[&str] = match kind {
        GitHostKind::Github => &["auth", "status", "--active", "--hostname", host],
        GitHostKind::Gitlab => &["auth", "status", "--hostname", host],
    };
    match run(git, kind, None, None, args).await {
        Ok(_) => Ok(true),
        Err(HostingError::NotAvailable | HostingError::Refused) => Ok(false),
        Err(error) => Err(error),
    }
}

/// One invocation of the hosting tool installed in the checkout's distribution.
#[derive(Serialize, Deserialize)]
pub struct Request {
    kind: GitHostKind,
    root: Option<PathBuf>,
    args: Vec<String>,
    input: Option<String>,
    is_log: bool,
}

impl Operation for Request {
    const SERVICE: &'static str = "git-hosting";
}

#[derive(Serialize, Deserialize)]
enum Output {
    Missing,
    Refused { detail: String, response: String },
    Log { text: String, total_bytes: u64 },
    Success(String),
}

/// Handles one hosting call in the distribution that owns the working folder.
pub async fn serve(
    git: &GitRunner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> std::io::Result<()> {
    let request: Request = serde_json::from_value(arguments)?;
    if let Some(root) = &request.root {
        crate::wsl::require_absolute(root)?;
    }
    let args = request.args.iter().map(String::as_str).collect::<Vec<_>>();
    if !matches!(
        args.as_slice(),
        ["auth", "status", ..]
            | ["pr" | "mr", "create" | "view" | "list", ..]
            | ["api", "--hostname", ..]
    ) {
        return Err(std::io::Error::other("Unsupported hosting operation"));
    }
    let result = local_run(git, &request)
        .await
        .map_err(std::io::Error::other)?;
    stream.reply(&result).await
}

async fn invoke(
    git: &GitRunner,
    kind: GitHostKind,
    place: Option<&Place>,
    root: Option<&Path>,
    args: &[&str],
) -> Result<Output, HostingError> {
    let request = Request::new(kind, root, args);
    request.send(git, place).await
}

async fn run(
    git: &GitRunner,
    kind: GitHostKind,
    place: Option<&Place>,
    root: Option<&Path>,
    args: &[&str],
) -> Result<Vec<u8>, HostingError> {
    match invoke(git, kind, place, root, args).await? {
        Output::Success(text) => Ok(text.into_bytes()),
        Output::Missing => Err(HostingError::NotAvailable),
        Output::Refused { .. } | Output::Log { .. } => Err(HostingError::Refused),
    }
}

/// A direct create has to agree with the host and its output before it can
/// name a request. Any other possible change can only invalidate a read.
#[derive(Clone, Copy)]
pub enum HostingWrite {
    /// A single create command reported by the driver.
    Create(GitHostKind),
    /// A review or a command that also runs other operations.
    Refresh,
}

/// Recognize hosting writes from a driver-reported command. A compound command
/// may print somebody else's URL. Never use its output as proof of creation.
pub fn hosting_write(command: &str) -> Option<HostingWrite> {
    let command = command.trim();
    for (name, kind) in [
        ("gh pr create", GitHostKind::Github),
        ("glab mr create", GitHostKind::Gitlab),
    ] {
        if let Some(rest) = command.strip_prefix(name)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
            && !rest.contains([';', '|', '&', '\n', '`', '>', '<'])
            && !rest.contains("$(")
            && !rest
                .split_ascii_whitespace()
                .map(|word| word.split_once('=').map_or(word, |(key, _)| key))
                .any(|word| matches!(word, "--dry-run" | "--web" | "-w" | "--help" | "-h"))
        {
            return Some(HostingWrite::Create(kind));
        }
        if command.contains(name) {
            return Some(HostingWrite::Refresh);
        }
    }
    ["gh pr review", "glab mr approve"]
        .iter()
        .any(|operation| command.contains(operation))
        .then_some(HostingWrite::Refresh)
}

fn request_order(
    state: ChangeRequestState,
    number: ChangeRequestNumber,
) -> (bool, std::cmp::Reverse<ChangeRequestNumber>) {
    (state != ChangeRequestState::Open, std::cmp::Reverse(number))
}

fn tool_name(kind: GitHostKind) -> &'static str {
    match kind {
        GitHostKind::Github => "gh",
        GitHostKind::Gitlab => "glab",
    }
}

impl Request {
    fn new(kind: GitHostKind, root: Option<&Path>, args: &[&str]) -> Self {
        Self {
            kind,
            root: root.map(Path::to_owned),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            input: None,
            is_log: false,
        }
    }

    async fn send(&self, git: &GitRunner, place: Option<&Place>) -> Result<Output, HostingError> {
        if let Some(Place::Wsl(place)) = place {
            return Ok(git.guest_read(place, self).await?);
        }
        local_run(git, self).await
    }
}

fn refusal(stderr: &[u8]) -> String {
    let message = strip_url_queries(&scrub_credentials(
        &String::from_utf8_lossy(stderr).replace('\0', ""),
    ));
    if message.trim().is_empty() {
        HostingError::Refused.to_string()
    } else {
        message.trim().to_owned()
    }
}

async fn local_run(git: &GitRunner, request: &Request) -> Result<Output, HostingError> {
    let login = git.login_environment.snapshot();
    let search = std::sync::Arc::clone(&login);
    let name = tool_name(request.kind);
    let Some(executable) = tokio::task::spawn_blocking(move || {
        find_executables(name, &search, Path::new(""), &[]).find(|path| path.is_absolute())
    })
    .await
    .map_err(std::io::Error::other)?
    else {
        return Ok(Output::Missing);
    };
    let mut command = GitRunner::git_command(
        &executable,
        &login,
        request.args.iter().map(std::ffi::OsString::from).collect(),
        Vec::new(),
        request.input.is_some(),
        Stdio::piped(),
    );
    if let Some(root) = &request.root {
        command.current_dir(root);
    }
    command
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GLAB_NO_PROMPT", "1");
    if request.is_log {
        return log::read(git, command).await;
    }
    let output = run_child_to_end(
        &git.spawner,
        move || Ok(command),
        request
            .input
            .as_deref()
            .map(|text| text.as_bytes().to_vec()),
        git.limits.timeout,
        git.limits.output_bytes,
        Some(&git.tree_ends),
    )
    .await?;
    // Account status is a yes/no probe. Keep its text on the machine that made it.
    if request.args.first().is_some_and(|arg| arg == "auth") {
        return Ok(if output.status.success() {
            Output::Success(String::new())
        } else {
            Output::Refused {
                detail: String::new(),
                response: String::new(),
            }
        });
    }
    if !output.status.success() {
        return Ok(Output::Refused {
            detail: refusal(&output.stderr),
            response: String::from_utf8_lossy(&output.stdout).into_owned(),
        });
    }
    Ok(Output::Success(
        String::from_utf8_lossy(&output.stdout).into_owned(),
    ))
}

/// The destination shared by the branch, push and hosting commands.
pub(crate) fn preferred_remote(remotes: &str) -> Option<String> {
    remotes
        .lines()
        .find(|name| *name == "origin")
        .or_else(|| remotes.lines().next())
        .map(str::to_owned)
}

async fn remote_names(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
) -> Result<String, HostingError> {
    let read = GitCall::read(background_read(root, &["remote"]));
    Ok(String::from_utf8_lossy(&git.run(place, read).await?.stdout).into_owned())
}

async fn remote_repository(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    remote: &str,
) -> Result<String, HostingError> {
    let read = GitCall::read(background_read(root, &["remote", "get-url", "--", remote]));
    let output = git.run(place, read).await?;
    Ok(repository_key_of(&String::from_utf8_lossy(&output.stdout))?)
}

/// The installed signed-in command for one repository.
pub struct GitHosting<'repo> {
    git: &'repo GitRunner,
    root: &'repo Path,
    place: Option<&'repo Place>,
    kind: GitHostKind,
    repository: String,
    remote: Option<String>,
    budget: api::ReadBudget,
}

impl<'repo> GitHosting<'repo> {
    /// Locates the host by the remote's address, using the registered kind for a private host.
    pub async fn open(
        git: &'repo GitRunner,
        place: Option<&'repo Place>,
        root: &'repo Path,
        pool: &DatabaseReadPool,
    ) -> Result<Self, HostingError> {
        let remotes = remote_names(git, place, root).await?;
        let remote = preferred_remote(&remotes).ok_or(HostingError::NotAvailable)?;
        let repository = remote_repository(git, place, root, &remote).await?;
        Self::for_repository(git, place, root, pool, repository, Some(remote)).await
    }

    /// Opens a specific repository independently of the checkout's branch and preferred remote.
    /// Rejects malformed identities, unregistered hosts and changes of hosting service.
    pub async fn for_request(
        git: &'repo GitRunner,
        place: Option<&'repo Place>,
        root: &'repo Path,
        pool: &DatabaseReadPool,
        request: &ChangeRequestIdentity,
    ) -> Result<Self, HostingError> {
        let repository = request.repository().ok_or(HostingError::Refused)?;
        let host =
            Self::for_repository(git, place, root, pool, repository.to_owned(), None).await?;
        if host.kind != request.host_kind {
            return Err(HostingError::Refused);
        }
        Ok(host)
    }

    async fn for_repository(
        git: &'repo GitRunner,
        place: Option<&'repo Place>,
        root: &'repo Path,
        pool: &DatabaseReadPool,
        repository: String,
        remote: Option<String>,
    ) -> Result<Self, HostingError> {
        let (host, path) = repository
            .split_once('/')
            .ok_or(HostingError::NotAvailable)?;
        if path
            .split('/')
            .any(|segment| segment.is_empty() || matches!(segment, "." | ".."))
            || path.contains(['?', '#', '{', '}', '\\'])
            || path.chars().any(char::is_control)
        {
            return Err(HostingError::NotAvailable);
        }
        let kind = match host {
            "github.com" => GitHostKind::Github,
            "gitlab.com" => GitHostKind::Gitlab,
            _ => {
                let host = host.to_owned();
                pool.read(ReadLength::Short, move |reader| {
                    read_kind(reader, &host).map_err(HostingError::from)
                })
                .await?
                .ok_or(HostingError::NotAvailable)?
            }
        };
        Ok(Self {
            git,
            root,
            place,
            kind,
            repository,
            remote,
            budget: api::ReadBudget::default(),
        })
    }

    /// Binds a repository-local number to its host. A malformed remote cannot supply an identity.
    pub fn identity(
        &self,
        number: ChangeRequestNumber,
    ) -> Result<ChangeRequestIdentity, HostingError> {
        ChangeRequestIdentity::in_repository(self.kind, &self.repository, number)
            .ok_or(HostingError::Refused)
    }

    /// Refuses implicit selection when the number could refer to another remote.
    pub(crate) async fn unambiguous_request(
        &self,
        number: ChangeRequestNumber,
    ) -> Result<ChangeRequestIdentity, HostingError> {
        for name in remote_names(self.git, self.place, self.root).await?.lines() {
            let repository = remote_repository(self.git, self.place, self.root, name).await?;
            if !repository.eq_ignore_ascii_case(&self.repository) {
                return Err(HostingError::Host(
                    "Multiple repositories · Paste the full request URL".into(),
                ));
            }
        }
        self.identity(number)
    }

    /// Finds a configured remote for this exact project before accessing its Git objects.
    pub(crate) async fn comparison_remote(&self) -> Result<String, HostingError> {
        for name in remote_names(self.git, self.place, self.root).await?.lines() {
            let repository = remote_repository(self.git, self.place, self.root, name).await?;
            if repository.eq_ignore_ascii_case(&self.repository) {
                return Ok(name.to_owned());
            }
        }
        Err(HostingError::Host(
            "Open the request's repository to load its files".into(),
        ))
    }

    // The CLI selects the active login for each invocation. Recheck after intervening
    // reads or journal writes. The response must still confirm the intended actor.
    async fn require_viewer(&self, expected: &HostHandle) -> Result<(), HostingError> {
        if self.viewer().await? != *expected {
            return Err(HostingError::Host(
                "Account changed · Reload the request".into(),
            ));
        }
        Ok(())
    }

    /// The authenticated account for this host in this execution environment.
    pub async fn viewer(&self) -> Result<HostHandle, HostingError> {
        match self.kind {
            GitHostKind::Github => github::viewer(self).await,
            GitHostKind::Gitlab => gitlab::viewer(self).await,
        }
    }

    fn canonical_url(
        &self,
        number: ChangeRequestNumber,
        url: &HostingAddress,
    ) -> Result<HostingAddress, HostingError> {
        let expected = self.identity(number)?;
        if ChangeRequestIdentity::from_url(url).as_ref() != Some(&expected) {
            return Err(HostingError::Host(
                "The request's repository changed · Check its URL".into(),
            ));
        }
        Ok(expected.url)
    }

    fn head_repository(&self, project: &str) -> Option<NonEmptyText> {
        let repository = format!("{}/{project}", self.address().0);
        ChangeRequestIdentity::canonical_repository(self.kind, &repository)
            .and_then(NonEmptyText::new)
    }

    /// Reads one request, including a closed request or one from a fork, on any branch.
    /// A redirect to another repository cannot silently reassign a link.
    pub async fn detail(
        &self,
        number: ChangeRequestNumber,
    ) -> Result<ChangeRequestDetail, HostingError> {
        match self.kind {
            GitHostKind::Github => github::detail(self, number).await,
            GitHostKind::Gitlab => gitlab::detail(self, number).await,
        }
    }

    /// Read the live commit and permanent identities without reading the discussions.
    pub(crate) async fn reviewed_head(
        &self,
        number: ChangeRequestNumber,
    ) -> Result<(GitObjectId, ReviewContext), HostingError> {
        match self.kind {
            GitHostKind::Github => github::reviewed_head(self, number).await,
            GitHostKind::Gitlab => gitlab::reviewed_head(self, number).await,
        }
    }

    /// The host and project path used to scope account-specific reads.
    pub fn repository(&self) -> &str {
        &self.repository
    }

    /// The remote's hosting vocabulary.
    pub fn kind(&self) -> GitHostKind {
        self.kind
    }

    fn address(&self) -> (&str, &str) {
        self.repository
            .split_once('/')
            .expect("open split the remote")
    }

    /// Rejects a write or log read that no longer belongs to the active branch.
    pub async fn require_request(
        &self,
        number: ChangeRequestNumber,
        url: &HostingAddress,
    ) -> Result<(), HostingError> {
        let expected = self.canonical_url(number, url)?;
        if self.branch_contains(number, &expected).await? {
            Ok(())
        } else {
            Err(HostingError::Host(
                "The request no longer belongs to this branch.".into(),
            ))
        }
    }

    async fn branch_contains(
        &self,
        number: ChangeRequestNumber,
        url: &HostingAddress,
    ) -> Result<bool, HostingError> {
        let Some(branch) = self.branch().await? else {
            return Ok(false);
        };
        let found = self
            .summaries(&branch)
            .await?
            .iter()
            .any(|row| row.number == number && row.url.as_ref() == Some(url));
        Ok(found && self.branch().await?.as_ref() == Some(&branch))
    }

    /// Bind a local branch to the actual preferred host, leaving unhosted notes private.
    pub async fn review_branch(&self) -> Result<Option<ReviewBranch>, HostingError> {
        let Some(name) = self.branch().await?.and_then(NonEmptyText::new) else {
            return Ok(None);
        };
        Ok(
            ChangeRequestIdentity::canonical_repository(self.kind, &self.repository)
                .and_then(NonEmptyText::new)
                .map(|repository| ReviewBranch { repository, name }),
        )
    }

    /// Branch notes have no request identity. Only a checkout-selected host can bind
    /// them to a request on its active branch at the reviewed commit.
    pub async fn accepts_branch_notes(
        &self,
        request: &GitReviewSubmitRequest,
        source: &ReviewBranch,
    ) -> Result<bool, HostingError> {
        let number = request.change_request_number;
        let target = self.identity(number)?;
        if self.remote.is_none() || !request.targets(&target.url) {
            return Ok(false);
        }
        if self.review_branch().await?.as_ref() != Some(source)
            || !self.branch_contains(number, &target.url).await?
            || self.review_branch().await?.as_ref() != Some(source)
        {
            return Ok(false);
        }
        crate::git::diff::branch::is_current(
            self.git,
            self.place,
            self.root,
            &request.head_commit_id,
        )
        .await
        .map_err(|error| HostingError::Host(error.to_string()))
    }

    /// The current branch for this remote. Detached checkouts have no request list.
    pub async fn branch(&self) -> Result<Option<String>, HostingError> {
        Ok(
            crate::git::worktree::reads::read_current_branch(self.git, self.place, self.root)
                .await?,
        )
    }

    /// Reads every request on the branch with its reviews, threads and checks.
    pub async fn details(&self, branch: &str) -> Result<Vec<ChangeRequestDetail>, HostingError> {
        let mut requests = match self.kind {
            GitHostKind::Github => github::details(self, branch).await?,
            GitHostKind::Gitlab => gitlab::details(self, branch).await?,
        };
        requests.sort_by_key(|row| request_order(row.state, row.number));
        Ok(requests)
    }

    /// Resolve object reads once for removed lines and GitLab's two-sided line positions.
    /// Keep authentication and publication in the original session checkout.
    pub async fn note_source(
        &self,
        pool: &DatabaseReadPool,
        request: &GitReviewSubmitRequest,
        notes: &[ReviewNote],
    ) -> Result<Option<RequestSource>, HostingError> {
        if !notes
            .iter()
            .any(|note| self.kind == GitHostKind::Gitlab || note.side == ReviewNoteSide::Removed)
        {
            return Ok(None);
        }
        let url = self.canonical_url(request.change_request_number, &request.request_url)?;
        Ok(RequestSource::resolve(self.git, pool, self.place, self.root, &url).await?)
    }

    /// Posts one verdict and the eligible notes, reporting partial failures by note.
    pub async fn submit(
        &self,
        request: &GitReviewSubmitRequest,
        notes: &[ReviewNote],
        journal: &impl ReviewJournal,
        source: Option<&RequestSource>,
    ) -> Result<GitReviewSubmitResponse, HostingError> {
        if source.is_some_and(|source| !request.targets(&source.url)) {
            return Err(HostingError::Refused);
        }
        match self.kind {
            GitHostKind::Github => github::submit(self, request, notes, journal).await,
            GitHostKind::Gitlab => {
                let root = source.map_or(self.root, |source| source.root.as_path());
                gitlab::submit(self, request, notes, journal, root).await
            }
        }
    }

    /// Checks a saved review without posting again, including after a branch switch.
    pub async fn recover(
        &self,
        request: &GitReviewSubmitRequest,
        notes: &[ReviewNote],
        receipt: &HostReview,
    ) -> Result<GitReviewSubmitResponse, HostingError> {
        if self.kind != receipt.kind() {
            return Err(HostingError::Host(
                "The hosting service changed. Check the original request.".into(),
            ));
        }
        match receipt {
            HostReview::Preparing { .. } => Err(HostingError::Host(
                "Draft creation was interrupted. Check the unfinished review in your browser."
                    .into(),
            )),
            HostReview::Github { review, comments } => {
                github::reconcile(self, request, review, comments, notes).await
            }
            HostReview::Gitlab {
                drafts,
                after_note,
                prior_verdict,
            } => gitlab::reconcile(self, request, notes, drafts, *after_note, *prior_verdict).await,
        }
    }

    /// Reads a check's log tail only after matching the check to the requested head.
    pub async fn check_log(
        &self,
        request: &GitCheckLogReadRequest,
    ) -> Result<GitCheckLogReadResponse, HostingError> {
        // A CLI account can change between the check lookup and the separate job log read.
        // Never return this output to a different viewer or a replacement request.
        let verify = || async {
            let (head, context) = self.reviewed_head(request.change_request_number).await?;
            if context != request.review_context || head != request.head_commit_id {
                return Err(HostingError::Refused);
            }
            Ok(())
        };
        verify().await?;
        let log = match self.kind {
            GitHostKind::Github => github::check_log(self, request).await,
            GitHostKind::Gitlab => gitlab::check_log(self, request).await,
        }?;
        verify().await?;
        Ok(log)
    }

    /// Resolves the exact base and head the host reports. Missing objects are fetched without
    /// moving local or tracking refs or replacing the person's `FETCH_HEAD`.
    pub async fn comparison(
        &self,
        number: ChangeRequestNumber,
        source: Option<&RequestSource>,
    ) -> Result<BranchPair, HostingError> {
        let pair = match self.kind {
            GitHostKind::Github => {
                let digits = number.get().to_string();
                let output = run(
                    self.git,
                    self.kind,
                    self.place,
                    Some(self.root),
                    &[
                        "pr",
                        "view",
                        &digits,
                        "--repo",
                        &self.repository,
                        "--json",
                        "headRefName,headRefOid,baseRefName,baseRefOid,url",
                    ],
                )
                .await?;
                let request: PullRequest = serde_json::from_slice(&output)?;
                BranchPair {
                    request_url: Some(self.canonical_url(number, &request.url)?),
                    head: ComparisonEnd {
                        name: request.head_ref_name,
                        commit: request.head_ref_oid,
                    },
                    base: ComparisonEnd {
                        name: request.base_ref_name,
                        commit: request.base_ref_oid,
                    },
                }
            }
            GitHostKind::Gitlab => {
                let request = gitlab::read(self, number).await?;
                let refs = request.diff_refs.ok_or(HostingError::Refused)?;
                BranchPair {
                    request_url: Some(request.web_url),
                    head: ComparisonEnd {
                        name: request.source_branch.into_string(),
                        commit: refs.head_sha,
                    },
                    base: ComparisonEnd {
                        name: request.target_branch.into_string(),
                        commit: refs.base_sha,
                    },
                }
            }
        };
        let objects;
        let project = if let Some(source) = source {
            if pair.request_url.as_ref() != Some(&source.url) {
                return Err(HostingError::Refused);
            }
            objects = GitHosting {
                root: &source.root,
                git: self.git,
                place: self.place,
                kind: self.kind,
                repository: self.repository.clone(),
                remote: None,
                budget: api::ReadBudget::default(),
            };
            &objects
        } else {
            self
        };
        project
            .ensure_objects(&[&pair.base.commit, &pair.head.commit])
            .await?;
        Ok(pair)
    }

    /// Fetch only verified, missing commits, leaving refs and `FETCH_HEAD` untouched.
    pub(crate) async fn ensure_objects(
        &self,
        commits: &[&GitObjectId],
    ) -> Result<(), HostingError> {
        let mut missing = Vec::new();
        for commit in commits {
            let probe = GitCall::read(background_read(
                self.root,
                &["cat-file", "-e", commit.as_str()],
            ));
            match self.git.run(self.place, probe).await {
                Ok(_) => (),
                Err(error) if error.exit_code().is_some() => missing.push(commit.as_str()),
                Err(error) => return Err(error.into()),
            }
        }
        if !missing.is_empty() {
            let remote = self.comparison_remote().await?;
            let mut fetch = vec![
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--no-auto-maintenance",
                "--refmap=",
                "--",
                remote.as_str(),
            ];
            fetch.extend(missing);
            self.git
                .run(
                    self.place,
                    GitCall::read(background_read(self.root, &fetch)),
                )
                .await?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    url: HostingAddress,
    head_ref_name: String,
    head_ref_oid: GitObjectId,
    base_ref_name: String,
    base_ref_oid: GitObjectId,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct DiffRefs {
    #[serde(rename = "start_sha")]
    target_at_start: GitObjectId,
    head_sha: GitObjectId,
    base_sha: GitObjectId,
}
