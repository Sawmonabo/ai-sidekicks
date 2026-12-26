//! Review reads one comparison at a time. Attribute only paths named by a checkpoint or by a
//! step in the selected interval, and commits that name their own run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_artifact::read::workspace_version_count;
use sidekicks_contracts::canonical_json::CanonicalBytes;
use sidekicks_contracts::git::local::summary::{GitDiffSummaryRequest, GitDiffSummaryResponse};
use sidekicks_contracts::git::local::{
    DiffCommit, DiffCommitAgent, GitDiffReadRequest, GitDiffReadResponse, WorkflowRunSnapshotPoint,
};
use sidekicks_contracts::git::methods::{GitDiffRead, GitDiffSummary};
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    GitDiffRange, GitObjectId, ProjectFileReadRequest, ProjectFileReadResponse, ProjectFileSide,
    ReviewCheckout,
};
use sidekicks_contracts::repo::methods::ProjectFileRead;
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::methods::TranscriptPathResolve;
use sidekicks_contracts::transcript::path::{
    TranscriptPathResolveRequest, TranscriptPathResolveResponse,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::checkpoints::command_windows::versions::checkout_path;
use sidekicks_session::run::agent::{RunAgentReadError, RunAgentReader};
use sidekicks_session::run::checkout::{RunCheckout, read_run_checkout};
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_store::credential_store::seed_item::Seed;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{text_column, unsigned_integer_column};
use sidekicks_workflow::runs::files::read_step_files;
use sidekicks_workspace::git::diff::branch::{BranchPair, local_branches, read_branch};
use sidekicks_workspace::git::diff::document::{project_registration, resolve_paths};
use sidekicks_workspace::git::diff::editor::offer_paths;
use sidekicks_workspace::git::diff::working::{PlainCapture, read_changes, read_summary};
use sidekicks_workspace::git::diff::{DiffError, FilePatch};
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::process::hosting::{GitHosting, HostingError};
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::TurnSnapshotService;
use sidekicks_workspace::git::turn_snapshot::service::run_refs::RunDiffError;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};

use self::gap::GapOrigin;

mod gap;

/// The exact session workspace and registration admitted for a comparison.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProjectOwner {
    checkout: ReviewCheckout,
    registration: Sha256Hex,
}

/// The recorded branch, newest checkpoint by path, run's owning session and pinned definition.
pub(crate) const GIT_DIFF_STATEMENT_CAPACITY: usize = 4;

const WORKING_FOLDER_FAILURE: &str = "Couldn't load working folder";

/// The shared comparison reader and verifier of notes on returned lines.
pub(crate) struct Review {
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    snapshots: Arc<TurnSnapshotService>,
    data_folder: PathBuf,
    gap_key: tokio::sync::OnceCell<Arc<Seed>>,
}

/// A project read on the runner and disk that verified its ownership.
pub(super) struct Project<'a> {
    pub(super) git: &'a GitRunner,
    pub(super) root: PathBuf,
    pub(super) place: Option<Place>,
    capture: Option<(&'a Path, PlainCapture)>,
}

struct Comparison {
    head: String,
    head_commit_id: Option<GitObjectId>,
    post_image: Option<GitObjectId>,
    request_url: Option<HostingAddress>,
    request_base_commit_id: Option<GitObjectId>,
    base: String,
    base_commit_id: GitObjectId,
    commits: Option<Vec<DiffCommit>>,
    patches: Vec<FilePatch>,
}

/// Why a comparison or its project admission failed.
#[derive(Debug, thiserror::Error)]
pub(super) enum ReviewError {
    #[error("Couldn't prepare file context")]
    GapKey(#[source] getrandom::Error),
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Agent(#[from] RunAgentReadError),
    #[error(transparent)]
    Git(#[from] DiffError),
    #[error(transparent)]
    Hosting(#[from] HostingError),
    #[error(transparent)]
    Snapshot(#[from] RunDiffError),
    #[error("The working folder is unavailable")]
    Unavailable,
}

/// Registers Review's comparisons and the session header's working change counts.
pub(crate) fn register_git_diff(
    builder: &mut MethodRegistryBuilder,
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    snapshots: Arc<TurnSnapshotService>,
    data_folder: PathBuf,
) -> Result<Arc<Review>, RegistrationError> {
    let service = Arc::new(Review {
        git,
        reads,
        snapshots,
        data_folder,
        gap_key: tokio::sync::OnceCell::new(),
    });
    let files = Arc::clone(&service);
    builder.register::<ProjectFileRead, _>(
        move |request: ProjectFileReadRequest, context: HandlerContext| {
            let files = Arc::clone(&files);
            async move {
                let selected = tokio::sync::OnceCell::new();
                read(context, "Couldn't load file", || async {
                    let reply = files.document(&request, &selected).await;
                    if matches!(request, ProjectFileReadRequest::Gap(_))
                        && matches!(reply, Err(ReviewError::Unavailable))
                    {
                        return Ok(ProjectFileReadResponse::Stale {});
                    }
                    reply
                })
                .await
            }
            .boxed()
        },
    )?;
    let paths = Arc::clone(&service);
    builder.register::<TranscriptPathResolve, _>(
        move |request: TranscriptPathResolveRequest, context: HandlerContext| {
            let paths = Arc::clone(&paths);
            async move {
                let session_id = request.session_id();
                let folder = tokio::sync::OnceCell::new();
                read(context, "Couldn't check file paths", || async {
                    // A retry must check the same workspace as the first attempt.
                    let selected = folder.get_or_try_init(|| paths.folder(session_id)).await?;
                    paths
                        .resolve(session_id, selected, Some(request.clone()))
                        .await
                })
                .await
            }
            .boxed()
        },
    )?;
    let review = Arc::clone(&service);
    builder.register::<GitDiffRead, _>(
        move |request: GitDiffReadRequest, context: HandlerContext| {
            let review = Arc::clone(&review);
            async move {
                let message = match request {
                    GitDiffReadRequest::Changes { .. } => WORKING_FOLDER_FAILURE,
                    GitDiffReadRequest::Branch { .. } => "Couldn't load branch",
                    GitDiffReadRequest::ChangeRequest { .. } => "Couldn't load change request",
                    GitDiffReadRequest::WorkflowRun { .. } => "Couldn't load changes",
                };
                let selected = tokio::sync::OnceCell::new();
                read(context, message, || review.comparison(&request, &selected)).await
            }
            .boxed()
        },
    )?;
    let summaries = Arc::clone(&service);
    builder.register::<GitDiffSummary, _>(
        move |request: GitDiffSummaryRequest, context: HandlerContext| {
            let review = Arc::clone(&summaries);
            async move {
                let selected = tokio::sync::OnceCell::new();
                read(context, WORKING_FOLDER_FAILURE, || {
                    review.summary(&request, &selected)
                })
                .await
            }
            .boxed()
        },
    )?;
    Ok(service)
}

async fn read<T, F>(
    context: HandlerContext,
    message: &'static str,
    operation: impl FnMut() -> F,
) -> Result<T, HandlerError>
where
    F: Future<Output = Result<T, ReviewError>>,
{
    let retryable = |error: &ReviewError| {
        matches!(
            error,
            ReviewError::Git(DiffError::Git(_) | DiffError::Read(_)) | ReviewError::Snapshot(_)
        ) || matches!(error, ReviewError::Hosting(host) if host.is_retryable())
    };
    let result = tokio::select! {
        () = context.cancellation.cancelled() => return Err(HandlerError::Canceled),
        result = read_with_one_retry(operation, retryable) => result,
    };
    result.map_err(|error| {
        if let ReviewError::Folder(WorkingFolderReadError::Refused(refusal)) = error {
            return HandlerError::from(refusal);
        }
        DomainError::new(message, RefusalCode::GitReadFailed)
            .with_source(error)
            .into()
    })
}

impl Review {
    async fn folder(&self, session_id: SessionId) -> Result<SessionWorkingFolder, ReviewError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                read_working_folder(reader, &session_id).map_err(ReviewError::from)
            })
            .await
    }

    async fn resolve(
        &self,
        session_id: SessionId,
        folder: &SessionWorkingFolder,
        request: Option<TranscriptPathResolveRequest>,
    ) -> Result<TranscriptPathResolveResponse, ReviewError> {
        let repository = folder.repository.as_ref().ok_or(ReviewError::Unavailable)?;
        let version_count =
            if let Some(TranscriptPathResolveRequest::Artifact {
                artifact_id, path, ..
            }) = &request
            {
                if repository.is_project() {
                    return Err(ReviewError::Unavailable);
                }
                let artifact_id = *artifact_id;
                let path = path.clone();
                let mount = repository.repo_mount_id;
                let count = self
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        workspace_version_count(reader, artifact_id, mount, path.as_str())
                            .map_err(ReviewError::from)
                    })
                    .await?;
                Some(count.ok_or(ReviewError::Unavailable)?)
            } else {
                None
            };
        let directory = folder
            .working_folder
            .clone()
            .ok_or(ReviewError::Unavailable)?;
        let (checkout, paths) = resolve_paths(
            &self.git,
            session_id,
            folder.place.as_ref(),
            repository,
            directory,
            request,
        )
        .await
        .map_err(DiffError::Read)?
        .ok_or(ReviewError::Unavailable)?;
        if self.folder(session_id).await? != *folder {
            return Err(ReviewError::Unavailable);
        }
        Ok(TranscriptPathResolveResponse {
            checkout,
            paths,
            version_count,
        })
    }

    /// Refuse a detached, moved or replaced comparison owner.
    pub(super) async fn require_checkout(
        &self,
        session_id: SessionId,
        expected: &ProjectOwner,
    ) -> Result<(), ReviewError> {
        if self.project(session_id, Some(&expected.checkout)).await?.1 != *expected {
            return Err(ReviewError::Unavailable);
        }
        Ok(())
    }

    async fn project(
        &self,
        session_id: SessionId,
        checkout: Option<&ReviewCheckout>,
    ) -> Result<(Project<'_>, ProjectOwner), ReviewError> {
        let folder = self.folder(session_id).await?;
        self.project_from(session_id, folder, checkout).await
    }

    /// Admit the session snapshot that selected this comparison or generation request.
    /// Refuse an intervening folder change or a mismatched repository registration.
    pub(super) async fn project_from(
        &self,
        session_id: SessionId,
        folder: SessionWorkingFolder,
        checkout: Option<&ReviewCheckout>,
    ) -> Result<(Project<'_>, ProjectOwner), ReviewError> {
        let origin = self.resolve(session_id, &folder, None).await?.checkout;
        if checkout.is_some_and(|expected| *expected != origin) {
            return Err(ReviewError::Unavailable);
        }
        let registration = project_registration(&self.git, &self.reads, &folder)
            .await
            .map_err(DiffError::Read)?
            .ok_or(ReviewError::Unavailable)?;
        Ok((
            self.project_in(session_id, folder)?,
            ProjectOwner {
                checkout: origin,
                registration,
            },
        ))
    }

    fn project_in(
        &self,
        session_id: SessionId,
        folder: SessionWorkingFolder,
    ) -> Result<Project<'_>, ReviewError> {
        let repository = folder
            .repository
            .filter(|repo| repo.is_project())
            .ok_or(ReviewError::Unavailable)?;
        Ok(Project {
            git: &self.git,
            root: repository.checkout().to_owned(),
            place: folder.place,
            capture: (repository.vcs_type == VcsType::None).then_some((
                self.data_folder.as_path(),
                PlainCapture {
                    session_id,
                    lineage_id: repository.lineage_id,
                },
            )),
        })
    }

    async fn summary(
        &self,
        request: &GitDiffSummaryRequest,
        selected: &tokio::sync::OnceCell<ProjectOwner>,
    ) -> Result<GitDiffSummaryResponse, ReviewError> {
        let session_id = request.session_id;
        let (project, origin) = self.project(session_id, None).await?;
        if selected.get_or_init(|| async { origin.clone() }).await != &origin {
            return Err(ReviewError::Unavailable);
        }
        let mut summary = read_summary(
            &self.git,
            project.place.as_ref(),
            &project.root,
            project.capture,
            request.include_paths,
        )
        .await?;
        self.require_checkout(session_id, &origin).await?;
        summary.checkout = request.include_paths.then_some(origin.checkout);
        Ok(summary)
    }

    async fn comparison(
        &self,
        request: &GitDiffReadRequest,
        selected: &tokio::sync::OnceCell<CanonicalBytes>,
    ) -> Result<GitDiffReadResponse, ReviewError> {
        let (session_id, checkout) = match *request {
            GitDiffReadRequest::Changes {
                session_id,
                ref checkout,
            } => (session_id, checkout.as_ref()),
            GitDiffReadRequest::Branch { session_id, .. }
            | GitDiffReadRequest::ChangeRequest { session_id, .. } => (session_id, None),
            GitDiffReadRequest::WorkflowRun {
                session_id,
                workflow_run_id,
                from,
                to,
            } => {
                return self
                    .workflow(session_id, workflow_run_id, from, to, selected)
                    .await;
            }
        };
        let (project, origin) = self.project(session_id, checkout).await?;
        let gaps = self
            .gap_authority(session_id, GapOrigin::Project(&origin))
            .await?;
        gaps.require_selection(selected).await?;
        let root = project.root.as_path();
        let place = project.place.as_ref();
        let Comparison {
            head,
            head_commit_id,
            post_image,
            request_url,
            request_base_commit_id,
            base,
            base_commit_id,
            commits,
            patches,
        } = match request {
            GitDiffReadRequest::Changes { .. } => {
                let mut changes = read_changes(&self.git, place, root, project.capture).await?;
                offer_paths(&self.git, place, root, &mut changes.files).await?;
                Comparison {
                    head: "Working folder".to_owned(),
                    head_commit_id: None,
                    post_image: None,
                    request_url: None,
                    request_base_commit_id: None,
                    base: changes.base,
                    base_commit_id: changes.base_commit_id,
                    commits: None,
                    patches: changes.files,
                }
            }
            GitDiffReadRequest::Branch {
                base,
                commit_id,
                range,
                ..
            } if project.capture.is_none() => {
                let base = if let Some(base) = base {
                    Some(base.as_str().to_owned())
                } else {
                    self.reads
                        .read(ReadLength::Short, move |reader| {
                            reader
                                .prepare_cached(
                                    "SELECT context.base_branch FROM branch_contexts context
                            JOIN workspaces workspace ON workspace.id=context.workspace_id
                            WHERE workspace.session_id=? AND workspace.workflow_run_id IS NULL
                            ORDER BY context.updated_at DESC, context.id DESC LIMIT 1",
                                )?
                                .query_row([session_id.text().as_str()], |row| {
                                    row.get::<_, Option<String>>(0)
                                })
                                .optional()
                                .map(Option::flatten)
                                .map_err(ReviewError::from)
                        })
                        .await?
                };
                let pair = local_branches(&self.git, place, root, base).await?;
                self.branch(root, place, pair, commit_id.as_ref(), range.as_ref())
                    .await?
            }
            GitDiffReadRequest::ChangeRequest {
                change_request_number,
                commit_id,
                range,
                ..
            } if project.capture.is_none() => {
                let host = GitHosting::open(&self.git, place, root, &self.reads).await?;
                let pair = host.comparison(*change_request_number).await?;
                self.branch(root, place, pair, commit_id.as_ref(), range.as_ref())
                    .await?
            }
            GitDiffReadRequest::WorkflowRun { .. }
            | GitDiffReadRequest::Branch { .. }
            | GitDiffReadRequest::ChangeRequest { .. } => return Err(ReviewError::Unavailable),
        };
        let comparison_tag = gaps.comparison_tag(
            request,
            &base_commit_id,
            post_image.as_ref(),
            request_url.as_ref(),
        )?;
        let attributed = self
            .reads
            .read(ReadLength::Long, move |reader| {
                let mut newest = reader.prepare_cached(
                    "SELECT checkpoint.turn_number
                   FROM checkpoint_versions v
                   JOIN session_checkpoints checkpoint ON checkpoint.checkpoint_id=v.checkpoint_id
                  WHERE checkpoint.session_id=?1 AND v.path=?2
                    AND v.move_origin IS NULL
                    AND checkpoint.run_id<>checkpoint.checkpoint_id
                  ORDER BY v.recorded_at DESC,checkpoint.message_sequence DESC LIMIT 1",
                )?;
                let mut files = Vec::with_capacity(patches.len());
                for file in patches {
                    // The checkpoint key uses the separators of the checkout's own system.
                    let path =
                        checkout_path(project.place.as_ref(), &project.root, Path::new(&file.path));
                    let turn = if let Some(path) = path {
                        newest
                            .query_row(params![session_id.text().as_str(), path.as_str()], |row| {
                                unsigned_integer_column(row, 0)
                            })
                            .optional()?
                    } else {
                        None
                    };
                    files.push((file, turn.and_then(SafeInt::new)));
                }
                Ok::<_, ReviewError>(files)
            })
            .await?;
        let mut files = Vec::with_capacity(attributed.len());
        for (file, turn) in attributed {
            let side = file.gap_side(post_image.as_ref());
            files.push(
                file.into_file(turn, None, |path, blob| {
                    side.map(|source| gaps.offer(path, blob, source))
                        .transpose()
                })
                .await?,
            );
        }
        self.require_checkout(session_id, &origin).await?;
        Ok(GitDiffReadResponse {
            checkout: Some(origin.checkout),
            comparison_tag: Some(comparison_tag),
            head: label(head)?,
            head_commit_id,
            request_url,
            request_base_commit_id,
            base: label(base)?,
            base_commit_id: Some(base_commit_id),
            files,
            commits,
        })
    }

    async fn branch(
        &self,
        root: &Path,
        place: Option<&Place>,
        pair: BranchPair,
        selected: Option<&GitObjectId>,
        range: Option<&GitDiffRange>,
    ) -> Result<Comparison, ReviewError> {
        let comparison = read_branch(&self.git, place, root, &pair, selected, range).await?;
        let commits = self
            .reads
            .read(ReadLength::Long, move |reader| {
                history(reader, comparison.history)
            })
            .await?;
        Ok(Comparison {
            head: pair.head.name,
            head_commit_id: Some(pair.head.commit),
            post_image: Some(comparison.post_image),
            request_base_commit_id: pair.request_url.as_ref().map(|_| pair.base.commit),
            request_url: pair.request_url,
            base: pair.base.name,
            base_commit_id: comparison.base_commit_id,
            commits: Some(commits),
            patches: comparison.files,
        })
    }

    async fn workflow_source(
        &self,
        session_id: SessionId,
        run: WorkflowRunId,
    ) -> Result<(WorkflowDefinitionId, RunCheckout), ReviewError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let definition = reader
                    .prepare_cached(
                        "SELECT version.definition_id
                   FROM workflow_runs run
                   JOIN workflow_versions version ON version.id=run.workflow_version_id
                  WHERE run.id=? AND run.session_id=?",
                    )?
                    .query_row(
                        params![run.text().as_str(), session_id.text().as_str()],
                        |row| text_column(row, 0, |text| WorkflowDefinitionId::new(&text)),
                    )
                    .optional()?
                    .ok_or(ReviewError::Unavailable)?;
                let checkout = read_run_checkout(reader, RunContextKey::from(run))?
                    .ok_or(ReviewError::Unavailable)?;
                Ok::<_, ReviewError>((definition, checkout))
            })
            .await
    }

    async fn workflow(
        &self,
        session_id: SessionId,
        run: WorkflowRunId,
        from: WorkflowRunSnapshotPoint,
        to: WorkflowRunSnapshotPoint,
        selected: &tokio::sync::OnceCell<CanonicalBytes>,
    ) -> Result<GitDiffReadResponse, ReviewError> {
        let (definition, checkout) = self.workflow_source(session_id, run).await?;
        let gaps = self
            .gap_authority(session_id, GapOrigin::Workflow(&definition, &checkout))
            .await?;
        gaps.require_selection(selected).await?;
        let owner = workflow_run_folder(&self.data_folder, &definition, &run);
        let compared = self
            .snapshots
            .read_workflow_diff(checkout.place.as_ref(), &owner, run, from, to)
            .await?;
        let mut steps = self
            .reads
            .read(ReadLength::Long, move |reader| {
                read_step_files(reader, run, Some(&compared.from), Some(&compared.through))
                    .map_err(ReviewError::from)
            })
            .await?;
        let mut files = Vec::with_capacity(compared.patches.len());
        for file in compared.patches {
            let path = sidekicks_workspace::trust_envelope::checkout_path(
                checkout.place.as_ref(),
                &checkout.source.checkout_root,
                Path::new(&file.path),
            );
            let step = path.and_then(|path| steps.remove(path.as_os_str()));
            files.push(
                file.into_file(None, step, |path, blob| {
                    gaps.offer(
                        path,
                        blob,
                        ProjectFileSide::WorkflowRun {
                            workflow_run_id: run,
                            point: to,
                            commit_id: compared.head.clone(),
                        },
                    )
                    .map(Some)
                })
                .await?,
            );
        }
        if self.workflow_source(session_id, run).await? != (definition, checkout) {
            return Err(ReviewError::Unavailable);
        }
        Ok(GitDiffReadResponse {
            checkout: None,
            comparison_tag: None,
            head: point_name(to),
            head_commit_id: None,
            request_url: None,
            request_base_commit_id: None,
            base: point_name(from),
            base_commit_id: None,
            files,
            commits: None,
        })
    }
}

fn label(text: String) -> Result<NonEmptyText, ReviewError> {
    NonEmptyText::new(text).ok_or(ReviewError::Unavailable)
}

fn point_name(point: WorkflowRunSnapshotPoint) -> NonEmptyText {
    NonEmptyText::new(match point {
        WorkflowRunSnapshotPoint::Start { .. } => "Start".to_owned(),
        WorkflowRunSnapshotPoint::Pause { pause_number, .. } => {
            format!("Pause {}", pause_number.0.get())
        }
        WorkflowRunSnapshotPoint::End { .. } => "End".to_owned(),
    })
    .expect("each point has a name")
}

fn history(
    reader: &Connection,
    rows: Vec<(DiffCommit, Option<RunId>)>,
) -> Result<Vec<DiffCommit>, ReviewError> {
    let mut names = HashMap::new();
    let mut session = reader.prepare_cached("SELECT session_id FROM runs WHERE run_id=?")?;
    let agents = RunAgentReader::new(reader);
    let mut commits = Vec::with_capacity(rows.len());
    for (mut commit, run) in rows {
        if let Some(run) = run {
            if let std::collections::hash_map::Entry::Vacant(entry) = names.entry(run) {
                let owner = session
                    .query_row([run.text().as_str()], |row| {
                        text_column(row, 0, |text| SessionId::new(&text))
                    })
                    .optional()?;
                let agent = if let Some(owner) = owner {
                    match agents.read_agent_binding(&owner, &run) {
                        Ok(agent) => Some(DiffCommitAgent {
                            agent_id: agent.agent_id,
                            name: label(agent.name.as_str().to_owned())?,
                        }),
                        Err(
                            RunAgentReadError::NoRunAgent { .. }
                            | RunAgentReadError::NoAgentBinding { .. },
                        ) => None,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    None
                };
                entry.insert(agent);
            }
            commit.agent = names.get(&run).cloned().flatten();
        }
        commits.push(commit);
    }
    Ok(commits)
}
