//! Only the original authorized route may move an attachment. An offline send owns
//! a private snapshot until its first receipt. The recipient holds temporary uploads
//! until the full ordered set can enter its ordinary session staging path.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_artifact::ingest::service::temporary::{
    ArtifactError, SelectedAttachment, TemporaryName, TemporaryUploads,
};
use sidekicks_artifact::validation::ArtifactPipeline;
use sidekicks_contracts::artifacts::ingest::{
    ARTIFACT_CHUNK_MAX_BYTES, ArtifactIngestWriteRequest, ArtifactIngestWriteResponse,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::peer::files::{PeerFile, PeerFileWrite};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::HeldFolder;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};
use sidekicks_store::data_folder::session_storage_folder;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use tokio_util::sync::CancellationToken;

use super::super::send::{file_path, first_unreadable, require_authorization};
use super::{Delivery, Endpoint, PeerRoute, RemoteGrant, SessionMessageService, SessionSendError};

mod receive;
mod stage;

pub(crate) use receive::Incoming;

const CHUNK: u64 = ARTIFACT_CHUNK_MAX_BYTES as u64;

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> SessionSendError {
    SessionSendError::Internal(Box::new(error))
}

fn staging(error: ArtifactError) -> SessionSendError {
    SessionSendError::Staging(error.into())
}

fn new_key() -> ClientUuid {
    ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a client UUID")
}

fn outbox(data: &Path, owner: SessionId, key: &ClientUuid) -> PathBuf {
    session_storage_folder(data, &owner)
        .join("peer-outbox")
        .join(key.as_str())
}

// Hold one private folder per incoming message or outgoing snapshot so cleanup
// cannot remove a replacement, even during session purge.
struct Folder {
    tree: Option<StoredTree>,
}

impl Folder {
    fn create(data: &Path, path: PathBuf) -> io::Result<Self> {
        let target = RemovalRoot::open(data)?.select(&path)?;
        if target.is_present() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Ok(Self {
            tree: Some(target.recreate()?),
        })
    }

    fn selection(&self) -> &StoredTree {
        self.tree.as_ref().expect("a live upload holds its folder")
    }

    fn keep(mut self) {
        self.tree = None;
    }

    fn erase(mut self) {
        if let Some(tree) = self.tree.take() {
            remove(tree);
        }
    }
}

fn remove(tree: StoredTree) {
    if let Err(error) = tree.remove()
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "could not clear a temporary message attachment"
        );
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if let Some(tree) = self.tree.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || remove(tree));
            } else {
                remove(tree);
            }
        }
    }
}

// Both directions use exactly the ingest writer's admission, ordered chunks and
// checksum. Create the exclusive leaf in the private folder once, before any
// bytes are written. The delivery alone publishes it after verification.
struct Uploads {
    // Close any in-progress upload before scheduling its folder's removal.
    writer: TemporaryUploads,
    folder: Folder,
}

impl Uploads {
    async fn new(data: PathBuf, path: PathBuf) -> Result<Self, SessionSendError> {
        tokio::task::spawn_blocking(move || {
            let folder = Folder::create(&data, path)?;
            let tree = folder.selection();
            let writer = TemporaryUploads::new(tree.path(), tree.held()?)?;
            Ok::<_, io::Error>(Self { folder, writer })
        })
        .await
        .map_err(internal)?
        .map_err(internal)
    }

    async fn start(
        &mut self,
        pipeline: &ArtifactPipeline,
        key: ClientUuid,
        destination: TemporaryName<'_>,
        name: &str,
        size: u64,
    ) -> Result<ArtifactIngestWriteResponse, SessionSendError> {
        let opened = self
            .writer
            .start(pipeline, destination, key, name, size, 0)
            .await
            .map_err(staging)?;
        Ok(ArtifactIngestWriteResponse {
            ingest_id: opened.ingest_id,
            received_bytes: sidekicks_contracts::wire::integer::SafeInt::ZERO,
        })
    }

    async fn append(
        &mut self,
        progress: &mut ArtifactIngestWriteResponse,
        part: ArtifactIngestWriteRequest,
    ) -> Result<(), SessionSendError> {
        if part.ingest_id != progress.ingest_id {
            return Err(SessionSendError::Denied);
        }
        *progress = self.writer.write(part).await.map_err(staging)?;
        Ok(())
    }

    async fn selection(
        &mut self,
        progress: &ArtifactIngestWriteResponse,
    ) -> Result<SelectedAttachment, SessionSendError> {
        let id = progress.ingest_id.as_str();
        let artifact = self.writer.complete(id).await.map_err(staging)?;
        self.writer.file(artifact).ok_or(SessionSendError::Denied)
    }

    async fn finish(
        &mut self,
        progress: &ArtifactIngestWriteResponse,
        cancel: &AppendCancellation,
    ) -> Result<NonEmptyText, SessionSendError> {
        let source = self.selection(progress).await?;
        let verified = verify(&source, cancel).await?;
        let tree = self.folder.selection().clone();
        let selected = source.clone();
        tokio::task::spawn_blocking(move || {
            let path = selected.path();
            let name = path.strip_prefix(tree.path()).map_err(io::Error::other)?;
            tree.held()?.flush_regular_file(
                tree.path(),
                name,
                sidekicks_platforms::open_file_identity(&verified)?,
            )?;
            tree.flush_ancestry()?;
            selected.open()?;
            tree.verify()
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        require_authorization(Some(cancel))?;
        Ok(
            NonEmptyText::new(source.hash().as_str().to_owned())
                .expect("a SHA-256 digest has text"),
        )
    }
}

async fn verify(
    source: &SelectedAttachment,
    cancel: &AppendCancellation,
) -> Result<std::fs::File, SessionSendError> {
    let cancel = cancel.clone();
    let source = source.clone();
    tokio::task::spawn_blocking(move || {
        source
            .hash()
            .verified(source.open()?, source.size(), || cancel.is_canceled())
    })
    .await
    .map_err(internal)?
    .map_err(internal)
}
