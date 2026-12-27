//! An upload without a session lives only inside its owner's short-lived selection folder.
//! It shares the upload ledger, spool writer, ordering and replay checks. There is no manifest.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::Digest as _;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::ingest::{
    ArtifactIngestStartResponse, ArtifactIngestWriteRequest, ArtifactIngestWriteResponse,
};
use sidekicks_contracts::artifacts::operations::IngestStreamInvalidReason;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};

use super::{
    MAX_INGEST_STREAM_LIFETIME, SPOOL_FILE_MODE, StreamProgress, ingest_id_text, write_chunk,
};
use crate::admission::AdmittedUpload;
use crate::id::mint_artifact_id;
use crate::payload_store::ContentHash;
use crate::refusals::{ingest_start_idempotency_conflict, ingest_stream_invalid};
use crate::validation::ArtifactPipeline;

pub use crate::refusals::ArtifactError;

struct File {
    key: ClientUuid,
    name: String,
    path: PathBuf,
    declared: u64,
    opened: Instant,
    state: State,
}

enum State {
    Writing(AdmittedUpload, Box<StreamProgress>),
    Dropped,
    Complete(ArtifactId, ContentHash),
}

/// The owner supplies a private temporary folder, releases it on cancellation or handoff
/// and confines all access to the requester that holds this set.
#[derive(Default)]
pub struct TemporaryUploads(HashMap<String, File>);

impl TemporaryUploads {
    /// Owner deadline for abandoning a stalled selection.
    pub const LIFETIME: Duration = MAX_INGEST_STREAM_LIFETIME;

    /// Open or replay the same selection. Leave the requested reserve free on the volume.
    pub async fn start(
        &mut self,
        pipeline: &ArtifactPipeline,
        folder: &Path,
        key: ClientUuid,
        name: &str,
        declared: u64,
        reserve: u64,
    ) -> Result<ArtifactIngestStartResponse, ArtifactError> {
        if let Some((id, prior)) = self.0.iter().find(|(_, file)| file.key == key) {
            if prior.name != name || prior.declared != declared {
                return Err(ingest_start_idempotency_conflict(id).into());
            }
            return Ok(ArtifactIngestStartResponse {
                ingest_id: ingest_id_text(id),
            });
        }
        // Count the free space floor in this same serialized admission decision.
        let upload = pipeline
            .admission
            .admit(declared.saturating_add(reserve), Some(name))
            .await?;
        upload.set_remaining_bytes(declared);
        let id = mint_uuid_v7().to_string();
        let path = folder.join(&id);
        let create = path.clone();
        tokio::task::spawn_blocking(move || {
            sidekicks_platforms::create_new_file(&create, SPOOL_FILE_MODE).map(drop)
        })
        .await??;
        self.0.insert(
            id.clone(),
            File {
                key,
                name: name.to_owned(),
                path,
                declared,
                opened: Instant::now(),
                state: State::Writing(upload, Box::default()),
            },
        );
        Ok(ArtifactIngestStartResponse {
            ingest_id: ingest_id_text(&id),
        })
    }

    /// True for a stream in this one selection, including its completed handles.
    pub fn contains(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// Return the ordinary stream refusal when there is no matching active selection.
    pub fn unknown(id: &str) -> ArtifactError {
        ingest_stream_invalid(id, IngestStreamInvalidReason::UnknownStream).into()
    }

    fn stream(&mut self, id: &str) -> Result<&mut File, ArtifactError> {
        let file = self.0.get_mut(id).ok_or_else(|| Self::unknown(id))?;
        if file.opened.elapsed() > Self::LIFETIME {
            file.state = State::Dropped;
            return Err(
                ingest_stream_invalid(id, IngestStreamInvalidReason::LifetimeExpired).into(),
            );
        }
        Ok(file)
    }

    /// Append a numbered chunk or replay the last one without appending it again.
    pub async fn write(
        &mut self,
        request: ArtifactIngestWriteRequest,
    ) -> Result<ArtifactIngestWriteResponse, ArtifactError> {
        let id = request.ingest_id.as_str();
        let file = self.stream(id)?;
        if matches!(file.state, State::Complete(..)) {
            return Err(
                ingest_stream_invalid(id, IngestStreamInvalidReason::AlreadyCompleted).into(),
            );
        }
        let State::Writing(upload, progress) = std::mem::replace(&mut file.state, State::Dropped)
        else {
            return Err(ArtifactError::StreamWriteDropped);
        };
        let path = file.path.clone();
        let declared = file.declared;
        let sequence = request.sequence_number.get();
        let chunk = request.chunk.into_bytes();
        let (progress, outcome) = tokio::task::spawn_blocking(move || {
            write_chunk(*progress, &path, declared, sequence, &chunk)
        })
        .await?;
        let reply = outcome.reply(
            request.ingest_id,
            progress.received_bytes,
            &file.name,
            declared,
        )?;
        upload.set_remaining_bytes(declared - progress.received_bytes);
        file.state = State::Writing(upload, Box::new(progress));
        Ok(reply)
    }

    /// Release the upload reservation once, retaining the file until the selection ends.
    pub fn complete(&mut self, id: &str) -> Result<ArtifactId, ArtifactError> {
        let file = self.stream(id)?;
        match &file.state {
            State::Complete(artifact, _) => Ok(*artifact),
            State::Dropped => Err(ArtifactError::StreamWriteDropped),
            State::Writing(_, progress) if progress.received_bytes == file.declared => {
                let artifact = mint_artifact_id();
                let hash = ContentHash::of_sha256(&progress.content_hash.clone().finalize());
                file.state = State::Complete(artifact, hash);
                Ok(artifact)
            }
            State::Writing(..) => {
                Err(ingest_stream_invalid(id, IngestStreamInvalidReason::SequenceBroken).into())
            }
        }
    }

    /// The hash computed as the spool accepted chunks, excluding replayed bytes.
    pub fn content_hash(&self, ingest_id: &str) -> Option<&ContentHash> {
        match &self.0.get(ingest_id)?.state {
            State::Complete(_, hash) => Some(hash),
            State::Writing(..) | State::Dropped => None,
        }
    }

    /// Only an already completed local reference can answer this selection.
    pub fn file(&self, id: ArtifactId) -> Option<(&Path, &str)> {
        self.0.values().find_map(|file| {
            matches!(file.state, State::Complete(done, _) if done == id)
                .then_some((file.path.as_path(), file.name.as_str()))
        })
    }
}
