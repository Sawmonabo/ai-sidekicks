//! The sending session keeps the approved bytes, including while the receiver is offline.
//! An interrupted transfer starts with a query for that receiver's own saved offset.

use std::io::{self, SeekFrom};
use std::path::Path;
use std::sync::Weak;

use sidekicks_artifact::payload_store::{ContentHash, VerifiedChunks};
use sidekicks_artifact::validation::normalize_file_name;
use sidekicks_client::error::ClientError;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::peer::SessionPeerFileWrite;
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_session::messaging::peers::snapshots::Snapshot;
use sidekicks_store::database::statement::WriteStatement;
use tokio::fs::File;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

use super::{
    AppendCancellation, ArtifactIngestWriteRequest, CHUNK, CancellationToken, Delivery, Endpoint,
    FilesystemPath, NonEmptyText, PeerFile, PeerFileWrite, RemoteGrant, RemovalRoot, SessionId,
    SessionMessageService, SessionSendError, TemporaryName, TemporaryUploads, Uploads,
    first_unreadable, internal, new_key, outbox_path, require_authorization,
};
use crate::remote::relay::client::RemoteClient;

use super::outbox::open_payload;

/// Before the receipt commits, a failed submission drops every snapshot together.
pub(in super::super) struct OutgoingFiles {
    /// These immutable descriptions travel with the accepted message.
    pub(in super::super) files: Vec<PeerFile>,
    /// Final file identities to install with the delivery receipt.
    pub(in super::super) publication: Vec<WriteStatement>,
    pending: Vec<ClientUuid>,
    service: Weak<SessionMessageService>,
}

impl OutgoingFiles {
    /// The receipt transaction has claimed the snapshots.
    pub(in super::super) fn commit(mut self) {
        self.pending.clear();
    }
}

impl Drop for OutgoingFiles {
    fn drop(&mut self) {
        if !self.pending.is_empty()
            && let Some(service) = self.service.upgrade()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let pending = std::mem::take(&mut self.pending);
            runtime.spawn(async move {
                for key in pending {
                    service.retire_snapshot(key).await;
                }
            });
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
        message: QueueItemId,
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
            publication: Vec::with_capacity(files.len()),
            pending: Vec::with_capacity(files.len()),
            service: self.own.clone(),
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
            // The session shares one durable outbox. Until reservation the only
            // per-send entry is a managed spool covered by abandoned-upload recovery.
            let data = self.paths.1.clone();
            let (tree, folder, mut uploads) = tokio::task::spawn_blocking(move || {
                let tree =
                    RemovalRoot::open(&data)?.ensure_private_folder(&outbox_path(&data, owner))?;
                let writer = TemporaryUploads::from_tree(tree.clone())?;
                let folder = tree.run_identity()?;
                Ok::<_, io::Error>((tree, folder, Uploads { writer }))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let mut progress = uploads
                .start(
                    &self.pipeline,
                    key.clone(),
                    TemporaryName::Snapshot,
                    name.as_str(),
                    size.get(),
                )
                .await?;
            let entry = uploads
                .writer
                .writer_identity(progress.ingest_id.as_str())
                .map_err(internal)?;
            let snapshot = Snapshot {
                key: key.clone(),
                owner,
                message,
                entry,
                folder,
                published: None,
                retiring: false,
            };
            staged.pending.push(key.clone());
            self.write_private(vec![snapshot.reserve().map_err(internal)?])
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
            let selected = uploads.finish(&progress, cancel).await?;
            let content_hash =
                NonEmptyText::new(selected.hash().as_str().to_owned()).expect("a digest has text");
            let slot = key.clone();
            let facts =
                TemporaryUploads::with_snapshot(tree.path().join(slot.as_str()), move || {
                    selected.publish_snapshot(&tree, &slot)
                })
                .await
                .map_err(internal)?;
            staged
                .publication
                .push(snapshot.publish(facts).map_err(internal)?);
            staged.files.push(PeerFile {
                key,
                file_name: name,
                size,
                content_hash,
            });
        }
        require_authorization(Some(cancel))?;
        Ok(staged)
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
            let snapshot = self
                .outbound_snapshot(file.key.clone())
                .await
                .map_err(canceled)?
                .filter(|snapshot| {
                    snapshot.owner == row.owner
                        && snapshot.message == route.message_id
                        && !snapshot.retiring
                })
                .ok_or(ClientError::Canceled)?;
            let hash = ContentHash::from_stored(file.content_hash.as_str().to_owned())
                .map_err(canceled)?;
            let size = file.size.get();
            let stop = cancel.clone();
            let (input, chunks) = tokio::task::spawn_blocking(move || {
                let (tree, payload) = open_payload(&root, &snapshot)?;
                let checked = hash.verified_chunks(payload, size, || stop.is_cancelled())?;
                tree.verify()?;
                Ok::<_, io::Error>(checked)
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
