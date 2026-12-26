//! Project configuration stays on its owner's disk. A read returns only file evidence
//! and a digest of one entry. An edit sends only the members the person changed.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_platforms::distribution_of;
use sidekicks_provider::account::credential_home::is_managed_profile;
use sidekicks_provider::driver::mcp_server::write::{
    McpConfigSelection, McpServerWriteOutcome, McpServerWriteRefusal, McpWriteFailureWords,
};
use sidekicks_std::file::atomic_write::AtomicWriteError;
use sidekicks_std::file::bounded_read::{FILE_READ_CEILING, read_within_ceiling};
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::keyed_lock::KeyedLock;
use tokio_util::sync::CancellationToken;

use super::project_file::{
    CodexProjectFile, CodexProjectFileEdit, CodexProjectFileError, CodexProjectServerEdit,
};
use crate::service::registry::personal_folder;
use crate::service::supervisor::CodexServiceDependencies;
use crate::session::errors::CodexError;

// A detached blocking write must finish before settlement can inspect its target.
static PROJECTS: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

/// One disk operation. Neither a complete config nor credentials read from it cross the channel.
#[derive(Serialize, Deserialize)]
pub(crate) struct ProjectRequest {
    project: PathBuf,
    personal: PathBuf,
    server: McpServerName,
    change: Option<(String, CodexProjectServerEdit)>,
}

/// Evidence for matching the provider's project layer before committing or acknowledging.
#[derive(Serialize, Deserialize)]
pub(crate) struct ProjectObservation {
    pub(super) folder: PathBuf,
    pub(super) has_file: bool,
    pub(super) version: String,
    pub(super) selection: McpConfigSelection,
    entry: Option<[u8; 32]>,
}

/// Preserve write uncertainty when a guest's answer is lost after the rename.
#[derive(Serialize, Deserialize)]
pub(crate) enum ProjectReply {
    /// The selected file and its binding before an edit.
    Observed(ProjectObservation),
    /// The publication was confirmed, including an unchanged edit.
    Published(String),
    /// The target no longer matches the one observed.
    Changed,
    /// The current file cannot accept this edit.
    Invalid(String),
    /// The proposed edit cannot be expressed as TOML.
    InvalidEntry(String),
    /// A file operation failed before publication.
    Failed(String),
    /// The write may have landed.
    Unknown,
}

impl ProjectRequest {
    /// Compare a provider layer with the project file on the same disk.
    pub(super) async fn observe(
        services: &CodexServiceDependencies,
        binding: &McpServerBindingRef,
    ) -> Result<ProjectObservation, CodexError> {
        let reply = Self::apply(services, binding, None).await?;
        match reply {
            ProjectReply::Observed(observed) => Ok(observed),
            ProjectReply::Changed
            | ProjectReply::Failed(_)
            | ProjectReply::Invalid(_)
            | ProjectReply::InvalidEntry(_)
            | ProjectReply::Published(_)
            | ProjectReply::Unknown => Err(unreadable()),
        }
    }

    /// Publish against the version obtained from this project's strict observation.
    pub(super) async fn publish(
        services: &CodexServiceDependencies,
        binding: &McpServerBindingRef,
        version: String,
        edit: CodexProjectServerEdit,
    ) -> Result<String, McpServerWriteOutcome> {
        let reply = Self::apply(services, binding, Some((version, edit))).await;
        Err(McpServerWriteOutcome::Refused(match reply {
            Ok(ProjectReply::Published(version)) => return Ok(version),
            Ok(ProjectReply::Changed) => McpServerWriteRefusal::ConfigFileChanged,
            Ok(ProjectReply::Invalid(message)) => McpServerWriteRefusal::ConfigFileInvalid {
                words: McpWriteFailureWords::service(&message),
            },
            Ok(ProjectReply::InvalidEntry(message)) => McpServerWriteRefusal::EntryInvalid {
                words: McpWriteFailureWords::service(&message),
            },
            Ok(ProjectReply::Failed(message)) => McpServerWriteRefusal::Provider {
                words: McpWriteFailureWords::service(&message),
            },
            Ok(ProjectReply::Observed(_) | ProjectReply::Unknown) | Err(_) => {
                return Err(super::write::unconfirmed());
            }
        }))
    }

    async fn apply(
        services: &CodexServiceDependencies,
        binding: &McpServerBindingRef,
        change: Option<(String, CodexProjectServerEdit)>,
    ) -> Result<ProjectReply, CodexError> {
        let McpServerBindingRef::Project {
            scope_ref,
            server_name,
            place,
            ..
        } = binding
        else {
            return Err(unreadable());
        };
        let guest = services.guest.as_deref();
        if guest.map(|home| &home.place) != place.as_ref() {
            return Err(unreadable());
        }
        let request = Self {
            project: PathBuf::from(scope_ref.as_str()),
            personal: guest.map_or_else(|| services.personal_home.current(), personal_folder),
            server: server_name.clone(),
            change,
        };
        match guest {
            Some(guest) => request.send(services, guest).await,
            None => Ok(request.on_disk(&services.data_folder, None).await),
        }
    }

    /// Use the selected guest's current login and private storage roots, or the host's
    /// selected personal folder. An operation always reads and edits on the same disk.
    pub(crate) async fn on_disk(self, data: &Path, guest_personal: Option<&Path>) -> ProjectReply {
        if !self.project.is_absolute()
            || !self.personal.is_absolute()
            || distribution_of(&self.project).is_some()
            || guest_personal.is_some_and(|home| home.as_os_str() != self.personal.as_os_str())
        {
            return ProjectReply::Changed;
        }
        let root = match resolve_real_path(&self.project).await {
            Ok(root) => root,
            Err(error) => return ProjectReply::from(CodexProjectFileError::Read(error)),
        };
        if distribution_of(&root).is_some() {
            return ProjectReply::Changed;
        }
        let Ok(hold) =
            tokio::time::timeout(FILE_READ_CEILING, PROJECTS.acquire(root.clone())).await
        else {
            return ProjectReply::Unknown;
        };
        match is_managed_profile(data, &root).await {
            Ok(false) => {}
            Ok(true) => return ProjectReply::from(CodexProjectFileError::PersonalFolder),
            Err(error) => return ProjectReply::from(CodexProjectFileError::Read(error)),
        }
        let cancelled = CancellationToken::new();
        let _cancel = cancelled.clone().drop_guard();
        let observing = self.change.is_none();
        let operation = move |root: &Path| {
            let _hold = hold;
            let file = CodexProjectFile::read(&self.project, root, &self.personal)?;
            self.execute(file, &cancelled)
        };
        if observing {
            return match read_within_ceiling(&root, move |root| Ok(operation(root))).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => ProjectReply::from(error),
                Err(_) => ProjectReply::Unknown,
            };
        }
        match tokio::task::spawn_blocking(move || operation(&root)).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(error)) => ProjectReply::from(error),
            Err(failure) => {
                tracing::warn!(
                    error = &failure as &(dyn std::error::Error + 'static),
                    "the project configuration task ended before replying"
                );
                ProjectReply::Unknown
            }
        }
    }

    fn execute(
        self,
        file: CodexProjectFile,
        cancelled: &CancellationToken,
    ) -> Result<ProjectReply, CodexProjectFileError> {
        let (version, selection) = file.version().map_err(CodexProjectFileError::Read)?;
        let Some((expected, edit)) = self.change else {
            let entry = file.server(self.server.as_str())?;
            return Ok(ProjectReply::Observed(ProjectObservation {
                folder: file.folder(),
                has_file: file.has_file(),
                version,
                selection,
                entry: entry_digest(entry),
            }));
        };
        if version != expected {
            return Ok(ProjectReply::Changed);
        }
        Ok(match file.edit_server(&self.server, edit, cancelled)? {
            CodexProjectFileEdit::Written(new) => ProjectReply::Published(new),
            CodexProjectFileEdit::Unchanged => ProjectReply::Published(version),
            CodexProjectFileEdit::FileChanged => ProjectReply::Changed,
        })
    }
}

impl ProjectObservation {
    /// Compare every member even when Codex listed only an override or a switch.
    pub(super) fn matches(&self, entry: Option<&Value>) -> bool {
        self.entry == entry_digest(entry.cloned())
    }
}

impl From<CodexProjectFileError> for ProjectReply {
    fn from(error: CodexProjectFileError) -> Self {
        use CodexProjectFileError as Failure;
        match &error {
            Failure::NotToml { .. }
            | Failure::ServersNotATable
            | Failure::ServerEntryNotATable
            | Failure::TooLarge => Self::Invalid(error.to_string()),
            Failure::UnwritableValue { .. } => Self::InvalidEntry(error.to_string()),
            Failure::Confirmation(_)
            | Failure::Write(
                AtomicWriteError::FlushFolder { .. } | AtomicWriteError::Interrupted { .. },
            ) => Self::Unknown,
            Failure::Read(failure) | Failure::Folder(failure)
                if failure.kind() == io::ErrorKind::NotFound =>
            {
                Self::Changed
            }
            Failure::Write(AtomicWriteError::Write { failure, .. })
                if failure.original().kind() == io::ErrorKind::NotFound
                    && failure.cleanup_failures().is_empty() =>
            {
                Self::Changed
            }
            Failure::Read(_)
            | Failure::Folder(_)
            | Failure::PersonalFolder
            | Failure::Write(AtomicWriteError::Write { .. }) => Self::Failed(error.to_string()),
        }
    }
}

fn entry_digest(entry: Option<Value>) -> Option<[u8; 32]> {
    entry.map(|entry| *super::entry_revision(entry).as_bytes())
}

fn unreadable() -> CodexError {
    CodexError::Transport {
        detail: "The project configuration could not be verified.".to_owned(),
        cause: None,
    }
}
