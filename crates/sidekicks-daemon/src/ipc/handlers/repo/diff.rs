//! Review reads one comparison at a time. Attribute only paths named by a checkpoint or by a
//! step in the selected interval, and commits that name their own run.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_artifact::read::workspace_version_count;
use sidekicks_contracts::canonical_json::CanonicalBytes;
use sidekicks_contracts::git::local::summary::{GitDiffSummaryRequest, GitDiffSummaryResponse};
use sidekicks_contracts::git::local::{GitDiffFrame, GitDiffReadRequest, WorkflowRunSnapshotPoint};
use sidekicks_contracts::git::methods::GitDiffSummary;
use sidekicks_contracts::git::shared::HostingAddress;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::repo::git_reads::{
    GitDiffRange, GitObjectId, ProjectFileReadRequest, ProjectFileReadResponse, ProjectFileSide,
    ReviewCheckout,
};
use sidekicks_contracts::repo::methods::ProjectFileRead;
use sidekicks_contracts::repo::mount::{RepoMountId, RepoMountState, VcsType, WorkspaceId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::transcript::methods::TranscriptPathResolve;
use sidekicks_contracts::transcript::path::{
    TranscriptPathResolveRequest, TranscriptPathResolveResponse,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::run::agent::RunAgentReadError;
use sidekicks_session::run::checkout::{RunCheckout, read_run_checkout};
use sidekicks_std::retry::read::read_with_one_retry;
use sidekicks_store::credential_store::seed_item::Seed;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::read::DamagedFromSequenceReader;
use sidekicks_workspace::git::diff::DiffError;
use sidekicks_workspace::git::diff::branch::{BranchPair, History, local_branches, read_branch};
use sidekicks_workspace::git::diff::catalog::FileStream;
use sidekicks_workspace::git::diff::document::workflow::WorkflowFolder;
use sidekicks_workspace::git::diff::document::{registration, resolve_paths};
use sidekicks_workspace::git::diff::working::{PlainCapture, read_summary, stream_changes};
use sidekicks_workspace::git::links;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::process::hosting::{GitHosting, HostingError};
use sidekicks_workspace::git::repository::RequestSource;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;
use sidekicks_workspace::git::turn_snapshot::service::TurnSnapshotService;
use sidekicks_workspace::git::turn_snapshot::service::run_refs::RunDiffError;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};

use self::gap::GapOrigin;
use self::pages::{Owner, Selection, Subscriptions};

mod catalog;
pub(crate) use catalog::commit_session;
mod gap;
mod pages;

/// The exact session workspace and registration admitted for a comparison.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProjectOwner {
    checkout: ReviewCheckout,
    registration: Sha256Hex,
    linked: Option<Arc<RequestSource>>,
    source: Arc<CheckoutSource>,
    folder: Arc<SessionWorkingFolder>,
}

/// The recorded branch, newest checkpoint by path, pinned definition, editor workspace and
/// latest workflow step by path. Commit attribution shares the run checkout and agent tree readers.
pub(crate) const GIT_DIFF_STATEMENT_CAPACITY: usize = 5;

const WORKING_FOLDER_FAILURE: &str = "Couldn't load working folder";

/// The shared comparison reader and verifier of notes on returned lines.
pub(crate) struct Review {
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    damage: Arc<DamagedFromSequenceReader>,
    snapshots: Arc<TurnSnapshotService>,
    data_folder: PathBuf,
    gap_key: tokio::sync::OnceCell<Arc<Seed>>,
    subscriptions: Subscriptions,
}

/// A project read on the runner and disk that verified its ownership.
pub(super) struct Project<'a> {
    pub(super) git: &'a GitRunner,
    lineage_id: RepoMountId,
    pub(super) root: PathBuf,
    pub(super) place: Option<Place>,
    capture: Option<(&'a Path, PlainCapture)>,
}

struct Comparison {
    head: String,
    head_commit_id: Option<GitObjectId>,
    request_url: Option<HostingAddress>,
    request_base_commit_id: Option<GitObjectId>,
    base: String,
    base_commit_id: GitObjectId,
    commits: Option<History>,
    patches: FileStream,
}

/// Why a comparison or its project admission failed.
#[derive(Debug, thiserror::Error)]
pub(super) enum ReviewError {
    #[error("Couldn't prepare file context")]
    GapKey(#[source] getrandom::Error),
    #[error(transparent)]
    Folder(#[from] WorkingFolderReadError),
    #[error(transparent)]
    Page(#[from] serde_json::Error),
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
    PageIndex(#[from] std::num::TryFromIntError),
    #[error("The working folder is unavailable")]
    Unavailable,
}

/// Registers Review's comparisons and the session header's working change counts.
pub(crate) fn register_git_diff(
    builder: &mut MethodRegistryBuilder,
    git: GitRunner,
    reads: Arc<DatabaseReadPool>,
    damage: Arc<DamagedFromSequenceReader>,
    snapshots: Arc<TurnSnapshotService>,
    data_folder: PathBuf,
) -> Result<Arc<Review>, RegistrationError> {
    let service = Arc::new(Review {
        git,
        reads,
        damage,
        snapshots,
        data_folder,
        gap_key: tokio::sync::OnceCell::new(),
        subscriptions: Subscriptions::default(),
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
    pages::register(builder, &service)?;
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
    tokio::select! {
        () = context.cancellation.cancelled() => Err(HandlerError::Canceled),
        result = read_comparison_source(message, operation) => result,
    }
}

async fn read_comparison_source<T, F>(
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
    let result = read_with_one_retry(operation, retryable).await;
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
        let url = expected.linked.as_ref().map(|source| &source.url);
        if self
            .comparison_project(session_id, Some(&expected.checkout), url)
            .await?
            .1
            != *expected
        {
            return Err(ReviewError::Unavailable);
        }
        Ok(())
    }

    async fn require_selection_checkout(
        &self,
        session_id: SessionId,
        expected: &ProjectOwner,
    ) -> Result<(), ReviewError> {
        if expected.linked.is_some() {
            return self.require_checkout(session_id, expected).await;
        }
        // The exact session row pins the place as well as every field used to
        // compute the workspace revision. Never send old paths to a new disk.
        if self.folder(session_id).await? != *expected.folder {
            return Err(ReviewError::Unavailable);
        }
        expected
            .source
            .require_selection(&self.git, &self.reads, &expected.folder)
            .await
            .map_err(DiffError::Read)?;
        if self.folder(session_id).await? != *expected.folder {
            return Err(ReviewError::Unavailable);
        }
        Ok(())
    }

    // The session owns Review. Only the immutable Git reads move to an exact
    // attached repository in the same execution environment.
    async fn comparison_project(
        &self,
        session: SessionId,
        checkout: Option<&ReviewCheckout>,
        request: Option<&HostingAddress>,
    ) -> Result<(Project<'_>, ProjectOwner), ReviewError> {
        let (mut project, mut owner) = self.project(session, checkout).await?;
        if let Some(url) = request {
            if project.capture.is_some() {
                return Err(ReviewError::Unavailable);
            }
            if let Some(source) = RequestSource::resolve(
                &self.git,
                &self.reads,
                project.place.as_ref(),
                &project.root,
                url,
            )
            .await
            .map_err(DiffError::Read)?
            {
                project.root.clone_from(&source.root);
                owner.linked = Some(Arc::new(source));
            }
        }
        Ok((project, owner))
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
        let source = CheckoutSource::project(&self.git, &self.reads, &folder)
            .await
            .map_err(DiffError::Read)?
            .ok_or(ReviewError::Unavailable)?;
        let registration = registration(&source, &folder).map_err(DiffError::Read)?;
        Ok((
            self.project_in(session_id, &folder)?,
            ProjectOwner {
                checkout: origin,
                registration,
                linked: None,
                source: Arc::new(source),
                folder: Arc::new(folder),
            },
        ))
    }

    fn project_in(
        &self,
        session_id: SessionId,
        folder: &SessionWorkingFolder,
    ) -> Result<Project<'_>, ReviewError> {
        let repository = folder
            .repository
            .as_ref()
            .filter(|repo| repo.is_project())
            .ok_or(ReviewError::Unavailable)?;
        Ok(Project {
            git: &self.git,
            lineage_id: repository.lineage_id,
            root: repository.checkout().to_owned(),
            place: folder.place.clone(),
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
    ) -> Result<Selection, ReviewError> {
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
        let requested = match request {
            GitDiffReadRequest::ChangeRequest { request_url, .. } => Some(request_url),
            GitDiffReadRequest::Changes { .. }
            | GitDiffReadRequest::Branch { .. }
            | GitDiffReadRequest::WorkflowRun { .. } => None,
        };
        let (mut project, origin) = self
            .comparison_project(session_id, checkout, requested)
            .await?;
        let gaps = self
            .gap_authority(session_id, GapOrigin::Project(&origin))
            .await?;
        gaps.require_selection(selected).await?;
        let root = project.root.as_path();
        let place = project.place.as_ref();
        let Comparison {
            head,
            head_commit_id,
            request_url,
            request_base_commit_id,
            base,
            base_commit_id,
            commits,
            patches,
        } = match request {
            GitDiffReadRequest::Changes { .. } => {
                let changes =
                    stream_changes(&self.git, place, root, project.capture.take()).await?;
                Comparison {
                    head: "Working folder".to_owned(),
                    head_commit_id: None,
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
                request_url,
                commit_id,
                range,
                ..
            } if project.capture.is_none() => {
                let request = links::identify(request_url, *change_request_number)?;
                let session_root = origin
                    .folder
                    .repository
                    .as_ref()
                    .ok_or(ReviewError::Unavailable)?
                    .checkout();
                let host = links::selected_host(
                    &self.git,
                    (place, session_root),
                    &self.reads,
                    self.damage.as_ref(),
                    session_id,
                    &request,
                    false,
                )
                .await?;
                let pair = host
                    .comparison(*change_request_number, origin.linked.as_deref())
                    .await?;
                self.branch(root, place, pair, commit_id.as_ref(), range.as_ref())
                    .await?
            }
            GitDiffReadRequest::WorkflowRun { .. }
            | GitDiffReadRequest::Branch { .. }
            | GitDiffReadRequest::ChangeRequest { .. } => return Err(ReviewError::Unavailable),
        };
        let review_branch = if matches!(request, GitDiffReadRequest::Branch { .. }) {
            match GitHosting::open(&self.git, place, root, &self.reads).await {
                Ok(host) => host
                    .review_branch()
                    .await?
                    .filter(|source| source.name.as_str() == head),
                Err(HostingError::NotAvailable) => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let comparison_tag = gaps.comparison_tag(
            request,
            &base_commit_id,
            commits.as_ref().map(|history| &history.post_image),
            request_url.as_ref(),
            review_branch.as_ref(),
        )?;
        let (catalog, content_digest) = self
            .project_catalog(
                &project,
                session_id,
                &origin.checkout,
                &gaps,
                patches,
                commits,
            )
            .await?;
        self.require_checkout(session_id, &origin).await?;
        Ok(Selection::new(
            session_id,
            Owner::Project(origin.clone()),
            GitDiffFrame {
                checkout: Some(origin.checkout),
                content_digest: Some(content_digest),
                comparison_tag: Some(comparison_tag),
                review_branch,
                head: label(head)?,
                head_commit_id,
                request_url,
                request_base_commit_id,
                base: label(base)?,
                base_commit_id: Some(base_commit_id),
                file_count: catalog.totals.files,
                band_count: catalog.band_count(),
                additions: catalog.totals.additions,
                deletions: catalog.totals.deletions,
                commit_count: catalog.commit_count(),
            },
            catalog,
        ))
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
        Ok(Comparison {
            head: pair.head.name,
            head_commit_id: Some(pair.head.commit),
            request_base_commit_id: pair.request_url.as_ref().map(|_| pair.base.commit),
            request_url: pair.request_url,
            base: pair.base.name,
            base_commit_id: comparison.base_commit_id,
            commits: Some(comparison.history),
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
    ) -> Result<Selection, ReviewError> {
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
        let side = ProjectFileSide::WorkflowRun {
            workflow_run_id: run,
            point: to,
            commit_id: compared.head.clone(),
        };
        let editor = self.workflow_editor(session_id, run, &checkout).await;
        let catalog = self
            .workflow_catalog(run, &checkout, editor, &gaps, side, compared)
            .await?;
        let owner = (definition, checkout);
        if self.workflow_source(session_id, run).await? != owner {
            return Err(ReviewError::Unavailable);
        }
        Ok(Selection::new(
            session_id,
            Owner::Workflow(run, owner),
            GitDiffFrame {
                checkout: None,
                content_digest: None,
                comparison_tag: None,
                review_branch: None,
                head: point_name(to),
                head_commit_id: None,
                request_url: None,
                request_base_commit_id: None,
                base: point_name(from),
                base_commit_id: None,
                file_count: catalog.totals.files,
                band_count: catalog.band_count(),
                additions: catalog.totals.additions,
                deletions: catalog.totals.deletions,
                commit_count: None,
            },
            catalog,
        ))
    }

    // A snapshot can outlive its workspace. Live disk checks must not prevent
    // reading captured files, including when the mount is no longer attached.
    async fn workflow_editor(
        &self,
        session: SessionId,
        run: WorkflowRunId,
        expected: &RunCheckout,
    ) -> Option<ReviewCheckout> {
        let folder = self
            .reads
            .read(ReadLength::Short, move |reader| {
                workflow_folder(reader, session, run).map_err(ReviewError::from)
            })
            .await;
        let folder = match folder {
            Ok(Some(folder))
                if folder.source == expected.source
                    && folder.mount == expected.repo_mount_id
                    && folder.lineage == expected.lineage_id
                    && folder.place == expected.place =>
            {
                folder
            }
            Ok(_) => return None,
            Err(error) => {
                tracing::warn!(%run, %error, "Could not check the workflow's editor workspace");
                return None;
            }
        };
        match folder.checkout(&self.git, session).await {
            Ok(checked) => checked,
            Err(error) => {
                tracing::debug!(%run, %error, "The workflow checkout is unavailable for editing");
                None
            }
        }
    }
}

/// Read the original execution workspace for an editor offer or redemption.
/// A released run keeps its registration even after its session changes folders.
/// Return none for a detached mount or missing owner, and propagate database failures.
pub(crate) fn workflow_folder(
    reader: &Connection,
    session: SessionId,
    run: WorkflowRunId,
) -> rusqlite::Result<Option<WorkflowFolder>> {
    let snapshot = reader.unchecked_transaction()?;
    let workspace = snapshot
        .prepare_cached(
            "SELECT workspace.id, workspace.updated_at
           FROM workflow_runs run
           JOIN run_execution_contexts context
             ON context.run_id=run.id AND context.session_id=run.session_id
           JOIN workspaces workspace
             ON workspace.id=context.workspace_id AND workspace.session_id=run.session_id
           JOIN repo_mounts mount ON mount.id=workspace.repo_mount_id
          WHERE run.id=?1 AND run.session_id=?2 AND mount.state=?3
            AND (workspace.workflow_run_id IS NULL OR workspace.workflow_run_id=run.id)",
        )?
        .query_row(
            params![
                run.text().as_str(),
                session.text().as_str(),
                <&str>::from(RepoMountState::Attached)
            ],
            |row| {
                Ok((
                    text_column(row, 0, |text| WorkspaceId::new(&text))?,
                    text_column(row, 1, WireInstant::try_from)?,
                ))
            },
        )
        .optional()?;
    let Some((workspace_id, updated_at)) = workspace else {
        return Ok(None);
    };
    Ok(
        read_run_checkout(&snapshot, run.into())?.map(|checkout| WorkflowFolder {
            run,
            workspace_id,
            updated_at,
            mount: checkout.repo_mount_id,
            lineage: checkout.lineage_id,
            place: checkout.place,
            source: checkout.source,
        }),
    )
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
