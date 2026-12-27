//! Takes a caller's file into a session's artifacts as a stream: a start that reserves the declared
//! size, numbered chunks spooled to a file outside the content store, and a completion that runs
//! the validation pipeline over the spool and writes the file's manifest and payload reference in
//! one transaction, the manifest first.
//!
//! - Starts pass the uploads' one admission, which client publishes share. A stream gives its place
//!   back when it ends or its completion commits. A start resent under its key answers the first
//!   stream while that stream is held.
//! - Every call on one stream runs alone, so an original and its resend never interleave. A resend
//!   of the last chunk is answered without appending it again, any other break in the sequence ends
//!   the stream, and a resent completion answers the first one's saved result while it is held.
//! - Each chunk is hashed, checked as UTF-8 and appended on the blocking pool as it lands, so the
//!   completion needs only a picture's header or the worker's read of a PDF.
//! - Exclusions are taken in one order: a start's key, then the stream, then the admission ledger,
//!   then the content store's key. The reaper snapshots under the ledger, lets it go, then takes
//!   each stream's own.
//! - The registry is in memory and bounded: the open streams by the admission, the completed ones
//!   by their lifetime and a count, past which the oldest is let go. A stream dies with the daemon,
//!   and its spool is reaped once unwritten for long enough.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use bytes::Bytes as ByteBuffer;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::ingest::{
    ArtifactIngestCompleteRequest, ArtifactIngestCompleteResponse, ArtifactIngestStartRequest,
    ArtifactIngestStartResponse, ArtifactIngestWriteRequest, ArtifactIngestWriteResponse,
};
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::artifacts::operations::IngestStreamInvalidReason;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
use sidekicks_ipc::registry::CallOrigin;
use sidekicks_platforms::WallClock;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_std::settle_all::{SettleFailures, settle_all};
use sidekicks_std::utf8_stream::Utf8Check;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::log_service::admission::AppendCancellation;
use sidekicks_store::events::session::appender::SessionEventAppender;
use tokio::task::JoinError;

use crate::admission::AdmittedUpload;
use crate::detection::detect_media_type;
use crate::id::mint_artifact_id;
use crate::ingest::limits::{
    ABANDONED_SPOOL_TTL, MAX_HELD_COMPLETIONS, MAX_INGEST_STREAM_LIFETIME,
};
use crate::manifest_write::{PublishedManifest, check_artifact_owner, manifest_created_at};
use crate::payload_store::ContentHash;
use crate::publish::SPOOL_FILE_MODE;
use crate::refusals::{
    ArtifactError, artifact_too_large_past_declared, ingest_start_idempotency_conflict,
    ingest_stream_invalid,
};
use crate::validation::{
    ArtifactPipeline, SpooledPayload, attachment_metadata, keep_leading_bytes, normalize_file_name,
};

pub(crate) mod in_process;
pub mod temporary;

/// Keep retries across transports, never across devices or a new enrollment.
#[derive(Clone, PartialEq, Eq, Hash)]
struct StartKey {
    session: SessionId,
    caller: CallOrigin,
    id: ClientUuid,
}

/// What a start asked for, kept beside its key so a resend can be told from another request.
struct StartRecord {
    ingest_id: String,
    run_id: Option<RunId>,
    file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    declared_size_bytes: SafeInt<0>,
}

/// What a stream has written so far; taken out while a chunk is written on the blocking pool.
#[derive(Default)]
struct StreamProgress {
    content_hash: Sha256,
    utf8: Utf8Check,
    leading_bytes: Vec<u8>,
    next_sequence_number: u64,
    received_bytes: u64,
    /// The SHA-256 of the last chunk appended, which a resend is compared against.
    last_chunk_digest: Option<[u8; 32]>,
}

/// A stream taking chunks.
struct OpenStream {
    start_key: StartKey,
    session_id: SessionId,
    run_id: Option<RunId>,
    /// The caller's name, normalized: what the manifest keeps and a refusal names.
    file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// The type the caller declared, kept only for UTF-8 text whose signature names no type.
    declared_media_type: Option<String>,
    declared_size_bytes: u64,
    /// The stream's place among the open uploads and the room it has yet to write.
    upload: AdmittedUpload,
    opened_at: SystemTime,
    spool_path: PathBuf,
    /// `None` while a call holding the stream writes a chunk, and for good once such a call was
    /// dropped before it put the progress back.
    progress: Option<StreamProgress>,
}

/// A stream whose completion committed, held only to answer a resent completion.
struct CompletedStream {
    start_key: StartKey,
    opened_at: SystemTime,
    response: ArtifactIngestCompleteResponse,
    /// The digest the completion committed, which its saved result must still name.
    committed_content_hash: ContentHash,
}

/// One stream in the registry.
enum IngestStream {
    /// Taking chunks.
    Open(Box<OpenStream>),
    /// Completed, held to answer a resent completion.
    Completed(CompletedStream),
}

/// The streams of every session, their start keys, and the completed ones oldest first.
#[derive(Default)]
struct Registry {
    streams: HashMap<String, IngestStream>,
    start_keys: HashMap<StartKey, StartRecord>,
    completed_ids: VecDeque<String>,
}

/// Why a call finds no stream to go on with.
enum StreamGone {
    /// The id names no stream the registry holds.
    Unknown,
    /// The stream outlived its lifetime.
    Expired,
    /// A write on the stream was dropped mid-chunk, so what its spool holds is unknown.
    WriteDropped,
}

/// What writing one chunk came to, decided where the chunk was hashed.
enum ChunkOutcome {
    /// The chunk was appended.
    Appended,
    /// The last chunk sent again with the same bytes; nothing was appended.
    ResentLast,
    /// The chunk broke the sequence.
    SequenceBroken,
    /// The chunk would take the stream past its declared size.
    PastDeclared,
    /// The spool could not be written.
    Failed(io::Error),
}

/// The ingest streams of every session, and the reaper pass that ends the abandoned ones.
pub struct ArtifactIngestService {
    /// Publishes an ingested copy together with the change that replaces its source.
    pub(crate) appender: Arc<SessionEventAppender>,
    reads: Arc<DatabaseReadPool>,
    /// The shared worker, spool and payload store.
    pub(crate) pipeline: Arc<ArtifactPipeline>,
    /// Wall clock for the generated manifest.
    pub(crate) clock: Arc<dyn WallClock>,
    registry: Mutex<Registry>,
    stream_lock: KeyedLock<String>,
    start_key_lock: KeyedLock<StartKey>,
    /// Where a test holds a write inside its stream's exclusion.
    #[cfg(test)]
    pause: PausePoint,
}

impl ArtifactIngestService {
    /// Uses the shared pipeline to admit, spool and publish completed uploads.
    pub fn new(
        appender: Arc<SessionEventAppender>,
        reads: Arc<DatabaseReadPool>,
        pipeline: Arc<ArtifactPipeline>,
        clock: Arc<dyn WallClock>,
    ) -> Self {
        Self {
            appender,
            reads,
            pipeline,
            clock,
            registry: Mutex::default(),
            stream_lock: KeyedLock::new(),
            start_key_lock: KeyedLock::new(),
            #[cfg(test)]
            pause: PausePoint::default(),
        }
    }

    /// Opens a stream for one file, reserving its declared size; a start resent under its key
    /// answers the first stream while it is held. Fails with `session.notFound`, with
    /// `agent.run.notFound` for a run that is not the session's, with
    /// `artifact.idempotencyConflict` for a key reused with another run, name or size, and with
    /// the admission's refusals, `artifact.tooLarge` and `artifact.ingest.capacityExhausted`; a
    /// refusal opens nothing.
    pub async fn start(
        &self,
        request: ArtifactIngestStartRequest,
        caller: CallOrigin,
    ) -> Result<ArtifactIngestStartResponse, ArtifactError> {
        let start_key = StartKey {
            session: request.session_id,
            caller,
            id: request.client_idempotency_key,
        };
        let _start_hold = self.start_key_lock.acquire(start_key.clone()).await;
        check_artifact_owner(&self.reads, request.session_id, request.run_id).await?;
        if let Some(record) = self.lock_registry().start_keys.get(&start_key) {
            let is_same_request = record.run_id == request.run_id
                && record.file_name == request.file_name
                && record.declared_size_bytes == request.declared_size_bytes;
            return if is_same_request {
                Ok(ArtifactIngestStartResponse {
                    ingest_id: ingest_id_text(&record.ingest_id),
                })
            } else {
                Err(ingest_start_idempotency_conflict(&record.ingest_id).into())
            };
        }
        let file_name = normalize_file_name(request.file_name.as_str());
        let declared_size_bytes = request.declared_size_bytes.get();
        let upload = self
            .pipeline
            .admission
            .admit(declared_size_bytes, Some(file_name.as_str()))
            .await?;
        let ingest_id = mint_uuid_v7().to_string();
        let spool_path = self.pipeline.admission.spool_folder().join(&ingest_id);
        let created_path = spool_path.clone();
        tokio::task::spawn_blocking(move || {
            sidekicks_platforms::create_new_file(&created_path, SPOOL_FILE_MODE).map(drop)
        })
        .await??;
        let mut registry = self.lock_registry();
        registry.start_keys.insert(
            start_key.clone(),
            StartRecord {
                ingest_id: ingest_id.clone(),
                run_id: request.run_id,
                file_name: request.file_name,
                declared_size_bytes: request.declared_size_bytes,
            },
        );
        registry.streams.insert(
            ingest_id.clone(),
            IngestStream::Open(Box::new(OpenStream {
                start_key,
                session_id: request.session_id,
                run_id: request.run_id,
                file_name,
                declared_media_type: request
                    .media_type
                    .map(|media_type| media_type.as_str().to_owned()),
                declared_size_bytes,
                upload,
                opened_at: self.clock.now(),
                spool_path,
                progress: Some(StreamProgress::default()),
            })),
        );
        Ok(ArtifactIngestStartResponse {
            ingest_id: ingest_id_text(&ingest_id),
        })
    }

    /// Appends one chunk to its stream's spool and answers the stream's running total of bytes; a
    /// resend of the last chunk is answered without appending it again. Fails with
    /// `artifact.ingest.streamInvalid` for a stream that is unknown, completed or past its
    /// lifetime, or for a chunk out of sequence, which ends the stream; with `artifact.tooLarge`
    /// for a chunk past the declared size, which ends it too; and as
    /// `ArtifactError::StreamWriteDropped`, ending the stream, after a write dropped mid-chunk.
    pub async fn write(
        &self,
        request: ArtifactIngestWriteRequest,
        caller: &CallOrigin,
    ) -> Result<ArtifactIngestWriteResponse, ArtifactError> {
        let ingest_id = request.ingest_id.as_str().to_owned();
        let _stream_hold = self.stream_lock.acquire(ingest_id.clone()).await;
        let taken = {
            let mut registry = self.lock_registry();
            match self.held_stream(&mut registry, &ingest_id, caller) {
                Err(gone) => Err(gone),
                Ok(IngestStream::Completed(_)) => {
                    return Err(ingest_stream_invalid(
                        &ingest_id,
                        IngestStreamInvalidReason::AlreadyCompleted,
                    )
                    .into());
                }
                Ok(IngestStream::Open(stream)) => match stream.progress.take() {
                    Some(progress) => Ok((
                        progress,
                        stream.spool_path.clone(),
                        stream.declared_size_bytes,
                        stream.file_name.clone(),
                    )),
                    None => Err(StreamGone::WriteDropped),
                },
            }
        };
        let (progress, spool_path, declared_size_bytes, file_name) = match taken {
            Ok(taken) => taken,
            Err(gone) => return Err(self.refuse_gone(&ingest_id, gone).await),
        };
        #[cfg(test)]
        self.pause.pass().await;
        let sequence_number = request.sequence_number.get();
        let chunk = request.chunk.into_bytes();
        let written = tokio::task::spawn_blocking(move || {
            write_chunk(
                progress,
                &spool_path,
                declared_size_bytes,
                sequence_number,
                &chunk,
            )
        })
        .await;
        let (progress, outcome) = match written {
            Ok(written) => written,
            Err(interrupted) => return Err(self.end_with(&ingest_id, interrupted.into()).await),
        };
        let received_bytes = progress.received_bytes;
        if let Some(IngestStream::Open(stream)) = self.lock_registry().streams.get_mut(&ingest_id) {
            stream
                .upload
                .set_remaining_bytes(stream.declared_size_bytes - received_bytes);
            stream.progress = Some(progress);
        }
        let failure = match outcome.reply(
            request.ingest_id,
            received_bytes,
            file_name.as_str(),
            declared_size_bytes,
        ) {
            Ok(reply) => return Ok(reply),
            Err(error) => error,
        };
        Err(self.end_with(&ingest_id, failure).await)
    }

    /// Completes a stream: runs the pipeline over its spool, then writes the file's manifest,
    /// attributed to the opening device, and its payload reference. A resent completion answers the
    /// first one's saved result while it is held. Fails with `artifact.ingest.streamInvalid` for a
    /// stream that is unknown or past its lifetime, or whose saved result no longer names the
    /// digest it committed, with `session.notFound` once its session is gone and
    /// `agent.run.notFound` for a run that is not the session's, and as
    /// `ArtifactError::StreamWriteDropped` after a write dropped mid-chunk. A different
    /// device sees an unknown stream and cannot change it.
    pub async fn complete(
        &self,
        request: ArtifactIngestCompleteRequest,
        caller: &CallOrigin,
    ) -> Result<ArtifactIngestCompleteResponse, ArtifactError> {
        let response = self
            .finish(request.ingest_id.as_str(), caller, None, None, |_| {
                Ok::<_, std::convert::Infallible>(None)
            })
            .await?;
        Ok(response.unwrap_or_else(|never| match never {}))
    }

    /// Complete a file, optionally committing the caller's staged position with it.
    /// Only a full, uncommitted, run-free upload for this exact pick may become a chip.
    /// An admission refusal keeps no file. Store failures propagate as for completion.
    pub(crate) async fn finish<Refusal>(
        &self,
        ingest_id: &str,
        caller: &CallOrigin,
        pick: Option<(SessionId, &ClientUuid)>,
        cancel: Option<AppendCancellation>,
        accept: impl FnOnce(&PublishedManifest) -> Result<Option<WriteStatement>, Refusal> + Send,
    ) -> Result<Result<ArtifactIngestCompleteResponse, Refusal>, ArtifactError>
    where
        Refusal: Send,
    {
        let ingest_id = ingest_id.to_owned();
        let _stream_hold = self.stream_lock.acquire(ingest_id.clone()).await;
        let completing = {
            let mut registry = self.lock_registry();
            match self.held_stream(&mut registry, &ingest_id, caller) {
                Err(gone) => Err(gone),
                Ok(stream)
                    if pick.is_some_and(|(session, key)| {
                        stream.start_key().session != session || &stream.start_key().id != key
                    }) =>
                {
                    Err(StreamGone::Unknown)
                }
                Ok(IngestStream::Completed(stream)) => {
                    if pick.is_some() {
                        return Err(ingest_stream_invalid(
                            &ingest_id,
                            IngestStreamInvalidReason::AlreadyCompleted,
                        )
                        .into());
                    }
                    if stream.response.content_hash.as_str()
                        == stream.committed_content_hash.as_str()
                    {
                        return Ok(Ok(stream.response.clone()));
                    }
                    Ok(None)
                }
                Ok(IngestStream::Open(stream)) => match stream.progress.as_ref() {
                    _ if pick.is_some() && stream.run_id.is_some() => Err(StreamGone::Unknown),
                    None => Err(StreamGone::WriteDropped),
                    Some(progress)
                        if pick.is_some()
                            && progress.received_bytes != stream.declared_size_bytes =>
                    {
                        return Err(ingest_stream_invalid(
                            &ingest_id,
                            IngestStreamInvalidReason::SequenceBroken,
                        )
                        .into());
                    }
                    Some(progress) => {
                        let content_hash =
                            ContentHash::of_sha256(&progress.content_hash.clone().finalize());
                        let payload = SpooledPayload {
                            spool_path: stream.spool_path.clone(),
                            format: detect_media_type(&progress.leading_bytes),
                            is_utf8: progress.utf8.is_utf8(),
                            declared_media_type: stream.declared_media_type.clone(),
                        };
                        Ok(Some((
                            PublishedManifest {
                                artifact_id: mint_artifact_id(),
                                session_id: stream.session_id,
                                run_id: stream.run_id,
                                created_by: caller.device_id().cloned(),
                                client_idempotency_key: None,
                                artifact_type: ArtifactType::File,
                                content_hash,
                                size_bytes: SafeInt::new(progress.received_bytes)
                                    .expect("a stream holds no more than its declared safe size"),
                                media_type: payload.media_type(),
                                natural_size: None,
                                preview: None,
                                metadata: attachment_metadata(&stream.file_name, None),
                                workspace_path: None,
                                plan_id: None,
                                created_at: manifest_created_at(self.clock.as_ref()),
                            },
                            payload,
                            stream.file_name.clone(),
                        )))
                    }
                },
            }
        };
        let completing = match completing {
            Ok(completing) => completing,
            Err(gone) => return Err(self.refuse_gone(&ingest_id, gone).await),
        };
        let Some((manifest, payload, file_name)) = completing else {
            let mismatch = ingest_stream_invalid(
                &ingest_id,
                IngestStreamInvalidReason::CompletionRecordMismatch,
            );
            return Err(self.end_with(&ingest_id, mismatch.into()).await);
        };
        let artifact_id = manifest.artifact_id;
        let content_hash = manifest.content_hash.clone();
        let size_bytes = manifest.size_bytes;
        let derived_media_type = manifest.media_type.clone();
        let staging = match accept(&manifest) {
            Ok(staging) => staging,
            Err(refusal) => {
                let removed = self.lock_registry().remove(&ingest_id);
                if let Some(stream) = removed {
                    delete_spool_of(stream).await?;
                }
                return Ok(Err(refusal));
            }
        };
        if let Err(failure) = self
            .pipeline
            .validate_and_store(&self.appender, payload, manifest, cancel, staging)
            .await
        {
            return Err(self.end_with(&ingest_id, failure).await);
        }
        let response = ArtifactIngestCompleteResponse {
            artifact_id,
            content_hash: NonEmptyText::new(content_hash.to_string())
                .expect("a content hash is never empty"),
            normalized_name: file_name,
            derived_media_type: NonEmptyText::new(derived_media_type)
                .expect("a derived media type is never empty"),
            derived_size_bytes: size_bytes,
        };
        let mut registry = self.lock_registry();
        if let Some(IngestStream::Open(stream)) = registry.streams.remove(&ingest_id) {
            // Dropping the open stream gives its place and reservation back.
            registry.streams.insert(
                ingest_id.clone(),
                IngestStream::Completed(CompletedStream {
                    start_key: stream.start_key,
                    opened_at: stream.opened_at,
                    response: response.clone(),
                    committed_content_hash: content_hash,
                }),
            );
            hold_completed(&mut registry, ingest_id);
        }
        Ok(Ok(response))
    }

    /// Drop the caller's unfinished pick on withdrawal or a refusal before staging.
    /// A committed file or an unrelated run remains intact. Report spool deletion errors.
    pub(crate) async fn discard_pick(
        &self,
        session: SessionId,
        id: &ClientUuid,
        caller: &CallOrigin,
        expected: Option<&NonEmptyText>,
    ) -> Result<(), ArtifactError> {
        let key = StartKey {
            session,
            caller: caller.clone(),
            id: id.clone(),
        };
        let _start_hold = self.start_key_lock.acquire(key.clone()).await;
        let Some(ingest_id) = self
            .lock_registry()
            .start_keys
            .get(&key)
            .filter(|record| {
                record.run_id.is_none()
                    && expected.is_none_or(|handle| handle.as_str() == record.ingest_id)
            })
            .map(|record| record.ingest_id.clone())
        else {
            return Ok(());
        };
        let _stream_hold = self.stream_lock.acquire(ingest_id.clone()).await;
        let removed = {
            let mut registry = self.lock_registry();
            if !matches!(
                registry.streams.get(&ingest_id),
                Some(IngestStream::Open(_))
            ) {
                return Ok(());
            }
            registry.remove(&ingest_id)
        };
        if let Some(stream) = removed {
            delete_spool_of(stream).await?;
        }
        Ok(())
    }

    /// One pass of the reaper: ends every stream past its lifetime, open or completed, releasing
    /// what it held, and deletes every spool no stream holds that has gone unwritten past its time
    /// to live, its blocking work measured on the meter of the metered run whose task calls, if
    /// any. Answers the artifacts it examined: each stream the registry held and each entry of the
    /// spool folder. Fails with the one failure, or every failure together, once the rest are done.
    pub async fn reap(&self) -> Result<u64, SettleFailures<ArtifactError>> {
        let (streams_examined, expired_ids): (usize, Vec<String>) = {
            let _ledger_hold = self.pipeline.admission.hold_still().await;
            let now = self.clock.now();
            let registry = self.lock_registry();
            let expired_ids = registry
                .streams
                .iter()
                .filter(|(_, stream)| is_past_lifetime(now, stream.opened_at()))
                .map(|(ingest_id, _)| ingest_id.clone())
                .collect();
            (registry.streams.len(), expired_ids)
        };
        let mut examined = u64::try_from(streams_examined).expect("a stream count fits in u64");
        let mut outcomes = Vec::with_capacity(expired_ids.len() + 1);
        for ingest_id in expired_ids {
            let _stream_hold = self.stream_lock.acquire(ingest_id.clone()).await;
            // A call holding the stream may have ended it while this pass waited.
            let removed = {
                let mut registry = self.lock_registry();
                let is_expired = registry
                    .streams
                    .get(&ingest_id)
                    .is_some_and(|stream| is_past_lifetime(self.clock.now(), stream.opened_at()));
                if is_expired {
                    registry.remove(&ingest_id)
                } else {
                    None
                }
            };
            if let Some(spool_path) = removed.and_then(spool_of) {
                let deleted = run_blocking(move || remove_spool(&spool_path)).await;
                outcomes.push(
                    deleted
                        .map_err(io::Error::other)
                        .and_then(|removed| removed)
                        .map_err(ArtifactError::Disk),
                );
            }
        }
        match self.reap_abandoned_spools().await {
            Ok((spools_examined, failures)) => {
                examined = examined.saturating_add(spools_examined);
                outcomes.extend(failures.into_iter().map(|failure| Err(failure.into())));
            }
            Err(interrupted) => outcomes.push(Err(interrupted.into())),
        }
        settle_all(outcomes, "reaping the ingest streams").map(|_| examined)
    }

    // The stream `ingest_id` names, or why there is none to go on with.
    fn held_stream<'registry>(
        &self,
        registry: &'registry mut Registry,
        ingest_id: &str,
        caller: &CallOrigin,
    ) -> Result<&'registry mut IngestStream, StreamGone> {
        let stream = registry
            .streams
            .get_mut(ingest_id)
            .filter(|stream| &stream.start_key().caller == caller)
            .ok_or(StreamGone::Unknown)?;
        if is_past_lifetime(self.clock.now(), stream.opened_at()) {
            return Err(StreamGone::Expired);
        }
        Ok(stream)
    }

    // The failure for a stream that is gone, ending one past its lifetime or whose state was lost
    // first.
    async fn refuse_gone(&self, ingest_id: &str, gone: StreamGone) -> ArtifactError {
        match gone {
            StreamGone::Unknown => {
                ingest_stream_invalid(ingest_id, IngestStreamInvalidReason::UnknownStream).into()
            }
            StreamGone::Expired => {
                let expired =
                    ingest_stream_invalid(ingest_id, IngestStreamInvalidReason::LifetimeExpired);
                self.end_with(ingest_id, expired.into()).await
            }
            StreamGone::WriteDropped => {
                self.end_with(ingest_id, ArtifactError::StreamWriteDropped)
                    .await
            }
        }
    }

    // Ends the stream, which releases its place and reservation and deletes its spool, and
    // answers `failure` with any failure of that deletion beside it.
    async fn end_with(&self, ingest_id: &str, failure: ArtifactError) -> ArtifactError {
        let removed = self.lock_registry().remove(ingest_id);
        let Some(stream) = removed else {
            return failure;
        };
        let cleanup_failures = delete_spool_of(stream).await.err().into_iter().collect();
        failure.with_cleanup_failures(cleanup_failures, "ending the ingest stream")
    }

    // Deletes every spool no stream holds that has gone unwritten past its time to live, and
    // answers the spool folder's entries it examined and each failure it met.
    async fn reap_abandoned_spools(&self) -> Result<(u64, Vec<io::Error>), JoinError> {
        let held_ids: HashSet<String> = self.lock_registry().streams.keys().cloned().collect();
        let spool_folder = self.pipeline.admission.spool_folder().to_owned();
        let Some(reap_before) = self.clock.now().checked_sub(ABANDONED_SPOOL_TTL) else {
            return Ok((0, Vec::new()));
        };
        run_blocking(move || remove_abandoned_spools(&spool_folder, &held_ids, reap_before)).await
    }

    fn lock_registry(&self) -> MutexGuard<'_, Registry> {
        // Each change to the registry is one insert or removal, which no panic leaves half done.
        lock(&self.registry)
    }
}

impl IngestStream {
    fn opened_at(&self) -> SystemTime {
        match self {
            Self::Open(stream) => stream.opened_at,
            Self::Completed(stream) => stream.opened_at,
        }
    }

    fn start_key(&self) -> &StartKey {
        match self {
            Self::Open(stream) => &stream.start_key,
            Self::Completed(stream) => &stream.start_key,
        }
    }
}

impl Registry {
    // Forgets the stream, and its start key with it.
    fn remove(&mut self, ingest_id: &str) -> Option<IngestStream> {
        let stream = self.streams.remove(ingest_id)?;
        self.start_keys.remove(stream.start_key());
        Some(stream)
    }
}

impl ChunkOutcome {
    fn reply(
        self,
        ingest_id: NonEmptyText,
        received_bytes: u64,
        file_name: &str,
        declared_size_bytes: u64,
    ) -> Result<ArtifactIngestWriteResponse, ArtifactError> {
        Err(match self {
            ChunkOutcome::Appended | ChunkOutcome::ResentLast => {
                return Ok(ArtifactIngestWriteResponse {
                    ingest_id,
                    received_bytes: SafeInt::new(received_bytes)
                        .expect("a stream holds no more than its declared safe size"),
                });
            }
            ChunkOutcome::SequenceBroken => ingest_stream_invalid(
                ingest_id.as_str(),
                IngestStreamInvalidReason::SequenceBroken,
            )
            .into(),
            ChunkOutcome::PastDeclared => {
                artifact_too_large_past_declared(file_name, declared_size_bytes).into()
            }
            ChunkOutcome::Failed(failure) => failure.into(),
        })
    }
}

// Decides what one chunk does to its stream and, when it extends it, appends, hashes and checks it.
fn write_chunk(
    mut progress: StreamProgress,
    spool_path: &Path,
    declared_size_bytes: u64,
    sequence_number: u64,
    chunk: &ByteBuffer,
) -> (StreamProgress, ChunkOutcome) {
    let chunk_digest: [u8; 32] = Sha256::digest(chunk).into();
    let is_resend_of_last = progress.next_sequence_number.checked_sub(1) == Some(sequence_number)
        && progress.last_chunk_digest == Some(chunk_digest);
    if is_resend_of_last {
        return (progress, ChunkOutcome::ResentLast);
    }
    if sequence_number != progress.next_sequence_number {
        return (progress, ChunkOutcome::SequenceBroken);
    }
    let chunk_bytes = u64::try_from(chunk.len()).expect("a chunk's length fits in u64");
    if progress.received_bytes + chunk_bytes > declared_size_bytes {
        return (progress, ChunkOutcome::PastDeclared);
    }
    let appended = std::fs::OpenOptions::new()
        .append(true)
        .open(spool_path)
        .and_then(|mut spool| spool.write_all(chunk));
    if let Err(failure) = appended {
        return (progress, ChunkOutcome::Failed(failure));
    }
    progress.content_hash.update(chunk);
    progress.utf8.feed(chunk);
    keep_leading_bytes(&mut progress.leading_bytes, chunk);
    progress.received_bytes += chunk_bytes;
    progress.next_sequence_number += 1;
    progress.last_chunk_digest = Some(chunk_digest);
    (progress, ChunkOutcome::Appended)
}

// Whether a stream opened at `opened_at` has outlived its lifetime at `now`; a clock set back
// keeps it alive.
fn is_past_lifetime(now: SystemTime, opened_at: SystemTime) -> bool {
    now.duration_since(opened_at)
        .is_ok_and(|age| age > MAX_INGEST_STREAM_LIFETIME)
}

// Notes a completed stream, letting the oldest completed one go past the count held.
fn hold_completed(registry: &mut Registry, ingest_id: String) {
    registry.completed_ids.push_back(ingest_id);
    if registry.completed_ids.len() <= MAX_HELD_COMPLETIONS {
        return;
    }
    let Some(oldest_id) = registry.completed_ids.pop_front() else {
        return;
    };
    // Gone already when the reaper or a call ended it; never an open stream, whose id is fresh.
    if matches!(
        registry.streams.get(&oldest_id),
        Some(IngestStream::Completed(_))
    ) {
        registry.remove(&oldest_id);
    }
}

// Deletes an ended stream's spool, once its place and reservation are given back.
async fn delete_spool_of(stream: IngestStream) -> Result<(), io::Error> {
    let Some(spool_path) = spool_of(stream) else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || remove_spool(&spool_path))
        .await
        .map_err(io::Error::other)?
}

// The spool an ended stream leaves behind; a completed stream's spool moved into the store.
fn spool_of(stream: IngestStream) -> Option<PathBuf> {
    match stream {
        IngestStream::Open(stream) => Some(stream.spool_path),
        IngestStream::Completed(_) => None,
    }
}

// Deletes a spool, one already gone counting as deleted.
fn remove_spool(spool_path: &Path) -> io::Result<()> {
    std::fs::remove_file(spool_path).none_if_missing().map(drop)
}

// Removes each spool in `spool_folder` that `held_ids` does not name and that was last written
// before `reap_before`, and answers the entries it examined and each failure; one its stream
// removed while this pass looked is skipped.
fn remove_abandoned_spools(
    spool_folder: &Path,
    held_ids: &HashSet<String>,
    reap_before: SystemTime,
) -> (u64, Vec<io::Error>) {
    let entries = match std::fs::read_dir(spool_folder).none_if_missing() {
        Ok(Some(entries)) => entries,
        Ok(None) => return (0, Vec::new()),
        Err(failure) => return (0, vec![failure]),
    };
    let mut examined = 0_u64;
    let mut failures = Vec::new();
    for entry in entries {
        examined += 1;
        let removal = entry.and_then(|entry| {
            if held_ids.contains(entry.file_name().to_string_lossy().as_ref())
                || entry.metadata()?.modified()? >= reap_before
            {
                return Ok(());
            }
            std::fs::remove_file(entry.path())
        });
        if let Err(failure) = removal.none_if_missing() {
            failures.push(failure);
        }
    }
    (examined, failures)
}

// An ingest id as the wire carries it.
fn ingest_id_text(ingest_id: &str) -> NonEmptyText {
    NonEmptyText::new(ingest_id.to_owned()).expect("a minted ingest id is never empty")
}

#[cfg(test)]
mod tests;
