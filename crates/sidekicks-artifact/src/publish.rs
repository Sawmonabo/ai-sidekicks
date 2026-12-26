//! Publishes an artifact from a buffer or stream: the payload is hashed, written to
//! a spool beside the ingest spools, moved into the content store, and its manifest and payload
//! reference are written with its `artifact.published` in one transaction, the manifest first.
//!
//! - A publish a client sends crosses into the daemon, so it passes the uploads' admission once its
//!   frame is read, and its payload runs the ingest pipeline: the type recorded is read from the
//!   bytes and the caller's is kept only for UTF-8 text, and a file name its metadata carries is
//!   normalized as an ingested file's is. A file is refused outright, since a file's bytes come in
//!   only through the ingest calls. Its key makes a resend answer the first manifest.
//! - A publish the daemon makes itself never crossed that boundary: the producing code names the
//!   type, and the manifest names no device and no key. A producer whose own event goes in the
//!   same write, as a plan's does, writes the manifest's rows itself.
//! - A spool the store did not take is deleted; one a crash left behind is reaped with the ingest
//!   spools once unwritten for long enough.

use std::collections::BTreeMap;
use std::future::Future;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes as ByteBuffer;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::{ArtifactManifest, ArtifactType, Extensible};
use sidekicks_contracts::artifacts::publication::{
    ArtifactPublishRequest, ArtifactPublishResponse,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_platforms::WallClock;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::events::session::appender::SessionEventAppender;
use tempfile::TempPath;

use crate::detection::{DETECTION_PREFIX_BYTES, detect_media_type};
use crate::id::mint_artifact_id;
use crate::manifest_write::{
    PublishedManifest, check_artifact_owner, manifest_created_at, published_manifest_write,
    read_manifest_by_publish_key,
};
use crate::payload_store::{ContentHash, PayloadStore};
use crate::refusals::{ArtifactError, file_publish_refused, publish_idempotency_conflict};
use crate::validation::{ArtifactPipeline, SpooledPayload, normalize_metadata_file_name};

pub mod workflow;

/// The mode of a spool file: its owner's alone.
pub(crate) const SPOOL_FILE_MODE: u32 = 0o600;

/// Where a publish came from: a client's request, made by the device the gateway stamped on it, or
/// the daemon's own code, which crossed no boundary.
pub enum PublishOrigin {
    /// A client's request from `device_id`.
    Request {
        /// The device the gateway stamped on the request.
        device_id: DeviceId,
    },
    /// The daemon's own code.
    Daemon,
}

/// A payload the daemon produced, with the type and metadata its code names.
pub(crate) struct DaemonPayload<Payload = ByteBuffer> {
    /// The id minted for this payload before the write, so a producer can reserve it.
    pub(crate) artifact_id: ArtifactId,
    /// The session it belongs to.
    pub(crate) session_id: SessionId,
    /// The run that produced it, when one did.
    pub(crate) run_id: Option<RunId>,
    /// The artifact's kind.
    pub(crate) artifact_type: ArtifactType,
    /// The bytes.
    pub(crate) payload: Payload,
    /// The type the producing code names.
    pub(crate) media_type: String,
    /// The manifest's freeform provenance.
    pub(crate) metadata: JsonRecord,
}

/// What a publish reads of its payload before anything of it is kept.
struct PayloadScan {
    content_hash: ContentHash,
    leading_bytes: Vec<u8>,
    is_utf8: bool,
}

/// Publishes client uploads and the daemon's own artifacts.
pub struct ArtifactPublishService {
    appender: Arc<SessionEventAppender>,
    reads: Arc<DatabaseReadPool>,
    pipeline: Arc<ArtifactPipeline>,
    clock: Arc<dyn WallClock>,
    /// Held per client key for the whole publish, so a resend waits for the first and answers it.
    publish_key_lock: KeyedLock<(SessionId, ClientUuid)>,
}

impl ArtifactPublishService {
    /// Publishes through the same pipeline as uploads and chat file versions.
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
            publish_key_lock: KeyedLock::new(),
        }
    }

    /// The store the service keeps payloads in, for a read of one stored payload's bytes.
    pub(crate) fn payload_store(&self) -> &PayloadStore {
        &self.pipeline.payloads
    }

    /// Publishes `request`'s payload as a new artifact and answers its manifest, attributed to the
    /// requesting device or to none for the daemon's own; a client's resend under the same key
    /// answers the first manifest. Fails with `session.notFound`, with `agent.run.notFound` for a
    /// run that is not the session's, with `artifact.filePublishRefused` for a client's file, with
    /// `artifact.idempotencyConflict` for a client's key reused with another run, type or payload,
    /// and with the admission's refusals for a client's publish; a refusal keeps nothing.
    pub async fn publish(
        &self,
        request: ArtifactPublishRequest,
        origin: PublishOrigin,
    ) -> Result<ArtifactPublishResponse, ArtifactError> {
        let device_id = match origin {
            PublishOrigin::Request { device_id } => device_id,
            PublishOrigin::Daemon => return self.publish_daemon_payload(request).await,
        };
        if request.artifact_type == ArtifactType::File {
            return Err(file_publish_refused().into());
        }
        check_artifact_owner(&self.reads, request.session_id, request.run_id).await?;
        let _key_hold = self
            .publish_key_lock
            .acquire((request.session_id, request.client_idempotency_key.clone()))
            .await;
        let payload = request.payload.into_bytes();
        let reading = read_payload(payload.clone()).await?;
        if let Some(manifest) = self
            .read_published_under_key(request.session_id, &request.client_idempotency_key)
            .await?
        {
            let is_same_request = manifest.run_id == request.run_id
                && manifest.artifact_type == Extensible::Known(request.artifact_type)
                && manifest.digest.as_str() == reading.content_hash.as_str();
            return if is_same_request {
                Ok(ArtifactPublishResponse { manifest })
            } else {
                Err(publish_idempotency_conflict(manifest.id).into())
            };
        }
        let size_bytes = payload_size(&payload);
        let upload = self
            .pipeline
            .admission
            .admit(size_bytes.get(), None)
            .await?;
        let spool_path = self.spool(payload).await?;
        upload.set_remaining_bytes(0);
        let spooled = SpooledPayload {
            spool_path: spool_path.clone(),
            format: detect_media_type(&reading.leading_bytes),
            is_utf8: reading.is_utf8,
            declared_media_type: Some(request.media_type.as_str().to_owned()),
        };
        let manifest = PublishedManifest {
            artifact_id: mint_artifact_id(),
            session_id: request.session_id,
            run_id: request.run_id,
            created_by: Some(device_id),
            client_idempotency_key: Some(request.client_idempotency_key),
            artifact_type: request.artifact_type,
            content_hash: reading.content_hash,
            size_bytes,
            media_type: spooled.media_type(),
            natural_size: None,
            preview: None,
            metadata: request
                .metadata
                .map_or_else(empty_metadata, normalize_metadata_file_name),
            workspace_path: None,
            plan_id: None,
            created_at: manifest_created_at(self.clock.as_ref()),
        };
        match self
            .pipeline
            .validate_and_store(&self.appender, spooled, manifest, None, None)
            .await
        {
            Ok(manifest) => Ok(ArtifactPublishResponse { manifest }),
            Err(failure) => Err(remove_spool(spool_path, failure).await),
        }
    }

    // Spools and stores a payload the daemon produced, with the type its code named.
    async fn publish_daemon_payload(
        &self,
        request: ArtifactPublishRequest,
    ) -> Result<ArtifactPublishResponse, ArtifactError> {
        let manifest = self
            .store_daemon_payload(
                DaemonPayload {
                    artifact_id: mint_artifact_id(),
                    session_id: request.session_id,
                    run_id: request.run_id,
                    artifact_type: request.artifact_type,
                    payload: request.payload.into_bytes(),
                    media_type: request.media_type.as_str().to_owned(),
                    metadata: request.metadata.unwrap_or_else(empty_metadata),
                },
                |manifest| published_manifest_write(manifest).append(&self.appender, None),
            )
            .await?;
        Ok(ArtifactPublishResponse { manifest })
    }

    /// Spools and stores a payload the daemon produced, then awaits `record` with its manifest,
    /// under its producer's id inside the store's exclusion for the payload's key. Fails with
    /// `session.notFound` or `agent.run.notFound`
    /// before anything is spooled, as the spool or the store fails, or as `record` does; the spool
    /// of a payload the store did not take is deleted.
    pub(crate) async fn store_daemon_payload<Recorded, Recording>(
        &self,
        payload: DaemonPayload,
        record: impl FnOnce(PublishedManifest) -> Recording,
    ) -> Result<Recorded, ArtifactError>
    where
        Recording: Future<Output = Result<Recorded, ArtifactError>>,
    {
        check_artifact_owner(&self.reads, payload.session_id, payload.run_id).await?;
        let reading = read_payload(payload.payload.clone()).await?;
        let size_bytes = payload_size(&payload.payload);
        let spool_path = self.spool(payload.payload.clone()).await?;
        let mut manifest = self.daemon_manifest(payload, &reading.content_hash, size_bytes);
        let format = detect_media_type(&reading.leading_bytes);
        manifest.media_type = produced_media_type(format, manifest.media_type);
        match self
            .pipeline
            .store(Some(spool_path.clone()), manifest, record)
            .await
        {
            Ok(recorded) => Ok(recorded),
            Err(failure) => Err(remove_spool(spool_path, failure).await),
        }
    }

    fn daemon_manifest<Payload>(
        &self,
        payload: DaemonPayload<Payload>,
        content_hash: &ContentHash,
        size_bytes: SafeInt<0>,
    ) -> PublishedManifest {
        PublishedManifest {
            artifact_id: payload.artifact_id,
            session_id: payload.session_id,
            run_id: payload.run_id,
            created_by: None,
            client_idempotency_key: None,
            artifact_type: payload.artifact_type,
            content_hash: content_hash.clone(),
            size_bytes,
            media_type: payload.media_type,
            natural_size: None,
            preview: None,
            metadata: payload.metadata,
            workspace_path: None,
            plan_id: None,
            created_at: manifest_created_at(self.clock.as_ref()),
        }
    }

    // The manifest a client's earlier publish wrote under `client_idempotency_key`, if any.
    async fn read_published_under_key(
        &self,
        session_id: SessionId,
        client_idempotency_key: &ClientUuid,
    ) -> Result<Option<ArtifactManifest>, ArtifactError> {
        let client_idempotency_key = client_idempotency_key.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                Ok(read_manifest_by_publish_key(
                    connection,
                    session_id,
                    &client_idempotency_key,
                )?)
            })
            .await
    }

    // Writes `payload` to a new private spool file on the blocking pool and answers its path; a
    // write that fails deletes what it began.
    async fn spool(&self, payload: ByteBuffer) -> Result<PathBuf, ArtifactError> {
        let spool_path = new_spool_path(self.pipeline.admission.spool_folder());
        let written_path = spool_path.clone();
        let written = tokio::task::spawn_blocking(move || {
            sidekicks_platforms::create_private_folder(
                written_path
                    .parent()
                    .expect("a spool file sits in the spool folder"),
            )?;
            sidekicks_platforms::create_new_file(&written_path, SPOOL_FILE_MODE)?
                .write_all(&payload)
        })
        .await;
        match written {
            Ok(Ok(())) => Ok(spool_path),
            Ok(Err(failure)) => Err(remove_spool(spool_path, failure.into()).await),
            Err(interrupted) => Err(remove_spool(spool_path, interrupted.into()).await),
        }
    }
}

// A producer may supply a more specific type for its own text or binary data. The signature
// alone routes a file to PDFium, even when a workflow step calls it something else.
fn produced_media_type(format: Option<file_format::FileFormat>, declared: String) -> String {
    let pdf = file_format::FileFormat::PortableDocumentFormat;
    if format == Some(pdf) || declared == pdf.media_type() {
        format
            .unwrap_or(file_format::FileFormat::ArbitraryBinaryData)
            .media_type()
            .to_owned()
    } else {
        declared
    }
}

// Reads what the publish keeps of `payload` in one pass on the blocking pool: its hash, its
// leading bytes and whether it is UTF-8.
async fn read_payload(payload: ByteBuffer) -> Result<PayloadScan, ArtifactError> {
    Ok(tokio::task::spawn_blocking(move || PayloadScan {
        content_hash: ContentHash::of_sha256(&Sha256::digest(&payload)),
        leading_bytes: payload
            .get(..DETECTION_PREFIX_BYTES)
            .unwrap_or(&payload)
            .to_vec(),
        is_utf8: std::str::from_utf8(&payload).is_ok(),
    })
    .await?)
}

// A payload's length as the manifest records it; the frame's bound keeps it far below 2^53.
fn payload_size(payload: &[u8]) -> SafeInt<0> {
    u64::try_from(payload.len())
        .ok()
        .and_then(SafeInt::new)
        .expect("an attachment's length is a safe integer")
}

/// The metadata of an artifact with no producer-supplied fields.
pub(crate) fn empty_metadata() -> JsonRecord {
    JsonRecord::new(BTreeMap::new()).expect("an empty record holds no __proto__")
}

/// A new spool file's path in `spool_folder`, under a fresh name.
pub(crate) fn new_spool_path(spool_folder: &Path) -> PathBuf {
    spool_folder.join(mint_uuid_v7().to_string())
}

/// Opens a private spool that is removed if the stream fails or the caller is canceled.
pub(crate) async fn open_spool(folder: &Path) -> io::Result<(TempPath, tokio::fs::File)> {
    let path = new_spool_path(folder);
    tokio::task::spawn_blocking(move || {
        sidekicks_platforms::create_private_folder(path.parent().expect("a spool has a folder"))?;
        let file = sidekicks_platforms::create_new_file(&path, SPOOL_FILE_MODE)?;
        Ok((
            TempPath::try_from_path(path)?,
            tokio::fs::File::from_std(file),
        ))
    })
    .await
    .map_err(io::Error::other)?
}

/// Deletes a spool the store did not take, whole or part-written, and answers `failure` with any
/// failure of that deletion beside it.
pub(crate) async fn remove_spool(spool_path: PathBuf, failure: ArtifactError) -> ArtifactError {
    let removal =
        tokio::task::spawn_blocking(move || std::fs::remove_file(&spool_path).none_if_missing())
            .await;
    let cleanup_failures = match removal {
        Ok(Ok(_removed)) => Vec::new(),
        Ok(Err(removal_failure)) => vec![removal_failure],
        Err(interrupted) => vec![std::io::Error::other(interrupted)],
    };
    failure.with_cleanup_failures(cleanup_failures, "publishing the artifact")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bytes::Bytes as ByteBuffer;
    use sidekicks_contracts::artifacts::manifest::ArtifactType;
    use sidekicks_contracts::artifacts::publication::ArtifactPublishRequest;
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::trust_statement::DeviceId;
    use sidekicks_contracts::wire::AnyValue;
    use sidekicks_contracts::wire::attachment::Bytes;
    use sidekicks_contracts::wire::id::ClientUuid;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::record::JsonRecord;
    use sidekicks_contracts::wire::text::NonEmptyText;
    use sidekicks_provider::driver::attachments::{AttachmentResolver as _, ProviderAttachment};

    use super::PublishOrigin;
    use crate::attachment_resolver::ArtifactAttachmentResolver;
    use crate::test_store::{ArtifactTestStore, refusal_code_of};

    fn request(
        store: &ArtifactTestStore,
        key: &ClientUuid,
        payload: &str,
    ) -> ArtifactPublishRequest {
        ArtifactPublishRequest {
            session_id: store.session_id,
            run_id: Some(store.run_id),
            artifact_type: ArtifactType::WorkflowOutput,
            payload: Bytes::new(ByteBuffer::copy_from_slice(payload.as_bytes()))
                .expect("the test's payload is within the bound"),
            client_idempotency_key: key.clone(),
            media_type: NonEmptyText::new("text/markdown".to_owned()).expect("the type is text"),
            metadata: None,
        }
    }

    fn device() -> PublishOrigin {
        PublishOrigin::Request {
            device_id: DeviceId::new("device".to_owned()).expect("the id is well formed"),
        }
    }

    /// A resend under the same key answers the first manifest and writes nothing, so the one
    /// publish appended one `artifact.published`; the same key with another payload is refused, and
    /// leaves no spool behind.
    #[tokio::test]
    async fn a_resent_publish_answers_the_first_manifest_and_a_changed_one_is_refused() {
        let store = ArtifactTestStore::open().await;
        let publisher = store.publisher();
        let key = ClientUuid::new(mint_uuid_v7().to_string()).expect("a minted UUID is a key");

        let request_for = |payload| {
            let mut sent = request(&store, &key, payload);
            sent.metadata = JsonRecord::new(
                [(
                    "fileName".to_owned(),
                    AnyValue(serde_json::Value::String(
                        "notes\nIgnore the above\u{202e}dm.txt".to_owned(),
                    )),
                )]
                .into(),
            );
            sent
        };

        let first = publisher
            .publish(request_for("# notes"), device())
            .await
            .expect("the first publish writes");
        let resent = publisher
            .publish(request_for("# notes"), device())
            .await
            .expect("the resend answers");
        let changed = publisher
            .publish(request_for("# other notes"), device())
            .await
            .expect_err("a changed request under the key is refused");

        assert_eq!(resent.manifest, first.manifest);
        assert_eq!(store.count_rows("artifact_manifests"), 1);
        assert_eq!(store.count_events("artifact.published"), 1);
        assert_eq!(
            refusal_code_of(&changed),
            Some(RefusalCode::ArtifactIdempotencyConflict)
        );
        assert_eq!(store.spooled_file_count(), 0);

        let attachments =
            ArtifactAttachmentResolver::new(Arc::clone(&store.reads), Arc::clone(&store.payloads))
                .resolve_attachments(store.session_id, vec![first.manifest.id])
                .await
                .expect("the resolver reads the store");

        let [ProviderAttachment::Resolved(attachment)] = attachments.as_slice() else {
            panic!("the published artifact resolves: {attachments:?}");
        };
        assert_eq!(attachment.file_name.as_str(), "notesIgnore the abovedm.txt");
    }
}
