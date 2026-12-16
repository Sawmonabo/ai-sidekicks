//! Read hosting metadata through the installed CLI in the session's repository. The program's
//! own account and repository selection stay with it.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::git::hosting::GitHostKind;
use sidekicks_contracts::git::shared::ChangeRequestNumber;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::find_executables;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_std::child_run::{ChildRunError, run_child_to_end};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};

use super::{GitCall, GitError, GitRunner, background_read};
use crate::clone::destination::repository_key_of;
use crate::git::diff::branch::{BranchPair, ComparisonEnd};

use crate::git::hosting::read_kind;

mod requests;

/// Why the hosting operation could not be completed.
#[derive(Debug, thiserror::Error)]
pub enum HostingError {
    /// The repository could not be read.
    #[error(transparent)]
    Git(#[from] GitError),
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
    /// An expected field was absent or unreadable.
    #[error("The hosting tool's reply could not be read")]
    Reply(#[from] serde_json::Error),
    /// The repository address cannot be read.
    #[error("The repository address could not be read")]
    Address(#[from] std::io::Error),
}

/// Whether the host's CLI is installed and reports a signed-in account for this host.
pub async fn signed_in(
    git: &GitRunner,
    kind: GitHostKind,
    host: &str,
) -> Result<bool, HostingError> {
    match run(
        git,
        kind,
        None,
        None,
        &["auth", "status", "--hostname", host],
    )
    .await
    {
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
}

impl Operation for Request {
    const SERVICE: &'static str = "git-hosting";
}

#[derive(Serialize, Deserialize)]
enum Output {
    Missing,
    Refused(String),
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
    let result = local_run(git, request.kind, request.root.as_deref(), &args)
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
    if let Some(Place::Wsl(place)) = place {
        let request = Request {
            kind,
            root: root.map(Path::to_owned),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        };
        return Ok(wsl::request(git.spawner(), place, &request).await?);
    }
    local_run(git, kind, root, args).await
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
        Output::Refused(_) => Err(HostingError::Refused),
    }
}

fn tool_name(kind: GitHostKind) -> &'static str {
    match kind {
        GitHostKind::Github => "gh",
        GitHostKind::Gitlab => "glab",
    }
}

async fn local_run(
    git: &GitRunner,
    kind: GitHostKind,
    root: Option<&Path>,
    args: &[&str],
) -> Result<Output, HostingError> {
    let login = git.login_environment.snapshot();
    let search = std::sync::Arc::clone(&login);
    let name = tool_name(kind);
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
        args.iter().map(std::ffi::OsString::from).collect(),
        Vec::new(),
        false,
        Stdio::piped(),
    );
    if let Some(root) = root {
        command.current_dir(root);
    }
    command
        .env("GH_PROMPT_DISABLED", "1")
        .env("GLAB_NO_PROMPT", "1");
    let output = run_child_to_end(
        &git.spawner,
        move || Ok(command),
        None,
        git.limits.timeout,
        git.limits.output_bytes,
        Some(&git.tree_ends),
    )
    .await?;
    if !output.status.success() {
        return Ok(Output::Refused(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(Output::Success(
        String::from_utf8_lossy(&output.stdout).into_owned(),
    ))
}

/// The installed signed-in command for one repository.
pub struct GitHosting<'repo> {
    git: &'repo GitRunner,
    root: &'repo Path,
    place: Option<&'repo Place>,
    kind: GitHostKind,
    repository: String,
}

impl<'repo> GitHosting<'repo> {
    /// Locates the host by the remote's address, using the registered kind for a private host.
    pub async fn open(
        git: &'repo GitRunner,
        place: Option<&'repo Place>,
        root: &'repo Path,
        pool: &DatabaseReadPool,
    ) -> Result<Self, HostingError> {
        let read = GitCall::read(background_read(root, &["remote", "get-url", "origin"]));
        let output = git.run(place, read).await?;
        let repository = repository_key_of(&String::from_utf8_lossy(&output.stdout))?;
        let (host, _) = repository
            .split_once('/')
            .ok_or(HostingError::NotAvailable)?;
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
        })
    }

    /// The remote's hosting vocabulary.
    pub fn kind(&self) -> GitHostKind {
        self.kind
    }

    /// Resolves the exact base and head the host reports. Missing objects are fetched without
    /// moving local or tracking refs or replacing the person's FETCH_HEAD.
    pub async fn comparison(
        &self,
        number: ChangeRequestNumber,
    ) -> Result<BranchPair, HostingError> {
        let number = number.get().to_string();
        let pair = match self.kind {
            GitHostKind::Github => {
                let output = run(
                    self.git,
                    self.kind,
                    self.place,
                    Some(self.root),
                    &[
                        "pr",
                        "view",
                        &number,
                        "--repo",
                        &self.repository,
                        "--json",
                        "headRefName,headRefOid,baseRefName,baseRefOid",
                    ],
                )
                .await?;
                let request: PullRequest = serde_json::from_slice(&output)?;
                BranchPair {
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
                let output = run(
                    self.git,
                    self.kind,
                    self.place,
                    Some(self.root),
                    &[
                        "mr",
                        "view",
                        &number,
                        "--repo",
                        &self.repository,
                        "--output",
                        "json",
                    ],
                )
                .await?;
                let request: MergeRequest = serde_json::from_slice(&output)?;
                BranchPair {
                    head: ComparisonEnd {
                        name: request.source_branch,
                        commit: request.diff_refs.head_sha,
                    },
                    base: ComparisonEnd {
                        name: request.target_branch,
                        commit: request.diff_refs.base_sha,
                    },
                }
            }
        };
        let mut fetch = vec![
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--no-auto-maintenance",
            "--refmap=",
            "origin",
        ];
        let initial = fetch.len();
        for commit in [&pair.base.commit, &pair.head.commit] {
            let probe = GitCall::read(background_read(
                self.root,
                &["cat-file", "-e", commit.as_str()],
            ));
            match self.git.run(self.place, probe).await {
                Ok(_) => (),
                Err(error) if error.exit_code().is_some() => fetch.push(commit.as_str()),
                Err(error) => return Err(error.into()),
            }
        }
        if fetch.len() > initial {
            self.git
                .run(
                    self.place,
                    GitCall::read(background_read(self.root, &fetch)),
                )
                .await?;
        }
        Ok(pair)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    head_ref_name: String,
    head_ref_oid: GitObjectId,
    base_ref_name: String,
    base_ref_oid: GitObjectId,
}

#[derive(Deserialize)]
struct MergeRequest {
    source_branch: String,
    target_branch: String,
    diff_refs: DiffRefs,
}

#[derive(Deserialize)]
struct DiffRefs {
    head_sha: GitObjectId,
    base_sha: GitObjectId,
}
