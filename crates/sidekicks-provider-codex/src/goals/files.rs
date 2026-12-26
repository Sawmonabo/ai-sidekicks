//! Long objectives use Codex's native attachment reference on the same service as the thread.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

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
const OBJECTIVE_LIMIT: usize = 4_000;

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

/// The only paths this attempt can abandon. Never parse paths from past objectives.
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
    let parent = rules.join(&home, "attachments");
    let folder = rules.join(&parent, &mint_uuid_v7().to_string());
    let path = rules.join(&folder, "goal-objective.md");
    let reference = format!("Read the Codex goal objective file at {path} before continuing.");
    if reference.chars().count() > OBJECTIVE_LIMIT {
        return Err(super::controls::goal_refused(
            "The Codex goal file path is too long",
        ));
    }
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
