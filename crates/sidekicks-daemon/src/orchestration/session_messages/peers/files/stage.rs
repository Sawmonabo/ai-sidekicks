//! The sending session keeps the approved bytes, including while the receiver is offline.
//! An interrupted transfer starts with a query for that receiver's own saved offset.

use std::io::{self, SeekFrom};
use std::path::Path;

use sidekicks_artifact::payload_store::{ContentHash, VerifiedChunks};
use sidekicks_artifact::validation::normalize_file_name;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::session::peer::SessionPeerFileWrite;
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use tokio::fs::File;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::{
    AppendCancellation, ArtifactIngestWriteRequest, CHUNK, CancellationToken, Delivery, Endpoint,
    FilesystemPath, Folder, HeldFolder, NonEmptyText, PeerFile, PeerFileWrite, RemoteGrant,
    SessionId, SessionMessageService, SessionSendError, TemporaryName, Uploads, first_unreadable,
    internal, new_key, outbox, require_authorization,
};
use crate::remote::relay::client::RemoteClient;

const PAYLOAD: &str = "payload";

/// Before the receipt commits, a failed submission drops every snapshot together.
pub(in super::super) struct OutgoingFiles {
    /// These immutable descriptions travel with the accepted message.
    pub(in super::super) files: Vec<PeerFile>,
    folders: Vec<Folder>,
}

impl OutgoingFiles {
    /// The saved route now owns cleanup, even after restarting the service.
    pub(in super::super) fn commit(self) {
        for folder in self.folders {
            folder.keep();
        }
    }
}

async fn read_part(
    input: &mut File,
    id: &NonEmptyText,
    offset: u64,
    size: u64,
) -> io::Result<ArtifactIngestWriteRequest> {
    let count = VerifiedChunks::range(size, offset / CHUNK)
        .ok_or(io::ErrorKind::InvalidInput)?
        .len;
    let mut buffer = vec![0; count];
    input.read_exact(&mut buffer).await?;
    Ok(ArtifactIngestWriteRequest {
        ingest_id: id.clone(),
        sequence_number: SafeInt::new(offset / CHUNK).expect("the file size fits a safe integer"),
        chunk: Bytes::new(buffer.into()).expect("read at most one artifact chunk"),
    })
}

impl SessionMessageService {
    /// Resolve and copy now. A later send never opens the original file again.
    pub(in super::super) async fn stage_outbound_files(
        &self,
        owner: SessionId,
        files: Vec<FilesystemPath>,
        cancel: &AppendCancellation,
    ) -> Result<OutgoingFiles, SessionSendError> {
        require_authorization(Some(cancel))?;
        if let Some(path) = first_unreadable(&files).await {
            return Err(SessionSendError::Refused(format!(
                "Not sent: {path} does not exist or cannot be read."
            )));
        }
        let mut staged = OutgoingFiles {
            files: Vec::with_capacity(files.len()),
            folders: Vec::with_capacity(files.len()),
        };
        for file in files {
            require_authorization(Some(cancel))?;
            let mut input = File::open(file.as_str()).await.map_err(internal)?;
            let before = input.metadata().await.map_err(internal)?;
            let size = SafeInt::new(before.len())
                .filter(|_| before.is_file())
                .ok_or_else(|| {
                    SessionSendError::Refused(format!(
                        "Not sent: {} cannot be copied.",
                        file.as_str()
                    ))
                })?;
            let key = new_key();
            // Never fall back to a parent name when the last component is blank.
            let leaf = Path::new(file.as_str())
                .file_name()
                .ok_or(SessionSendError::Denied)?;
            let name = normalize_file_name(&leaf.to_string_lossy().replace(':', "_"));
            let mut uploads =
                Uploads::new(self.paths.1.clone(), outbox(&self.paths.1, owner, &key)).await?;
            let mut progress = uploads
                .start(
                    &self.pipeline,
                    key.clone(),
                    TemporaryName::Fixed(PAYLOAD),
                    name.as_str(),
                    size.get(),
                )
                .await?;
            while progress.received_bytes < size {
                require_authorization(Some(cancel))?;
                let part = read_part(
                    &mut input,
                    &progress.ingest_id,
                    progress.received_bytes.get(),
                    size.get(),
                )
                .await
                .map_err(internal)?;
                require_authorization(Some(cancel))?;
                uploads.append(&mut progress, part).await?;
            }
            let after = input.metadata().await.map_err(internal)?;
            if after.len() != before.len() || after.modified().ok() != before.modified().ok() {
                return Err(SessionSendError::Refused(format!(
                    "Not sent: {} changed while it was being copied.",
                    file.as_str()
                )));
            }
            let content_hash = uploads.finish(&progress, cancel).await?;
            staged.files.push(PeerFile {
                key,
                file_name: name,
                size,
                content_hash,
            });
            staged.folders.push(uploads.folder);
        }
        require_authorization(Some(cancel))?;
        Ok(staged)
    }

    /// Finished or withdrawn sends can no longer send parts. A previous receipt or a
    /// concurrent purge may already have removed the snapshot.
    pub(in super::super) async fn retire_outbound_files(&self, row: &Delivery) {
        if !row.binding.outgoing || row.binding.files.is_empty() {
            return;
        }
        let root = self.paths.1.clone();
        let paths: Vec<_> = row
            .binding
            .files
            .iter()
            .map(|file| outbox(&root, row.owner, &file.key))
            .collect();
        if let Err(error) = tokio::task::spawn_blocking(move || {
            for path in paths {
                match super::RemovalRoot::open(&root).and_then(|root| root.select(&path)) {
                    Ok(tree) => super::remove(tree),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "could not open a sent attachment for cleanup"
                        )
                    }
                }
            }
        })
        .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not finish attachment cleanup"
            );
        }
    }

    /// Each link may release only parts from the exact original, still-pending route.
    pub(in super::super) async fn post_outbound_files(
        &self,
        grant: &RemoteGrant,
        endpoint: &Endpoint,
        row: &Delivery,
        client: &RemoteClient,
        cancel: &CancellationToken,
    ) -> Result<(), ClientError> {
        let binding = &row.binding;
        let route = binding.route;
        for file in &binding.files {
            let root = self.paths.1.clone();
            let path = outbox(&root, row.owner, &file.key);
            let hash = ContentHash::from_stored(file.content_hash.as_str().to_owned())
                .map_err(canceled)?;
            let size = file.size.get();
            let stop = cancel.clone();
            let (input, chunks) = tokio::task::spawn_blocking(move || {
                let folder = HeldFolder::open_stored(&root, &path)?;
                let (payload, _) = folder
                    .open_isolated_file(&path, Path::new(PAYLOAD))?
                    .ok_or(io::ErrorKind::NotFound)?;
                hash.verified_chunks(payload, size, || stop.is_cancelled())
            })
            .await
            .map_err(canceled)?
            .map_err(canceled)?;
            let mut input = File::from_std(input);
            let mut request = PeerFileWrite {
                route,
                file: file.clone(),
                part: None,
            };
            let mut offset = 0;
            loop {
                let current = self
                    .delivery(route.message_id)
                    .await
                    .map_err(canceled)?
                    .ok_or(ClientError::Canceled)?;
                if cancel.is_cancelled()
                    || current.finished
                    || current.attempted
                    || !current.binding.outgoing
                    || current.owner != row.owner
                    || current.binding.route != route
                    || current.binding.files != binding.files
                    || !endpoint.matches(&current.binding)
                    || !endpoint.matches(binding)
                    || !endpoint.current(grant)
                {
                    return Err(ClientError::Canceled);
                }
                let ack = client
                    .rpc
                    .call_current::<SessionPeerFileWrite>(&request, cancel)
                    .await?;
                let received = ack.received_bytes.get();
                if let Some(part) = request.part.take() {
                    if ack.ingest_id != part.ingest_id || received != (offset + CHUNK).min(size) {
                        return Err(ClientError::Canceled);
                    }
                } else {
                    if received > size || (received < size && !received.is_multiple_of(CHUNK)) {
                        return Err(ClientError::Canceled);
                    }
                    input
                        .seek(SeekFrom::Start(received))
                        .await
                        .map_err(canceled)?;
                }
                if received == size {
                    break;
                }
                offset = received;
                let part = read_part(&mut input, &ack.ingest_id, offset, size)
                    .await
                    .map_err(canceled)?;
                chunks
                    .check(part.sequence_number.get(), part.chunk.as_bytes())
                    .map_err(canceled)?;
                request.part = Some(part);
            }
        }
        Ok(())
    }
}

fn canceled(error: impl std::error::Error + 'static) -> ClientError {
    tracing::warn!(
        error = &error as &(dyn std::error::Error + 'static),
        "could not read an accepted session attachment"
    );
    ClientError::Canceled
}
