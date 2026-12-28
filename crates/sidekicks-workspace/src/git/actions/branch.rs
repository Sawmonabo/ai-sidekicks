//! Session checkout and branch facts. Only Git's local tracking refs answer how far behind
//! the branch is. Refreshing Review never starts its own fetch.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::git::hosting::ChangeRequestIdentity;
use sidekicks_contracts::git::local::{
    GitBranchContextReadResponse, PendingGitOperation, PendingGitOperationKind,
};
use sidekicks_contracts::git::shared::{ChangeRequestNumber, GitRefName};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::mount::{RepoMountId, VcsType};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};

use super::ActionError;
use crate::git::operations::{MERGE_HEAD, REBASE_FOLDER_NAMES};
use crate::git::process::hosting::{GitHosting, HostingError, preferred_remote};
use crate::git::process::{GitCall, GitRunner, background_read, strip_line_end};
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::fetch::read_counts_as_of;
use crate::git::worktree::reads::{
    UpstreamDistanceRead, commit_count, read_current_branch, read_ref_heads,
    read_remote_default_branch, read_tree_git_folder,
};
use crate::git::worktree::uncommitted::count_changes;
use crate::working_folder::{SessionWorkingFolder, read_working_folder};

/// One session's attached checkout, resolved afresh before each write.
pub struct Checkout {
    pub(super) git: GitRunner,
    pub(super) root: PathBuf,
    pub(super) place: Option<Place>,
    pub(super) session: SessionId,
    pub(super) mount: RepoMountId,
    pool: Arc<DatabaseReadPool>,
    folder: SessionWorkingFolder,
    base: Option<String>,
    counts_as_of: Option<WireInstant>,
}

pub(super) struct Branch {
    pub(super) head: String,
    pub(super) tip: Option<String>,
    pub(super) remote: Option<String>,
    pub(super) base: String,
    pub(super) pushed: bool,
    default: String,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    unpushed: u64,
}

impl Checkout {
    /// Resolves only the project's own live checkout, never a chat or workflow run.
    pub async fn open(
        git: GitRunner,
        pool: Arc<DatabaseReadPool>,
        session: SessionId,
    ) -> Result<Self, ActionError> {
        let reads = Arc::clone(&pool);
        pool.read(ReadLength::Short, move |reader| {
            let folder = read_working_folder(reader, &session)?;
            let repo = folder
                .repository
                .as_ref()
                .filter(|repo| repo.is_project() && repo.vcs_type == VcsType::Git)
                .ok_or(ActionError::Unavailable)?;
            let base = reader
                .query_row(
                    "SELECT context.base_branch FROM branch_contexts context
                 JOIN workspaces workspace ON workspace.id=context.workspace_id
                 WHERE workspace.session_id=? AND workspace.workflow_run_id IS NULL
                 ORDER BY context.updated_at DESC, context.id DESC LIMIT 1",
                    [session.text().as_str()],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            Ok::<_, ActionError>(Self {
                git,
                session,
                pool: reads,
                mount: repo.repo_mount_id,
                root: repo.checkout().to_owned(),
                place: folder.place.clone(),
                base,
                counts_as_of: read_counts_as_of(reader, &repo.repo_mount_id)?,
                folder,
            })
        })
        .await
    }

    /// The folder identity shared by sessions working in this checkout.
    pub fn folder(&self) -> (Option<&Place>, &Path) {
        (self.place.as_ref(), &self.root)
    }

    /// Opens the configured tool on this session's side of the platform boundary.
    pub async fn hosting(&self) -> Result<GitHosting<'_>, HostingError> {
        GitHosting::open(&self.git, self.place.as_ref(), &self.root, &self.pool).await
    }

    /// Opens an explicitly selected request in this checkout's execution environment.
    /// Its host must be public or registered here, even for an imported link.
    pub async fn request_host(
        &self,
        request: &ChangeRequestIdentity,
    ) -> Result<GitHosting<'_>, HostingError> {
        GitHosting::for_request(
            &self.git,
            self.place.as_ref(),
            &self.root,
            &self.pool,
            request,
        )
        .await
    }

    /// Resolves a bare number only if all configured remotes identify the same repository.
    pub async fn request_number(
        &self,
        number: ChangeRequestNumber,
    ) -> Result<ChangeRequestIdentity, HostingError> {
        let host = self.hosting().await?;
        host.unambiguous_request(number).await
    }

    /// Reads the ship strip, including the editable text offered for a request.
    pub async fn context(&self) -> Result<GitBranchContextReadResponse, ActionError> {
        let (branch, pending_operation, count) =
            tokio::try_join!(self.branch(), self.pending(), async {
                Ok::<_, ActionError>(
                    count_changes(&self.git, self.place.as_ref(), &self.root).await?,
                )
            },)?;
        let mut change_requests = Vec::new();
        let mut host_kind = None;
        if branch.remote.is_some() && branch.head != "HEAD" {
            let requests = async {
                let host = self.hosting().await?;
                Ok::<_, HostingError>((host.kind(), host.summaries(&branch.head).await?))
            }
            .await;
            match requests {
                Ok((kind, rows)) => {
                    host_kind = Some(kind);
                    change_requests = rows;
                }
                Err(HostingError::NotAvailable) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (proposed_title, proposed_description) = if let Some(tip) = branch.tip {
            let text = self
                .read(&[
                    "log",
                    "-1",
                    "--no-show-signature",
                    "--no-notes",
                    "--format=%s%x00%b",
                    &tip,
                    "--",
                ])
                .await?;
            let (subject, body) = text.split_once('\0').ok_or(ActionError::Invalid)?;
            (subject.to_owned(), body.trim_end().to_owned())
        } else {
            (String::new(), String::new())
        };
        Ok(GitBranchContextReadResponse {
            head_branch: GitRefName::new(branch.head)?,
            base_branch: GitRefName::new(branch.base)?,
            default_branch: GitRefName::new(branch.default)?,
            upstream_ref: branch.upstream.map(GitRefName::new).transpose()?,
            uncommitted_file_count: SafeInt::from_usize(count),
            ahead_of_base: commit_count(branch.ahead),
            behind_base: commit_count(branch.behind),
            unpushed_commit_count: commit_count(branch.unpushed),
            never_left_machine: !branch.pushed,
            has_remote: branch.remote.is_some(),
            pending_operation,
            host_kind,
            change_requests,
            proposed_title,
            proposed_description,
            counts_as_of: self.counts_as_of.clone(),
        })
    }

    pub(super) async fn read(&self, args: &[&str]) -> Result<String, ActionError> {
        let output = self
            .git
            .run(
                self.place.as_ref(),
                GitCall::read(background_read(&self.root, args)),
            )
            .await?;
        Ok(String::from_utf8_lossy(&strip_line_end(output.stdout)).into_owned())
    }

    pub(super) async fn binding(&self) -> Result<Sha256Hex, ActionError> {
        let source = CheckoutSource::project(&self.git, &self.pool, &self.folder)
            .await?
            .ok_or(ActionError::Unavailable)?;
        let repo = self
            .folder
            .repository
            .as_ref()
            .ok_or(ActionError::Unavailable)?;
        source
            .identity_binding(repo.lineage_id, &source.execution_root)
            .ok_or(ActionError::Unavailable)
    }

    pub(super) async fn branch(&self) -> Result<Branch, ActionError> {
        let main = &self
            .folder
            .repository
            .as_ref()
            .ok_or(ActionError::Unavailable)?
            .repository_root;
        let place = self.place.as_ref();
        let (head, remote_default, remotes) = tokio::try_join!(
            async {
                Ok::<_, ActionError>(read_current_branch(&self.git, place, &self.root).await?)
            },
            async {
                Ok::<_, ActionError>(read_remote_default_branch(&self.git, place, main).await?)
            },
            self.read(&["remote"]),
        )?;
        let head = head.unwrap_or_else(|| "HEAD".into());
        let default = match remote_default {
            Some(default) => default,
            None if &self.root != main => read_current_branch(&self.git, place, main)
                .await?
                .unwrap_or_else(|| head.clone()),
            None => head.clone(),
        };
        let base = self.base.clone().unwrap_or_else(|| default.clone());
        let remote = preferred_remote(&remotes);
        let remote_name = remote.as_deref().unwrap_or("origin");
        let head_ref = format!("refs/heads/{head}");
        let base_ref = format!("refs/heads/{base}");
        let tracking = format!("refs/remotes/{remote_name}/{head}");
        let target = format!("refs/remotes/{remote_name}/{base}");
        let refs = read_ref_heads(
            &self.git,
            place,
            &self.root,
            &[&head_ref, &base_ref, &tracking, &target],
            UpstreamDistanceRead::Skipped,
        )
        .await?;
        let current = refs.get(&head_ref);
        let mut branch = Branch {
            head,
            remote,
            base,
            default,
            tip: current.map(|row| row.commit.clone()),
            upstream: current.and_then(|row| row.upstream.clone()),
            pushed: refs.contains_key(&tracking),
            ahead: 0,
            behind: 0,
            unpushed: 0,
        };
        if let Some(current) = current {
            if let Some(other) = refs.get(&target).or_else(|| refs.get(&base_ref)) {
                (branch.ahead, branch.behind) =
                    self.distance(&current.commit, &other.commit).await?;
            } else if branch.base != branch.head {
                return Err(ActionError::Unavailable);
            }
            branch.unpushed = match refs.get(&tracking) {
                Some(_) if branch.head == branch.base => branch.ahead,
                Some(tip) => self.distance(&current.commit, &tip.commit).await?.0,
                None if branch.head != branch.base => branch.ahead,
                None => self
                    .read(&["rev-list", "--count", &current.commit])
                    .await?
                    .parse()?,
            };
        }
        Ok(branch)
    }

    async fn distance(&self, head: &str, base: &str) -> Result<(u64, u64), ActionError> {
        if head == base {
            return Ok((0, 0));
        }
        let counts = self
            .read(&[
                "rev-list",
                "--count",
                "--left-right",
                &format!("{head}...{base}"),
                "--",
            ])
            .await?;
        let (ahead, behind) = counts.split_once('\t').ok_or(ActionError::Invalid)?;
        Ok((ahead.parse()?, behind.parse()?))
    }

    pub(super) async fn pending(&self) -> Result<Option<PendingGitOperation>, ActionError> {
        let place = self.place.as_ref();
        let folder = read_tree_git_folder(&self.git, place, &self.root).await?;
        use PendingGitOperationKind::{Bisect, Merge, Rebase};
        for (marker, kind, end) in [
            (REBASE_FOLDER_NAMES[0], Rebase, "git rebase --continue"),
            (REBASE_FOLDER_NAMES[1], Rebase, "git rebase --continue"),
            (MERGE_HEAD, Merge, "git merge --continue"),
            ("BISECT_START", Bisect, "git bisect reset"),
        ] {
            if crate::wsl::entry_kind(&self.git, place, &folder.join(marker))
                .await?
                .is_some()
            {
                return Ok(Some(PendingGitOperation {
                    kind,
                    end_command: NonEmptyText::new(end.to_owned()).expect("a command"),
                }));
            }
        }
        Ok(None)
    }
}
