//! The clone service: where a clone goes, its start under the client's key, its card, the answer
//! to git's question, its cancel and the large-files pull, and at the service's start the clones a
//! stop cut short, recorded interrupted at once and their folders removed after.
//!
//! - Starts run one at a time under the start lock, which is always taken before the project
//!   writer's own, so two clones never take one destination; the start's removals hold it too.
//! - A repeated start answers its original project. The service refuses a withdrawn key or a
//!   different request under an existing key before doing any work.
//! - A start whose address names an attached project's repository, or that runs again a clone
//!   still running, clones nothing and answers that project, its key recorded for it.

use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{StreamExt as _, stream};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::project::{PROJECT_NAME_MAX_LEN, ProjectId, ProjectName};
use sidekicks_contracts::repo::clone::{
    AskpassAnswer, CloneLine, CloneQuestionId, ProjectCloneCancelRequest,
    ProjectCloneFolderReadRequest, ProjectCloneFolderReadResponse, ProjectCloneFolderSource,
    ProjectCloneRefusedDetails, ProjectCloneStartRequest, ProjectCloneStartResponse,
    ProjectCloneStatus,
};
use sidekicks_contracts::repo::mount::VcsType;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::latest_value::LatestValueOutlet;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::missing_entry::is_missing_entry;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::processor_bound::processor_count;
use sidekicks_std::text_cut::cut_to_code_points;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::{DatabaseWriter, WriteError};
use tracing::warn;

use crate::clone::askpass::broker::{AskpassBroker, AskpassBrokerError};
use crate::clone::card::{CloneCards, status_of_outcome};
use crate::clone::destination::{
    DestinationState, StagedClone, StagedFolder, StoredAddress, repository_label,
    repository_name_of,
};
use crate::clone::large_files::{LargeFilesReadError, is_large_files_installed, keeps_large_files};
use crate::clone::requests::{
    CloneRequestFields, KeyRecord, cancel_key_statement, read_key_record,
};
use crate::clone::run::{CloneJob, CloneRuns, CloneRunsDeps, CutShortFolder};
use crate::clone::storage::Storage;
use crate::folder::canonical_path::folder_key;
use crate::git::process::{
    CONFIG_UNSET_EXIT_CODE, GitCall, GitError, GitRunner, background_read, strip_line_end,
};
use crate::machine_settings::MachineSettingsReader;
use crate::project::records::{ProjectReadError, ProjectRecords};
use crate::project::service::clone_record::{CloneTarget, CloningProject};
use crate::project::service::{ProjectService, ProjectServiceError};
use crate::repo::errors::RepoRefusal;
use crate::repo::root_resolver::{refusal_of_filesystem_failure, require_unicode_path};
use crate::wsl;

// Git's own line for an address it can name no folder from, which the refusal carries.
const NO_DIRECTORY_NAME_LINE: &str = "fatal: No directory name could be guessed.";

/// Hears that a clone attached, to finish the sessions made while it ran.
pub trait CloneAttachedListener: Send + Sync {
    /// Finishes the sessions that waited on the project's clone. Fails with why they could not be
    /// finished, which the clone's card shows; the attached clone stays either way.
    fn clone_attached(
        &self,
        project_id: ProjectId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>>;
}

/// What the clone service reads, writes and runs.
pub struct CloneServiceDeps {
    /// The project writer that keeps the clone's record and attaches the finished clone.
    pub projects: Arc<ProjectService>,
    /// The project reads, shared with the project writer.
    pub records: Arc<ProjectRecords>,
    /// The read pool the start's key records are read through.
    pub reads: Arc<DatabaseReadPool>,
    /// The writer a start answered with no create records its key through.
    pub writer: Arc<DatabaseWriter>,
    /// Carries git's questions to the card and the answers back; the service closes it at its
    /// stop.
    pub askpass: AskpassBroker,
    /// The machine's settings, which name the folder set for clones.
    pub settings: Arc<dyn MachineSettingsReader>,
    /// The home folder of the account the service runs as, the last place a clone goes.
    pub home_folder: PathBuf,
    /// The daemon's git.
    pub git: GitRunner,
    /// The sessions that waited on a clone, told once it attaches.
    pub clone_attached: Arc<PortRegistration<Arc<dyn CloneAttachedListener>>>,
}

/// Why a clone call failed or the service could not start.
#[derive(Debug, thiserror::Error)]
pub enum CloneServiceError {
    /// The call was refused; nothing was written.
    #[error(transparent)]
    Refused(#[from] RepoRefusal),
    /// The project writer refused or failed.
    #[error(transparent)]
    Project(#[from] ProjectServiceError),
    /// The project rows or the start's key record could not be read.
    #[error(transparent)]
    Read(#[from] ProjectReadError),
    /// The machine's settings file could not be read.
    #[error("the machine's settings could not be read")]
    MachineSettings(#[source] Box<dyn Error + Send + Sync>),
    /// Git could not answer whether Git LFS is installed.
    #[error("git could not tell whether Git LFS is installed")]
    Git(#[from] GitError),
    /// A cloned project's repositories could not be read for their large files.
    #[error("a cloned project's large-file settings could not be read")]
    LargeFiles(#[from] LargeFilesReadError),
    /// A folder the clone goes to, or the address's repository, could not be read.
    #[error("the clone's folder or address could not be read")]
    Folder(#[from] io::Error),
    /// A folder or a name does not read as wire text.
    #[error("a clone folder or name is not text the reply can carry")]
    Text(#[from] TextError),
    /// A clone start or withdrawal could not be recorded.
    #[error("the clone start's key record could not be written")]
    Write(#[from] WriteError),
}

/// Clones repositories into projects and keeps each clone's card.
pub struct CloneService {
    projects: Arc<ProjectService>,
    records: Arc<ProjectRecords>,
    reads: Arc<DatabaseReadPool>,
    writer: Arc<DatabaseWriter>,
    settings: Arc<dyn MachineSettingsReader>,
    home_folder: PathBuf,
    git: GitRunner,
    cards: Arc<CloneCards>,
    runs: Arc<CloneRuns>,
    // Each project whose folder a stop left is held until that folder is removed.
    removals: Arc<KeyedLock<ProjectId>>,
    starts: Arc<KeyedLock<()>>,
}

impl CloneService {
    /// Starts the service: each clone recorded running was cut short by the last stop, so all of
    /// them are recorded interrupted in one write, and the folders the daemon named for their git
    /// are removed on a task of the service's own, while their paths still hold what it made, each
    /// under the start lock and its project held until its folder is gone, so a rerun waits for
    /// it; a folder that cannot be removed records its clone failed with the reason. Fails when
    /// the cut-short clones cannot be read or their ends cannot be recorded; the broker is then
    /// dropped, which stops it.
    pub async fn start(deps: CloneServiceDeps) -> Result<Arc<Self>, CloneServiceError> {
        let cards = Arc::new(CloneCards::default());
        let runs = Arc::new(CloneRuns::new(CloneRunsDeps {
            projects: Arc::clone(&deps.projects),
            cards: Arc::clone(&cards),
            git: deps.git.clone(),
            askpass: deps.askpass,
            clone_attached: deps.clone_attached,
        }));
        let cut_short = deps.records.read_cut_short_clones().await?;
        let running: Vec<ProjectId> = cut_short
            .iter()
            .filter(|clone| clone.is_running)
            .map(|clone| clone.project_id)
            .collect();
        if !running.is_empty() {
            deps.projects.record_clones_interrupted(&running).await?;
        }
        let folders: Vec<CutShortFolder> = cut_short
            .into_iter()
            .filter_map(|clone| {
                let (path, identity) = clone.staged?;
                Some(CutShortFolder {
                    place: clone.place,
                    project_id: clone.project_id,
                    staged: match identity {
                        Some(identity) => StagedFolder::Made(StagedClone { path, identity }),
                        None => StagedFolder::Named(path),
                    },
                    destination: clone.folder_path,
                })
            })
            .collect();
        let removals = Arc::new(KeyedLock::new());
        let starts = Arc::new(KeyedLock::new());
        if !folders.is_empty() {
            runs.remove_cut_short_folders(folders, Arc::clone(&removals), Arc::clone(&starts))
                .await;
        }
        Ok(Arc::new(Self {
            projects: deps.projects,
            records: deps.records,
            reads: deps.reads,
            writer: deps.writer,
            settings: deps.settings,
            home_folder: deps.home_folder,
            git: deps.git,
            cards,
            runs,
            removals,
            starts,
        }))
    }

    /// Preview the clone's parent and destination. Fails as a start would if the parent cannot
    /// be resolved or the project being retried no longer exists.
    pub async fn read_clone_folder(
        &self,
        request: &ProjectCloneFolderReadRequest,
    ) -> Result<ProjectCloneFolderReadResponse, CloneServiceError> {
        let (folder, place, source, saved) = self
            .clone_parent(request.parent_folder.as_ref(), None, request.project_id)
            .await?;
        let saved = saved.as_deref().map(StoredAddress::new);
        let retry_url = saved
            .as_ref()
            .map(|url| FreeFormText::new(url.as_str().to_owned()))
            .transpose()?;
        let url = request
            .url
            .as_ref()
            .map(|url| StoredAddress::new(url.as_str()))
            .or(saved);
        let mut destination = None;
        let mut repository = None;
        if let Some(url) = &url
            && let Some(name) = repository_name_of(url)
        {
            let path = wsl::join(place.as_ref(), &folder, &name);
            let display = match path.strip_prefix(&self.home_folder) {
                Ok(relative) => Path::new("~").join(relative),
                Err(_) => path,
            };
            destination = Some(FilesystemPath::new(display.to_string_lossy().into_owned())?);
            repository = Some(FreeFormText::new(repository_label(url, &name))?);
        }
        Ok(ProjectCloneFolderReadResponse {
            destination,
            repository,
            retry_url,
            folder: FilesystemPath::new(folder.to_string_lossy().into_owned())?,
            place: wsl::distribution_place(place.as_ref()).cloned(),
            source,
        })
    }

    /// Starts a clone of `request.url` and answers its project at once: a new one marked
    /// `cloning`, or `request.projectId` run again after a failed or canceled clone. Refuses
    /// `project.clone.idempotencyConflict` for a key on record whose start asked otherwise,
    /// `repoMount.distributionNotFound` for a WSL place, the request's or the folder set for
    /// clones, `repoMount.rootResolutionFailed` for a parent folder that names no complete
    /// location (`notAbsolute`), whose path is not Unicode, or that cannot be read,
    /// `project.clone.refused` when the address leaves no folder name or the destination is
    /// taken or the key was canceled, and `project.notFound` for a project no longer cloning. None
    /// of these refusals changes the project.
    pub async fn start_clone(
        &self,
        request: ProjectCloneStartRequest,
    ) -> Result<ProjectCloneStartResponse, CloneServiceError> {
        // A rerun waits for the removal of the folder a stop left it, before the start lock, which
        // that removal takes too.
        let _removed = match request.project_id {
            Some(project_id) => Some(self.removals.acquire(project_id).await),
            None => None,
        };
        let _starting = self.starts.acquire(()).await;
        let address = StoredAddress::new(request.url.as_str());
        let fields = CloneRequestFields::of(&request, &address);
        let key = &request.client_idempotency_key;
        let record = read_key_record(&self.reads, key, fields.clone()).await?;
        if self.cards.withdrawals.is_armed(key) {
            return Err(canceled_start());
        }
        match record {
            KeyRecord::Answers(project_id) => return Ok(ProjectCloneStartResponse { project_id }),
            KeyRecord::Conflicts(project_id) => {
                return Err(RepoRefusal::CloneIdempotencyConflict { project_id }.into());
            }
            KeyRecord::Canceled => return Err(canceled_start()),
            KeyRecord::New => {}
        }
        let (parent_folder, place, _, _) = self
            .clone_parent(
                request.parent_folder.as_ref(),
                request.place.as_ref(),
                request.project_id,
            )
            .await?;
        if wsl::distribution_place(place.as_ref()).is_none() {
            refuse_parent_folder_not_unicode(&parent_folder).await?;
        }
        if let Some(project_id) = self
            .find_attached_project_of(address.as_str(), place.as_ref())
            .await?
        {
            return self.answer_with_key(&fields, key, project_id).await;
        }
        let Some(name) = repository_name_of(&address) else {
            let line =
                CloneLine::new(NO_DIRECTORY_NAME_LINE.to_owned()).expect("git's line has words");
            return Err(RepoRefusal::CloneRefused {
                details: ProjectCloneRefusedDetails::NoDirectoryName { line },
            }
            .into());
        };
        if let Some(project_id) = request.project_id
            && self.cards.is_running(project_id)
        {
            return self.answer_with_key(&fields, key, project_id).await;
        }
        let destination = wsl::join(place.as_ref(), &parent_folder, &name);
        let destination_key = folder_key(&self.git, place.as_ref(), &destination).await?;
        if self.cards.is_filled_by_running_clone(&destination_key)
            || Storage::new(&self.git, place.as_ref())
                .state(&destination)
                .await?
                == DestinationState::Taken
        {
            return Err(RepoRefusal::CloneRefused {
                details: ProjectCloneRefusedDetails::DestinationNotEmpty {},
            }
            .into());
        }
        if self.cards.withdrawals.is_armed(key) {
            return Err(canceled_start());
        }
        let project_id = match request.project_id {
            None => {
                let project = CloningProject {
                    clone_url: address.clone(),
                    folder_path: destination.clone(),
                    name: ProjectName::new(
                        cut_to_code_points(&name, PROJECT_NAME_MAX_LEN).to_owned(),
                    )?,
                    place: place.clone(),
                };
                self.projects
                    .create_cloning_project(project, |project_id| {
                        fields.record_statement(key, *project_id)
                    })
                    .await?
            }
            Some(project_id) => {
                let target = CloneTarget {
                    clone_url: address.clone(),
                    folder_path: destination.clone(),
                };
                self.projects
                    .retarget_clone(project_id, target, fields.record_statement(key, project_id))
                    .await?;
                project_id
            }
        };
        self.runs.start_clone(CloneJob {
            place,
            project_id,
            key: request.client_idempotency_key,
            url: request.url.into_string(),
            address,
            destination,
            destination_key,
        });
        Ok(ProjectCloneStartResponse { project_id })
    }

    /// Opens the project's clone card for `outlet`: its status now, and every update after, at
    /// most four a second; answers the detach that lets the reader go. Refuses `project.notFound`
    /// with nothing opened when no such project exists; fails when its record or its large-file
    /// settings cannot be read.
    pub async fn follow_card(
        &self,
        project_id: ProjectId,
        outlet: LatestValueOutlet<ProjectCloneStatus>,
    ) -> Result<Box<dyn FnOnce() + Send>, CloneServiceError> {
        let status = self.read_card_status(project_id).await?;
        // The project's record can be visible just before the start publishes its live card.
        // Wait for that start, then either join its card or read the end of an already-finished run.
        let outlet_id = match self.cards.attach(project_id, status, outlet) {
            Ok(outlet_id) => outlet_id,
            Err(outlet) => {
                let _starting = self.starts.acquire(()).await;
                match self.cards.attach(project_id, None, outlet) {
                    Ok(outlet_id) => outlet_id,
                    Err(outlet) => {
                        let status = self.read_card_status(project_id).await?;
                        self.cards
                            .attach(project_id, status, outlet)
                            .map_err(|_outlet| {
                                CloneServiceError::unavailable(
                                    "The clone has no running task".into(),
                                )
                            })?
                    }
                }
            }
        };
        let cards = Arc::clone(&self.cards);
        Ok(Box::new(move || cards.detach(project_id, outlet_id)))
    }

    /// Hands `answer` to the git question `question_id` waits on; a question no longer waiting
    /// takes nothing. Refuses `project.notFound` when no such project exists.
    pub async fn answer(
        &self,
        project_id: ProjectId,
        question_id: CloneQuestionId,
        answer: AskpassAnswer,
    ) -> Result<(), CloneServiceError> {
        if self.cards.answer(project_id, question_id, answer) {
            return Ok(());
        }
        self.require_project(project_id).await
    }

    /// Withdraw one submitted clone, or stop the exact large-file pull shown to the person.
    /// Waits for cleanup, failing if the withdrawal cannot be saved or a pull's project is gone.
    pub async fn cancel(
        &self,
        request: &ProjectCloneCancelRequest,
    ) -> Result<(), CloneServiceError> {
        let ended = match request {
            ProjectCloneCancelRequest::Start {
                client_idempotency_key,
            } => {
                // Mark the key before waiting behind any queued starts. The second look finds a
                // job whose record was being committed before its card existed.
                let _withdrawing = self.cards.withdrawals.arm(client_idempotency_key.clone());
                let running = self.cards.cancel(request);
                let _starting = self.starts.acquire(()).await;
                let ended = running.or_else(|| self.cards.cancel(request));
                self.writer
                    .write(vec![cancel_key_statement(client_idempotency_key)])
                    .await?;
                ended
            }
            ProjectCloneCancelRequest::LargeFiles { project_id, .. } => {
                let running = self.cards.cancel(request);
                if running.is_none() {
                    self.require_project(*project_id).await?;
                }
                running
            }
        };
        if let Some(ended) = ended {
            ended.cancelled().await;
        }
        Ok(())
    }

    /// Starts an attached repository's Git LFS pull. Refuses `project.notFound` without an
    /// attached Git repository. The card reports a missing Git LFS installation.
    pub async fn pull_large_files(&self, project_id: ProjectId) -> Result<(), CloneServiceError> {
        let root = self
            .records
            .read_project_root(project_id)
            .await?
            .filter(|root| root.vcs_type == VcsType::Git)
            .ok_or(RepoRefusal::ProjectNotFound { project_id })?;
        let is_installed = is_large_files_installed(&self.git, root.place.as_ref()).await?;
        if !is_installed {
            self.cards.publish_idle(
                project_id,
                ProjectCloneStatus::LargeFilesMissing { project_id },
            );
            return Ok(());
        }
        self.runs
            .start_large_files_pull(project_id, root.canonical_root, root.place);
        Ok(())
    }

    /// Stops every running git with the stop's grace and waits within `bound` for each run to
    /// record its end and for the start's folder removals, leaving any still running at the bound
    /// to finish on its own, logged; then ends every card and closes the askpass broker. A clone
    /// stopped so is recorded as one a restart cut short. Fails when the broker's listening task
    /// panicked.
    pub async fn close(&self, bound: Duration) -> Result<(), AskpassBrokerError> {
        self.runs.close(bound).await
    }

    async fn clone_parent(
        &self,
        chosen: Option<&FilesystemPath>,
        requested: Option<&WslPlace>,
        project_id: Option<ProjectId>,
    ) -> Result<
        (
            PathBuf,
            Option<Place>,
            ProjectCloneFolderSource,
            Option<String>,
        ),
        CloneServiceError,
    > {
        let previous = match project_id {
            Some(project_id) => Some(
                self.records
                    .read_row(project_id)
                    .await?
                    .ok_or(RepoRefusal::ProjectNotFound { project_id })?,
            ),
            None => None,
        };
        if let Some(folder) = chosen {
            let (path, place) = wsl::locate(self.git.spawner(), folder, requested).await?;
            if previous.as_ref().is_some_and(|row| row.place != place) {
                return Err(crate::service::root_mismatch().into());
            }
            return Ok((
                path.as_str().into(),
                place,
                ProjectCloneFolderSource::Chosen,
                None,
            ));
        }
        if let Some(row) = previous
            && let Some(clone) = row.clone
        {
            let parent = row.folder_path.parent().expect("a clone has a parent");
            return Ok((
                parent.to_owned(),
                row.place,
                ProjectCloneFolderSource::Previous,
                Some(clone.url),
            ));
        }
        let settings = self
            .settings
            .read_machine_settings()
            .await
            .map_err(CloneServiceError::MachineSettings)?;
        if let Some(folder) = settings.clone_folder {
            let (path, place) =
                wsl::locate(self.git.spawner(), &folder.path, folder.place.as_ref()).await?;
            return Ok((
                path.as_str().into(),
                place,
                ProjectCloneFolderSource::Setting,
                None,
            ));
        }
        if let Some(root) = self.records.read_attached_roots().await?.into_iter().next()
            && let Some(parent) = root.canonical_root.parent()
        {
            return Ok((
                parent.to_owned(),
                root.place,
                ProjectCloneFolderSource::LastProject,
                None,
            ));
        }
        Ok((
            self.home_folder.clone(),
            wsl::native_place(),
            ProjectCloneFolderSource::Home,
            None,
        ))
    }

    // The status a card opens with when none is open: read from the project's record.
    async fn read_card_status(
        &self,
        project_id: ProjectId,
    ) -> Result<Option<ProjectCloneStatus>, CloneServiceError> {
        let row = self
            .records
            .read_row(project_id)
            .await?
            .ok_or(RepoRefusal::ProjectNotFound { project_id })?;
        // Only a project still cloning holds an outcome.
        if let Some(clone) = row.clone {
            return Ok(status_of_outcome(
                project_id,
                clone.outcome,
                clone.failure.as_deref(),
            ));
        }
        if row.vcs_type != Some(VcsType::Git) {
            return Ok(Some(ProjectCloneStatus::Done { project_id }));
        }
        let place = row.place.as_ref();
        let keeps = match keeps_large_files(&self.git, place, &row.folder_path).await {
            Ok(keeps) => keeps,
            // A project whose folder is gone keeps nothing the card could fetch.
            Err(LargeFilesReadError::File(error)) if is_missing_entry(&error) => false,
            Err(error) => return Err(error.into()),
        };
        if keeps && !is_large_files_installed(&self.git, place).await? {
            return Ok(Some(ProjectCloneStatus::LargeFilesMissing { project_id }));
        }
        Ok(Some(ProjectCloneStatus::Done { project_id }))
    }

    // Answers `project_id` to a start that creates nothing, keeping its key's record for it, so a
    // resend answers it again and another request under the key is refused.
    async fn answer_with_key(
        &self,
        fields: &CloneRequestFields,
        key: &ClientUuid,
        project_id: ProjectId,
    ) -> Result<ProjectCloneStartResponse, CloneServiceError> {
        self.writer
            .write(vec![fields.record_statement(key, project_id)])
            .await?;
        Ok(ProjectCloneStartResponse { project_id })
    }

    // Answers when the project exists; refuses `project.notFound` when it does not.
    async fn require_project(&self, project_id: ProjectId) -> Result<(), CloneServiceError> {
        match self.records.read_row(project_id).await? {
            Some(_) => Ok(()),
            None => Err(RepoRefusal::ProjectNotFound { project_id }.into()),
        }
    }

    // The attached project whose repository `url` names, read from each project's `origin`, at
    // most one git per processor at a time; a project whose origin cannot be read is logged and
    // passed over, so one broken project never stops a clone. Fails only when the address's own
    // repository cannot be read.
    async fn find_attached_project_of(
        &self,
        url: &str,
        place: Option<&Place>,
    ) -> Result<Option<ProjectId>, CloneServiceError> {
        let key = Storage::new(&self.git, place).key(url).await?;
        let roots = self.records.read_attached_roots().await?;
        let repositories = roots
            .into_iter()
            .filter(|root| root.vcs_type == VcsType::Git && root.place.as_ref() == place);
        let mut origins = stream::iter(repositories)
            .map(|root| async move {
                let origin =
                    repository_key(&self.git, root.place.as_ref(), &root.canonical_root).await;
                (root.project_id, origin)
            })
            .buffered(processor_count());
        while let Some((project_id, origin)) = origins.next().await {
            match origin {
                Ok(Some(origin)) if origin == key => return Ok(Some(project_id)),
                Ok(_) => {}
                Err(error) => warn!(
                    project_id = %project_id,
                    error = %super::destination::displayed_text(&describe_error(&error)),
                    "a project was passed over by a clone's start: its origin could not be read"
                ),
            }
        }
        Ok(None)
    }
}

/// Reads the repository key of the checkout's origin. Fails on a Git or resolution
/// error and returns none when the checkout has no origin.
pub async fn repository_key(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
) -> Result<Option<String>, OriginReadError> {
    let call = GitCall::read(background_read(
        root,
        &["config", "--get", "remote.origin.url"],
    ));
    let output = match git.run(place, call).await {
        Ok(output) => output,
        Err(error) if error.exit_code() == Some(CONFIG_UNSET_EXIT_CODE) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let origin = String::from_utf8_lossy(&strip_line_end(output.stdout)).into_owned();
    Ok(Some(Storage::new(git, place).key(&origin).await?))
}

impl CloneServiceError {
    /// The refusal every clone call answers while the service is not running, carrying the text of
    /// its failed start, or none when it was never started.
    pub fn unavailable(message: String) -> Self {
        Self::Refused(RepoRefusal::CloneUnavailable { message })
    }
}

impl From<CloneServiceError> for HandlerError {
    /// A refusal is answered with its code; every other failure is a fault.
    fn from(error: CloneServiceError) -> Self {
        match error {
            CloneServiceError::Refused(refusal) => Self::Refused(refusal.into()),
            CloneServiceError::Project(error) => error.into(),
            other @ (CloneServiceError::Read(_)
            | CloneServiceError::MachineSettings(_)
            | CloneServiceError::Git(_)
            | CloneServiceError::LargeFiles(_)
            | CloneServiceError::Folder(_)
            | CloneServiceError::Text(_)
            | CloneServiceError::Write(_)) => Self::Internal(Box::new(other)),
        }
    }
}

fn canceled_start() -> CloneServiceError {
    RepoRefusal::CloneRefused {
        details: ProjectCloneRefusedDetails::Canceled {},
    }
    .into()
}

/// Why an attached project's origin could not be read.
#[derive(Debug, thiserror::Error)]
pub enum OriginReadError {
    /// Git could not read the origin setting.
    #[error("git could not read the origin")]
    Git(#[from] GitError),
    /// The origin address could not be resolved.
    #[error("the origin's repository could not be read")]
    Key(#[from] io::Error),
}

// Refuses `notUnicode` for a parent folder whose resolved path is not valid Unicode, where it
// exists so far, and the system's reason for one that cannot be read, before anything is made.
async fn refuse_parent_folder_not_unicode(parent_folder: &Path) -> Result<(), RepoRefusal> {
    let resolved = resolve_real_location(parent_folder)
        .await
        .map_err(|error| refusal_of_filesystem_failure(&error))?;
    require_unicode_path(&resolved)?;
    Ok(())
}

#[cfg(test)]
mod tests;
