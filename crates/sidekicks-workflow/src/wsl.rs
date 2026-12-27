//! Workflow steps keep approvals and durable data in the daemon. Files, temporary folders and
//! execution belong to the server in the distribution where the run is bound.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::machine::settings::EnvironmentRow;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_platforms::{
    Spawner,
    wsl::{self, Operation, WslStream},
};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_store::data_folder::removal::{RemovalRoot, RunFolderIdentity};
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::turn_snapshot::folder_work::CaptureHold;
use sidekicks_workspace::wsl::distribution_place;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

use crate::engine::ports::{
    ApprovedGitWrite, ApprovedProgram, PortError, StepCommand, StepLaunch, StepProcessLauncher,
};
use crate::engine::tick::RunScope;
use crate::kinds::step_context::StepContext;
use crate::kinds::{code, files};
use crate::packages::CodePackages;
use crate::runs::step_action::StepActionApproval;
use crate::secrets::redaction::RunRedaction;

/// Operations on a distribution. Inputs and private values travel in the request body.
#[derive(Serialize, Deserialize)]
pub enum Request {
    /// The process peak in bytes, absent if the process has already ended.
    ProcessPeak(u32),
    /// Resolve the local copy of a run's own folder.
    RunFolder(WorkflowDefinitionId, WorkflowRunId),
    /// Identify the original working folder before the host commits a run deletion.
    SelectFolder(WorkflowDefinitionId, WorkflowRunId),
    /// Remove the deleted run's files on their original disk.
    RemoveFolder(WorkflowDefinitionId, WorkflowRunId),
    /// Check a command's requested working directory.
    CommandFolder,
    /// Stream matched files to the artifact store.
    Read,
    /// Resolve, then replace a file after approval.
    Write,
    /// Read or clear both caches without starting dormant distributions.
    Caches(Option<sidekicks_contracts::daemon::config::PackageCacheClearTarget>),
    /// Remove installation folders no longer pinned on the host.
    Prune(WorkflowDefinitionId, std::collections::HashSet<u64>),
    /// Install this step's locked packages in the distribution.
    Install,
    /// Send one HTTP request with the distribution's network stack.
    Http,
    /// Run an isolated interpreter.
    Quick,
    /// Start a process through the selected provider.
    Launch,
}

impl Operation for Request {
    const SERVICE: &'static str = "workflow";
}

/// File, interpreter and installation operations handled by the workflow engine.
pub async fn serve(
    spawner: &Spawner,
    packages: &CodePackages,
    request: Request,
    mut stream: WslStream,
) -> io::Result<()> {
    match request {
        Request::ProcessPeak(process_id) => {
            let peak = tokio::task::spawn_blocking(move || {
                sidekicks_platforms::read_process_peak_bytes(process_id)
            })
            .await??;
            stream.reply(&peak).await
        }
        Request::RunFolder(definition, run)
        | Request::SelectFolder(definition, run)
        | Request::RemoveFolder(definition, run) => {
            let folders = wsl::guest_folders(spawner)?.clone();
            let root = &packages.data_folder;
            let folder = workflow_run_folder(root.path(), &definition, &run);
            let checked = tokio::task::spawn_blocking(move || {
                folders.verify()?;
                Ok::<_, io::Error>(folders)
            })
            .await??;
            if matches!(request, Request::RunFolder(..)) {
                let selected = root.ensure_run(folder.clone(), checked.clone()).await?;
                tokio::task::spawn_blocking(move || {
                    selected.verify()?;
                    checked.verify()
                })
                .await??;
                stream.reply(&folder).await
            } else if matches!(request, Request::SelectFolder(..)) {
                let root = root.clone();
                let identity = tokio::task::spawn_blocking(move || {
                    let identity = root.select(&folder)?.run_identity()?;
                    checked.verify()?;
                    Ok::<_, io::Error>(identity)
                })
                .await??;
                stream.reply(&identity).await
            } else {
                let original: RunFolderIdentity = stream.read_reply().await?;
                let root = root.clone();
                let (checked, selected) = tokio::task::spawn_blocking(move || {
                    checked.verify()?;
                    Ok::<_, io::Error>((checked, root.select(&folder)?))
                })
                .await??;
                selected
                    .remove_recorded_run(original)
                    .await
                    .map_err(|(_, error)| error)?;
                tokio::task::spawn_blocking(move || checked.verify()).await??;
                stream.reply(&()).await
            }
        }
        Request::CommandFolder => {
            let (folder, directory, level): (PathBuf, String, PermissionLevel) =
                stream.read_reply().await?;
            let folder = resolve_folder(&folder, &directory, level)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&folder).await
        }
        Request::Read => files::read::serve(stream).await,
        Request::Write => files::write::serve(stream).await,
        Request::Caches(clear) => {
            let readings = packages.caches(clear).await.map_err(io::Error::other)?;
            stream.reply(&readings).await
        }
        Request::Prune(definition, keep) => {
            let _hold = packages.folders.acquire(definition).await;
            packages
                .remove_versions(definition, &keep)
                .await
                .map_err(io::Error::other)?;
            stream.reply(&()).await
        }
        Request::Install => code::full::serve(packages, stream).await,
        Request::Http => crate::kinds::developer::http::serve(stream).await,
        Request::Quick => code::quick::serve(stream).await,
        Request::Launch => {
            unreachable!("the daemon handles process launches")
        }
    }
}

/// Opens the step's guest stream, absent for a local run.
pub(crate) async fn open(
    context: &StepContext,
    request: Request,
) -> Result<Option<WslStream>, PortError> {
    match distribution_place(context.place.as_ref()) {
        None => Ok(None),
        Some(place) => Ok(Some(
            wsl::open(context.processes.spawner()?, place, &request).await?,
        )),
    }
}

/// A run's lazy guest folder and the original host root that admits its creation.
pub(crate) struct GuestRunFolder {
    root: RemovalRoot,
    definition: WorkflowDefinitionId,
    owner: WorkflowRunId,
    folder: tokio::sync::OnceCell<PathBuf>,
}

impl GuestRunFolder {
    /// A child working in a private folder uses its original owner's guest path.
    pub(crate) fn new(
        root: RemovalRoot,
        definition: WorkflowDefinitionId,
        owner: WorkflowRunId,
    ) -> Arc<Self> {
        Arc::new(Self {
            root,
            definition,
            owner,
            folder: tokio::sync::OnceCell::new(),
        })
    }
}

/// Returns the native working path, resolving a distribution folder once for the whole run.
pub(crate) async fn working_folder(
    scope: &RunScope,
    processes: &dyn StepProcessLauncher,
) -> Result<PathBuf, PortError> {
    if let Some(cell) = &scope.guest_folder
        && distribution_place(scope.place.as_ref()).is_some()
    {
        let path = cell
            .folder
            .get_or_try_init(|| {
                ensure_run_folder(
                    &cell.root,
                    cell.definition,
                    cell.owner,
                    scope.place.as_ref(),
                    processes,
                    &scope.cancel,
                )
            })
            .await?;
        return Ok(path.clone());
    }
    Ok(scope.working_folder.clone())
}

/// Admit the run before creating its storage for work or step scratch. In a
/// distribution the host keeps the receipt until the guest finishes the disk work.
/// Fails on cancellation, deletion or an unavailable storage folder.
pub(crate) async fn ensure_run_folder(
    root: &RemovalRoot,
    definition: WorkflowDefinitionId,
    run: WorkflowRunId,
    place: Option<&Place>,
    processes: &dyn StepProcessLauncher,
    cancel: &CancellationToken,
) -> Result<PathBuf, PortError> {
    let owner = workflow_run_folder(Path::new(""), &definition, &run);
    let folder = root.path().join(&owner);
    let hold = CaptureHold::owner(root.path(), &folder)?;
    if cancel.is_cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    let Some(place) = distribution_place(place) else {
        root.ensure_run(folder.clone(), hold).await?;
        return Ok(folder);
    };
    let root = root.clone();
    tokio::task::spawn_blocking(move || root.verify()).await??;
    if cancel.is_cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    let path = wsl::write_request(
        processes.spawner()?,
        place,
        &owner,
        &Request::RunFolder(definition, run),
        None::<&()>,
        wsl::WritePolicy::AllowBoot,
    )
    .await?;
    drop(hold);
    Ok(path)
}

/// A repository path, preserving an absolute Linux path supplied from Windows.
pub(crate) fn join(context: &StepContext, name: &str) -> PathBuf {
    if distribution_place(context.place.as_ref()).is_some() && name.starts_with('/') {
        PathBuf::from(name)
    } else {
        sidekicks_workspace::wsl::join(context.place.as_ref(), &context.working_folder, name)
    }
}

/// Resolves a command directory according to the filesystem and symlinks of the checkout.
pub(crate) async fn command_folder(
    context: &StepContext,
    directory: &str,
) -> Result<PathBuf, PortError> {
    if let Some(mut stream) = open(context, Request::CommandFolder).await? {
        stream
            .reply(&(&context.working_folder, directory, context.permission_level))
            .await?;
        return Ok(stream.read_reply().await?);
    }
    resolve_folder(&context.working_folder, directory, context.permission_level).await
}

async fn resolve_folder(
    root: &Path,
    directory: &str,
    level: PermissionLevel,
) -> Result<PathBuf, PortError> {
    let folder = resolve_real_path(&root.join(directory)).await?;
    if level == PermissionLevel::Sandboxed && !folder.starts_with(resolve_real_path(root).await?) {
        return Err(
            "The working directory must be inside the run’s folder in Sandboxed mode.".into(),
        );
    }
    Ok(folder)
}

#[derive(Serialize, Deserialize)]
enum Command {
    Shell(String, Vec<String>),
    Git(Vec<String>),
    Program(Vec<String>, PathBuf),
}

#[derive(Serialize, Deserialize)]
struct Launch {
    session_id: SessionId,
    step: WorkflowStepKey,
    requested_by: NonEmptyText,
    provider: Option<ProviderId>,
    level: PermissionLevel,
    rows: Vec<EnvironmentRow>,
    environment: Vec<(String, String)>,
    working_folder: PathBuf,
    command: Command,
    input: Option<usize>,
}

/// Arguments on the private stream use text so OS-specific byte encodings never cross platforms.
pub(crate) fn text_arguments(args: &[OsString]) -> io::Result<Vec<String>> {
    args.iter()
        .map(|value| {
            value
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("A command argument is not valid Unicode."))
        })
        .collect()
}

impl StepLaunch {
    /// Sends private parameters over the authenticated process stream, followed by raw input.
    pub async fn send(&self, stream: &mut WslStream) -> io::Result<()> {
        let command = match &self.command {
            StepCommand::Shell { template, fills } => Command::Shell(
                template.clone(),
                fills
                    .iter()
                    .map(|value| value.expose_secret().to_owned())
                    .collect(),
            ),
            StepCommand::Git(approved) => Command::Git(text_arguments(&approved.arguments)?),
            StepCommand::Program(approved) => Command::Program(
                text_arguments(&approved.argv)?,
                approved.temporary_folder.clone(),
            ),
        };
        let launch = Launch {
            session_id: self.session_id,
            step: self.step.clone(),
            requested_by: self.requested_by.clone(),
            provider: self.provider.clone(),
            level: self.permission_level,
            rows: self.environment_rows.to_vec(),
            environment: self
                .environment
                .iter()
                .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
                .collect(),
            working_folder: self.working_folder.clone(),
            command,
            input: self.input.as_ref().map(Vec::len),
        };
        stream.reply(&launch).await?;
        if let Some(input) = &self.input {
            stream.write_all(input).await?;
        }
        Ok(())
    }

    /// Restores a command in the guest. Its Git runner, child token and shell approval channel
    /// are local. The host keeps the run's redaction, admission ticket and approval decisions.
    pub async fn receive(
        stream: &mut WslStream,
        git: &GitRunner,
        approval: Arc<dyn StepActionApproval>,
        cancel: CancellationToken,
    ) -> io::Result<Self> {
        let launch: Launch = stream.read_reply().await?;
        let input = if let Some(size) = launch.input {
            Some(read_bytes(stream, size).await?)
        } else {
            None
        };
        let command = match launch.command {
            Command::Shell(template, fills) => StepCommand::Shell {
                template,
                fills: fills.into_iter().map(SecretString::from).collect(),
            },
            Command::Git(arguments) => StepCommand::Git(ApprovedGitWrite {
                git: git.clone(),
                arguments: arguments.into_iter().map(OsString::from).collect(),
            }),
            Command::Program(argv, temporary_folder) => StepCommand::Program(ApprovedProgram {
                argv: argv.into_iter().map(OsString::from).collect(),
                temporary_folder,
            }),
        };
        Ok(Self {
            caller: None,
            session_id: launch.session_id,
            step: launch.step,
            requested_by: launch.requested_by,
            approval,
            admission: None,
            provider: launch.provider,
            environment_rows: launch.rows.into(),
            input,
            permission_level: launch.level,
            command,
            environment: launch
                .environment
                .into_iter()
                .map(|(name, value)| (name, SecretString::from(value)))
                .collect(),
            working_folder: launch.working_folder,
            place: None,
            cancel,
            redaction: Arc::new(RunRedaction::new(&[])),
        })
    }
}

/// Reads the exact advertised raw byte count, keeping allocation proportional to actual input.
pub async fn read_bytes(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    size: usize,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(size as u64).read_to_end(&mut bytes).await?;
    if bytes.len() != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(bytes)
}
