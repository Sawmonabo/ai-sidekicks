//! Git actions preview and run the same argument lists. A retry keeps the already completed
//! steps, even when the first push changed what a fresh preview would offer.

use std::path::Path;
use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::git::local::{
    GitActionPreviewRequest, GitActionPreviewResponse, GitSettledPayload,
};
use sidekicks_contracts::git::shared::{GitRefName, GitShortObjectId};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{NonEmptyText, TextError};
use sidekicks_store::database::connection::read_pool::DatabaseReadError;

use crate::git::process::hosting::HostingError;
use crate::git::process::{GitCall, GitError, in_folder};
use crate::working_folder::WorkingFolderReadError;

mod branch;

pub use branch::Checkout;

/// Why a checkout, its current branch or an action could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// The session has no attached project.
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    /// The pool could not serve this read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// The saved checkout could not be read.
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    /// A Git read failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The host could not be read.
    #[error(transparent)]
    Hosting(#[from] HostingError),
    /// The pending operation could not be read.
    #[error(transparent)]
    Read(#[from] std::io::Error),
    /// A branch name could not cross the wire.
    #[error(transparent)]
    Name(#[from] TextError),
    /// A count printed by Git could not be read.
    #[error(transparent)]
    Count(#[from] std::num::ParseIntError),
    /// A command or its result contains invalid text.
    #[error("Could not read the Git command or its result")]
    Invalid,
    /// There is no suitable checkout or the checkout changed.
    #[error("The working folder changed. Check the branch and try again.")]
    Unavailable,
}

/// A preview retained through execution, including the exact checkout it describes.
#[derive(Clone)]
pub struct Plan {
    checkout: Arc<Checkout>,
    branch: GitRefName,
    steps: Vec<Step>,
    preview: GitActionPreviewResponse,
}

#[derive(Clone)]
struct Step {
    command: Vec<String>,
    kind: Kind,
}

#[derive(Clone, Copy)]
enum Kind {
    Stage,
    Commit,
    Push,
    Pull,
    Create,
}

impl Checkout {
    /// Constructs the commands against fresh refs. A retry reconstructs the original first
    /// push even if it succeeded before a later command failed.
    pub async fn plan(
        self: Arc<Self>,
        request: &GitActionPreviewRequest,
        original_steps: Option<usize>,
    ) -> Result<Plan, ActionError> {
        let (branch, pending) = tokio::try_join!(self.branch(), self.pending())?;
        if pending.is_some() || branch.head == "HEAD" {
            return Err(ActionError::Unavailable);
        }
        let mut steps = Vec::new();
        let mut step = |kind, command: Vec<String>| steps.push(Step { kind, command });
        let remote = branch.remote.as_deref();
        let push = || -> Result<Vec<String>, ActionError> {
            let remote = remote.ok_or(ActionError::Unavailable)?;
            Ok(vec![
                "git".into(),
                "push".into(),
                "--set-upstream".into(),
                "--".into(),
                remote.into(),
                format!("refs/heads/{}:refs/heads/{}", branch.head, branch.head),
            ])
        };
        match request {
            GitActionPreviewRequest::Commit { form_values, .. } => {
                step(Kind::Stage, vec!["git".into(), "add".into(), "-A".into()]);
                let mut args = vec![
                    "git".into(),
                    "commit".into(),
                    "-m".into(),
                    form_values.subject.as_str().into(),
                ];
                if let Some(body) = &form_values.body
                    && !body.is_empty()
                {
                    args.extend(["-m".into(), body.clone()]);
                }
                step(Kind::Commit, args);
            }
            GitActionPreviewRequest::Push { .. } => step(Kind::Push, push()?),
            GitActionPreviewRequest::Pull { .. } => {
                step(
                    Kind::Pull,
                    vec![
                        "git".into(),
                        "pull".into(),
                        "--rebase".into(),
                        "--".into(),
                        remote.ok_or(ActionError::Unavailable)?.into(),
                        format!("refs/heads/{}", branch.base),
                    ],
                );
            }
            GitActionPreviewRequest::OpenChangeRequest { form_values, .. } => {
                let host = self.hosting().await?;
                if original_steps.map_or(!branch.pushed, |count| count == 2) {
                    step(Kind::Push, push()?);
                }
                step(Kind::Create, host.create_command(&branch.head, form_values));
            }
        }
        let commands = steps
            .iter()
            .map(|step| {
                let line = shlex::try_join(step.command.iter().map(String::as_str))
                    .map_err(|_nul| ActionError::Invalid)?;
                NonEmptyText::new(line).ok_or(ActionError::Invalid)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut digest = Sha256::new();
        digest.update(serde_json::to_vec(&self.place).map_err(|_| ActionError::Invalid)?);
        digest.update(self.root.as_os_str().as_encoded_bytes());
        // A redirected remote must invalidate consent even when its short name stays the same.
        if let Some(remote) = remote
            && !matches!(request, GitActionPreviewRequest::Commit { .. })
        {
            let destinations = self
                .read(&["remote", "get-url", "--all", "--", remote])
                .await?;
            digest.update([0]);
            digest.update(destinations.as_bytes());
            if steps.iter().any(|step| matches!(step.kind, Kind::Push)) {
                let push = self
                    .read(&["remote", "get-url", "--push", "--all", "--", remote])
                    .await?;
                digest.update([0]);
                digest.update(push.as_bytes());
            }
        }
        for field in [
            branch.head.as_str(),
            branch.tip.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .chain(commands.iter().map(NonEmptyText::as_str))
        {
            digest.update([0]);
            digest.update(field.as_bytes());
        }
        let preview_key = NonEmptyText::new(base16ct::lower::encode_string(&digest.finalize()))
            .expect("a SHA-256 digest has hex digits");
        Ok(Plan {
            checkout: self,
            branch: GitRefName::new(branch.head)?,
            steps,
            preview: GitActionPreviewResponse {
                commands: BoundedVec::new(commands).expect("every action has at least one command"),
                preview_key,
            },
        })
    }
}

impl Plan {
    /// The preview to send to the reader.
    pub fn preview(&self) -> &GitActionPreviewResponse {
        &self.preview
    }

    /// The folder identity shared by all sessions working in this checkout.
    pub fn folder(&self) -> (Option<&Place>, &Path) {
        (self.checkout.place.as_ref(), &self.checkout.root)
    }

    /// The session receiving this action's events.
    pub fn session(&self) -> SessionId {
        self.checkout.session
    }

    /// The action to name if a command fails.
    pub fn action(&self, index: usize) -> NonEmptyText {
        let step = &self.steps[index];
        let action = match step.kind {
            Kind::Commit | Kind::Stage => "Commit",
            Kind::Push => "Push",
            Kind::Pull => "Pull",
            Kind::Create if step.command[0] == "glab" => "Open merge request",
            Kind::Create => "Open pull request",
        };
        NonEmptyText::new(action.to_owned()).expect("every action has a name")
    }

    /// Runs one previewed command. The caller scrubs either output before publishing it.
    pub async fn run(&self, index: usize) -> Result<String, String> {
        let step = &self.steps[index];
        let args = step.command[1..]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let checkout = &self.checkout;
        if matches!(step.kind, Kind::Create) {
            let host = checkout
                .hosting()
                .await
                .map_err(|error| error.to_string())?;
            return host.create(&args).await;
        }
        let call = GitCall::write(in_folder(&checkout.root, &args));
        match checkout.git.run(checkout.place.as_ref(), call).await {
            Ok(output) => Ok(format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                output.stderr
            )),
            Err(GitError::Exited { stderr, stdout, .. }) => {
                Err(format!("{}{}", String::from_utf8_lossy(&stdout), stderr))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Reads the result after the command succeeded. A failed result read must never repeat
    /// a successful write.
    pub async fn settlement(
        &self,
        index: usize,
        output: &str,
    ) -> Result<Option<GitSettledPayload>, ActionError> {
        let session_id = self.session();
        let branch = self.branch.clone();
        let checkout = &self.checkout;
        let event = match self.steps[index].kind {
            Kind::Stage => return Ok(None),
            Kind::Commit => {
                let text = checkout
                    .read(&[
                        "log",
                        "-1",
                        "--no-show-signature",
                        "--no-notes",
                        "--format=%H%x00%h%x00%s",
                        "HEAD",
                        "--",
                    ])
                    .await?;
                let mut fields = text.splitn(3, '\0');
                let commit_id = fields
                    .next()
                    .and_then(|s| GitObjectId::new(s.to_owned()))
                    .ok_or(ActionError::Invalid)?;
                let short_id = fields
                    .next()
                    .and_then(|s| GitShortObjectId::new(s.to_owned()))
                    .ok_or(ActionError::Invalid)?;
                GitSettledPayload::Committed {
                    session_id,
                    commit_id,
                    short_id,
                    run_id: None,
                    subject: fields.next().ok_or(ActionError::Invalid)?.to_owned(),
                }
            }
            Kind::Push => GitSettledPayload::Pushed { session_id, branch },
            Kind::Pull => GitSettledPayload::Pulled {
                session_id,
                branch,
                commit_id: GitObjectId::new(checkout.read(&["rev-parse", "HEAD"]).await?)
                    .ok_or(ActionError::Invalid)?,
            },
            Kind::Create => {
                let host = checkout.hosting().await?;
                let created = host.created(branch.as_str(), output).await?;
                GitSettledPayload::PullRequestOpened {
                    session_id,
                    host_kind: host.kind(),
                    request_number: created.number,
                    request_url: created.url,
                    run_id: None,
                }
            }
        };
        Ok(Some(event))
    }
}
