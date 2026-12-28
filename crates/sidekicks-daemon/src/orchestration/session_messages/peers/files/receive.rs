//! A recipient owns one temporary selection per authenticated message. The selected
//! conversation is checked on opening and again under the delivery hold at handoff.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use sidekicks_artifact::payload_store::{ContentHash, VerifiedChunks};
use sidekicks_artifact::staging::StagingSource;
use sidekicks_artifact::validation::normalize_file_name;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::message::MAX_CALLS_IN_FLIGHT;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::peer::send::PeerMessage;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::data_folder::session_storage_folder;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{
    AppendCancellation, ArtifactIngestWriteResponse, Endpoint, FilesystemPath, Folder, PeerFile,
    PeerFileWrite, PeerRoute, RemoteGrant, SessionMessageService, SessionSendError, TemporaryName,
    TemporaryUploads, Uploads, file_path, internal, new_key, require_authorization,
};
use crate::orchestration::session_directory::SessionDirectoryEntry;

struct Part {
    file: PeerFile,
    progress: ArtifactIngestWriteResponse,
}

struct Batch {
    endpoint: Endpoint,
    route: PeerRoute,
    deadline: Instant,
    descriptor_bytes: usize,
    // Close in-progress writers before scheduling the batch's removal.
    uploads: Uploads,
    folder: Folder,
    files: HashMap<ClientUuid, Part>,
}

/// Pending uploads survive loss of a link, never loss of the underlying registration.
#[derive(Default)]
pub(crate) struct Incoming {
    pending: Mutex<HashMap<(MachineId, QueueItemId), Batch>>,
    changed: Notify,
}

impl Incoming {
    /// Release all reservations and staging files on sign-out and explicit off.
    pub(crate) async fn clear(&self) {
        let records = std::mem::take(&mut *lock(&self.pending));
        if let Err(error) = tokio::task::spawn_blocking(move || {
            for batch in records.into_values() {
                drop(batch.uploads.writer);
                batch.folder.erase();
            }
        })
        .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "could not finish clearing received message files"
            );
        }
    }

    /// A temporarily missing reading withholds access but does not change the key.
    pub(in super::super) fn reconcile(&self, grant: &RemoteGrant) {
        let known = grant.active_machines().is_some();
        lock(&self.pending).retain(|_, batch| {
            batch.deadline > Instant::now() && (!known || batch.endpoint.current(grant))
        });
    }

    /// Share the grant follower's select and lifetime. A new upload can move its deadline up.
    pub(in super::super) async fn expire(&self, grant: &RemoteGrant) {
        let deadline = lock(&self.pending)
            .values()
            .map(|batch| batch.deadline)
            .min();
        if let Some(deadline) = deadline {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => self.reconcile(grant),
                () = self.changed.notified() => {}
            }
        } else {
            self.changed.notified().await;
        }
    }

    fn take(
        &self,
        endpoint: &Endpoint,
        route: PeerRoute,
    ) -> Result<Option<Batch>, SessionSendError> {
        let key = (endpoint.machine.clone(), route.message_id);
        let mut pending = lock(&self.pending);
        if let Some(prior) = pending.get(&key)
            && (prior.endpoint.pin != endpoint.pin || prior.route != route)
        {
            return Err(SessionSendError::Denied);
        }
        Ok(pending
            .remove(&key)
            .filter(|batch| batch.deadline > Instant::now()))
    }

    fn put(&self, batch: Batch, grant: &RemoteGrant) -> Result<(), SessionSendError> {
        let mut pending = lock(&self.pending);
        let key = (batch.endpoint.machine.clone(), batch.route.message_id);
        if !batch.endpoint.current(grant)
            || batch.deadline <= Instant::now()
            || pending.len() >= MAX_CALLS_IN_FLIGHT
            || pending.contains_key(&key)
        {
            return Err(SessionSendError::Denied);
        }
        let earlier = pending.values().all(|item| item.deadline > batch.deadline);
        pending.insert(key, batch);
        if earlier {
            self.changed.notify_one();
        }
        Ok(())
    }
}

/// Terminal providers use a receiving-host file directly. They must first accept its handoff.
#[derive(Default)]
pub(in super::super) struct AcceptedFiles {
    /// The receiver's paths in the sender's order.
    pub(in super::super) paths: Vec<FilesystemPath>,
    // Hold each verified terminal input only through live provider handoff.
    selected: Vec<std::fs::File>,
    folder: Option<Folder>,
}

impl AcceptedFiles {
    /// Let the terminal use its files after its provider has confirmed submission.
    pub(in super::super) fn keep(self) {
        if let Some(folder) = self.folder {
            folder.keep();
        }
    }
}

impl SessionMessageService {
    /// Only the authenticated peer and this exact message may resume an open file.
    pub(crate) async fn receive_peer_file(
        &self,
        grant: &RemoteGrant,
        endpoint: &Endpoint,
        request: PeerFileWrite,
        cancel: AppendCancellation,
    ) -> Result<ArtifactIngestWriteResponse, SessionSendError> {
        let PeerFileWrite { route, file, part } = request;
        let incoming = &self.peers.get().ok_or(SessionSendError::Denied)?.files;
        let owner = route.target.session_id;
        let _hold = self.deliveries.acquire(owner).await;
        require_authorization(Some(&cancel))?;
        let prior = incoming.take(endpoint, route)?;
        let name = file.file_name.as_str();
        if part.is_none() {
            if normalize_file_name(name) != file.file_name
                || name.contains(':')
                || Path::new(name).file_name() != Some(std::ffi::OsStr::new(name))
                || ContentHash::from_stored(file.content_hash.as_str().to_owned()).is_err()
            {
                return Err(SessionSendError::Denied);
            }
            let listing = self.directory.read_entries().await?;
            let target = listing
                .selected(route.target)
                .ok_or(SessionSendError::Denied)?;
            if target.has_record && !self.accepting(owner).await? {
                return Err(SessionSendError::Denied);
            }
        }
        require_authorization(Some(&cancel))?;
        let mut batch = match prior {
            Some(batch) => batch,
            None => {
                if part.is_some() || self.delivery(route.message_id).await?.is_some() {
                    return Err(SessionSendError::Denied);
                }
                require_authorization(Some(&cancel))?;
                let path = session_storage_folder(&self.paths.1, &owner)
                    .join("peer-inbox")
                    .join(new_key().as_str());
                let (uploads, folder) = Uploads::incoming(self.paths.1.clone(), path).await?;
                Batch {
                    endpoint: endpoint.clone(),
                    route,
                    deadline: Instant::now() + TemporaryUploads::LIFETIME,
                    descriptor_bytes: 0,
                    uploads,
                    folder,
                    files: HashMap::new(),
                }
            }
        };
        if !batch.files.contains_key(&file.key) {
            batch.descriptor_bytes += json_utf8_byte_length(&file).map_err(internal)? + 1;
            if part.is_some() || batch.descriptor_bytes > MAX_MESSAGE_BYTES {
                return Err(SessionSendError::Denied);
            }
            let progress = batch
                .uploads
                .start(
                    &self.pipeline,
                    file.key.clone(),
                    TemporaryName::NamedChild,
                    name,
                    file.size.get(),
                )
                .await?;
            batch.files.insert(
                file.key.clone(),
                Part {
                    file: file.clone(),
                    progress,
                },
            );
        }
        let slot = batch
            .files
            .get_mut(&file.key)
            .filter(|slot| slot.file == file)
            .ok_or(SessionSendError::Denied)?;
        let progress = &mut slot.progress;
        if let Some(chunk) = part {
            let range = VerifiedChunks::range(file.size.get(), chunk.sequence_number.get())
                .ok_or(SessionSendError::Denied)?;
            if chunk.chunk.as_bytes().len() != range.len {
                return Err(SessionSendError::Denied);
            }
            batch.uploads.append(progress, chunk).await?;
        }
        let ack = progress.clone();
        if ack.received_bytes == file.size
            && batch.uploads.finish(&ack, &cancel).await?.hash().as_str()
                != file.content_hash.as_str()
        {
            return Err(SessionSendError::Denied);
        }
        require_authorization(Some(&cancel))?;
        incoming.put(batch, grant)?;
        Ok(ack)
    }

    /// Called once under the existing delivery lock, after checking for a prior receipt.
    pub(in super::super) async fn accept_peer_files(
        &self,
        endpoint: &Endpoint,
        message: &PeerMessage,
        target: &SessionDirectoryEntry,
        cancel: &AppendCancellation,
    ) -> Result<AcceptedFiles, SessionSendError> {
        let incoming = &self.peers.get().ok_or(SessionSendError::Denied)?.files;
        let Some(mut batch) = incoming.take(endpoint, message.route)? else {
            return if message.files.is_empty() {
                Ok(AcceptedFiles::default())
            } else {
                Err(SessionSendError::Denied)
            };
        };
        let local = target.recipient().ok_or(SessionSendError::Denied)?;
        require_authorization(Some(cancel))?;
        if batch.files.len() != message.files.len() {
            return Err(SessionSendError::Denied);
        }
        let mut accepted = AcceptedFiles::default();
        let mut attachments = Vec::with_capacity(message.files.len());
        for file in &message.files {
            let part = batch
                .files
                .remove(&file.key)
                .ok_or(SessionSendError::Denied)?;
            let selected = batch.uploads.selection(&part.progress).await?;
            if part.file != *file || selected.hash().as_str() != file.content_hash.as_str() {
                return Err(SessionSendError::Denied);
            }
            let path = file_path(&selected.path())?;
            if target.origin.is_typed_in_terminal() {
                accepted
                    .selected
                    .push(super::verify(&selected, cancel).await?);
                accepted.paths.push(path);
            } else {
                attachments.push((path, StagingSource::Selected(selected)));
            }
        }
        if !target.origin.is_typed_in_terminal() {
            accepted.paths = self
                .stage_received_files(target, local, attachments.into_iter(), Some(cancel))
                .await?;
        }
        require_authorization(Some(cancel))?;
        accepted.folder = Some(batch.folder);
        Ok(accepted)
    }
}
