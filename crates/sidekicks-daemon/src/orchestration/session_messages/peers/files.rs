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
    path: PathBuf,
    held: Option<HeldFolder>,
}

impl Folder {
    fn create(data: &Path, path: PathBuf) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let mut current = data.to_path_buf();
        let mut held = HeldFolder::open(data)?;
        for name in parent.strip_prefix(data).map_err(io::Error::other)?.iter() {
            let child = current.join(name);
            held = match HeldFolder::open_stored(data, &child) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match held.create_held_private_child(&current, name) {
                        Ok(created) => created,
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            HeldFolder::open_stored(data, &child)?
                        }
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => return Err(error),
            };
            current = child;
        }
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let held = held.create_held_private_child(parent, name)?;
        Ok(Self {
            path,
            held: Some(held),
        })
    }

    fn keep(mut self) {
        self.held = None;
    }

    fn erase(mut self) {
        if let Some(held) = self.held.take() {
            remove(&held, &self.path);
        }
    }
}

fn remove(held: &HeldFolder, path: &Path) {
    if let Err(error) = held.remove_tree(path, None)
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
        if let Some(held) = self.held.take() {
            let path = std::mem::take(&mut self.path);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn_blocking(move || remove(&held, &path));
            } else {
                remove(&held, &path);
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
            let writer = TemporaryUploads::new(
                &folder.path,
                folder
                    .held
                    .as_ref()
                    .expect("a newly created folder is held"),
            )?;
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
        verify(&source, cancel).await?;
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
