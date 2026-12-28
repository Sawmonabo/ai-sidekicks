//! Long objectives use Codex's native attachment reference on the same service as the thread.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_platforms::{HeldFolder, PathRules};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::app_server_protocol::{
    FS_CREATE_UNIQUE_DIRECTORY_METHOD, FS_GET_METADATA_METHOD, FS_REMOVE_METHOD,
    FS_WRITE_FILE_METHOD, FsCreateUniqueDirectoryParams, FsGetMetadataParams, FsRemoveParams,
    FsWriteFileParams,
};
use crate::service::process::LaunchFolders;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::{
    CODEX_REQUEST_TIMEOUT, CodexAppServerConnection, CodexRequests, read_codex_object,
    unreadable_reply,
};

// Codex counts Unicode scalar values, including in the reference itself.
/// Maximum character count of the objective or its on-disk reference.
pub(crate) const OBJECTIVE_LIMIT: usize = 4_000;
/// The service-owned parent of native long objectives.
pub(crate) const ATTACHMENTS: &str = "attachments";
/// The only readable file within a goal directory.
pub(crate) const FILE_NAME: &str = "goal-objective.md";
const PREFIX: &str = "Read the Codex goal objective file at ";
const SUFFIX: &str = " before continuing.";

#[derive(Deserialize)]
struct Created {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    is_directory: bool,
    is_symlink: bool,
}

#[derive(Deserialize)]
struct Written {}

/// Only this attempt's own paths can be abandoned.
pub(super) struct GoalFile<'a> {
    service: &'a CodexService,
    account: &'a ProviderAccountId,
    connection: &'a CodexAppServerConnection,
    folders: LaunchFolders,
    payment: CancellationToken,
    parent: String,
    folder: String,
    path: String,
}

/// Expand only the exact native reference in this service's selected home.
/// An objective is untrusted text. Rebuild the path from the UUID and open
/// the file through its held parent so an alias cannot expose another file.
/// Return None for an unreadable objective on the still-verified service.
pub(super) async fn for_edit(
    service: &CodexService,
    account: &ProviderAccountId,
    connection: &CodexAppServerConnection,
    objective: &FreeFormText<{ usize::MAX }>,
) -> Result<Option<FreeFormText<{ usize::MAX }>>, CodexError> {
    if !objective.as_str().starts_with(PREFIX) {
        return Ok(Some(objective.clone()));
    }
    let (rules, home, folders, payment) =
        service.conversation_home_path(account, connection).await?;
    let Some(id) = directory(objective.as_str(), rules, &home) else {
        return Ok(Some(objective.clone()));
    };
    let root = service.home().codex_home.clone();
    let parent = root.join(ATTACHMENTS).join(id);
    let content = read_within_ceiling(&parent, move |parent| {
        let held = HeldFolder::open_stored(&root, parent)?;
        let file = FileSnapshot::read_isolated(&held, &parent.join(FILE_NAME), MAX_MESSAGE_BYTES)?
            .ok_or(std::io::ErrorKind::NotFound)?;
        String::from_utf8(file.bytes).map_err(|error| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.utf8_error())
        })
    })
    .await;
    folders.verify().await.map_err(unreadable_file)?;
    if payment.is_cancelled() {
        return Err(super::controls::goal_refused("Session settings changed"));
    }
    Ok(content.ok().and_then(|text| FreeFormText::new(text).ok()))
}

/// Accept only the exact reference this service would write for the selected home.
pub(crate) fn directory<'a>(objective: &'a str, rules: PathRules, home: &str) -> Option<&'a str> {
    let path = objective.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    let id = path
        .rsplit(rules.separator())
        .nth(1)
        .filter(|id| !id.contains(':') && Uuid::parse_str(id).is_ok())?;
    let parent = rules.join(home, ATTACHMENTS);
    (rules.join(&rules.join(&parent, id), FILE_NAME) == path).then_some(id)
}

fn unreadable_file(cause: impl std::error::Error + Send + Sync + 'static) -> CodexError {
    super::controls::goal_failure("Couldn’t read the Codex goal file", cause)
}

/// Materialize the entire condition before any clear or set. The server claims the UUID
/// directory exclusively without following symlinks, including through its ancestors.
pub(super) async fn prepare<'a>(
    service: &'a CodexService,
    account: &'a ProviderAccountId,
    connection: &'a CodexAppServerConnection,
    text: &str,
) -> Result<(String, Option<GoalFile<'a>>), CodexError> {
    let objective = text.trim();
    if objective.chars().count() <= OBJECTIVE_LIMIT {
        return Ok((objective.to_owned(), None));
    }
    let (rules, home, folders, payment) =
        service.conversation_home_path(account, connection).await?;
    let parent = rules.join(&home, ATTACHMENTS);
    let folder = rules.join(&parent, &mint_uuid_v7().to_string());
    let path = rules.join(&folder, FILE_NAME);
    let reference = reference(&path)?;
    let file = GoalFile {
        service,
        account,
        connection,
        folders,
        payment,
        parent,
        folder,
        path,
    };
    // The server can create missing parents. A missing home must fail first.
    file.verify_directory(&home).await?;
    let created = file
        .request(
            FS_CREATE_UNIQUE_DIRECTORY_METHOD,
            &FsCreateUniqueDirectoryParams {
                path: file.folder.clone(),
                resolve_symlinks_through: None,
                subdirectories: None,
            },
        )
        .await?;
    if !read_codex_object::<Created>(created.get()).is_some_and(|reply| reply.path == file.folder) {
        return Err(unreadable_reply(FS_CREATE_UNIQUE_DIRECTORY_METHOD));
    }
    if let Err(error) = file.write(objective).await {
        file.discard().await;
        return Err(error);
    }
    Ok((reference, Some(file)))
}

/// Build a native objective reference, refusing paths the service cannot store.
pub(crate) fn reference(path: &str) -> Result<String, CodexError> {
    let reference = format!("{PREFIX}{path}{SUFFIX}");
    if reference.chars().count() > OBJECTIVE_LIMIT {
        return Err(super::controls::goal_refused(
            "The Codex goal file path is too long",
        ));
    }
    Ok(reference)
}

impl GoalFile<'_> {
    // A busy writer can wait after the service check. Keep the original payment and
    // directory identities until each operation actually queues on this connection.
    async fn request(
        &self,
        method: &str,
        params: &(impl Serialize + Sync),
    ) -> Result<Box<RawValue>, CodexError> {
        CodexRequests::selected(
            self.connection,
            &[&self.payment],
            Some(&self.folders),
            Instant::now() + CODEX_REQUEST_TIMEOUT,
        )
        .request(method, params)
        .await
    }

    async fn write(&self, objective: &str) -> Result<(), CodexError> {
        let data_base64 = STANDARD.encode(objective.as_bytes());
        self.verify_folder().await?;
        let written = self
            .request(
                FS_WRITE_FILE_METHOD,
                &FsWriteFileParams {
                    path: self.path.clone().into(),
                    data_base64,
                },
            )
            .await?;
        read_codex_object::<Written>(written.get())
            .ok_or_else(|| unreadable_reply(FS_WRITE_FILE_METHOD))?;
        self.service
            .conversation_home_path(self.account, self.connection)
            .await?;
        Ok(())
    }

    /// Best effort only when the provider cannot be using the file. Stop at any substituted
    /// directory or failed operation. Never recursively remove a directory.
    pub(super) async fn discard(self) {
        if let Err(error) = self.remove().await {
            tracing::warn!(%error, "Codex could not remove an unused goal file");
        }
    }

    async fn verify_directory(&self, path: &str) -> Result<(), CodexError> {
        let reply = self
            .request(
                FS_GET_METADATA_METHOD,
                &FsGetMetadataParams {
                    path: path.to_owned().into(),
                },
            )
            .await?;
        if !read_codex_object::<Metadata>(reply.get())
            .is_some_and(|metadata| metadata.is_directory && !metadata.is_symlink)
        {
            return Err(unreadable_reply(FS_GET_METADATA_METHOD));
        }
        Ok(())
    }

    async fn verify_folder(&self) -> Result<(), CodexError> {
        self.verify_directory(&self.parent).await?;
        self.verify_directory(&self.folder).await?;
        self.service
            .conversation_home_path(self.account, self.connection)
            .await?;
        Ok(())
    }

    async fn remove(&self) -> Result<(), CodexError> {
        for path in [&self.path, &self.folder] {
            self.verify_folder().await?;
            self.request(
                FS_REMOVE_METHOD,
                &FsRemoveParams {
                    path: path.clone().into(),
                    force: Some(true),
                    recursive: Some(false),
                },
            )
            .await?;
        }
        Ok(())
    }
}
