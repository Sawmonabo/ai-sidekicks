//! The daemon's own ingest of bytes it reads itself, a local file or a tool server's resource: the
//! same admission, validation and store a client's stream runs, with the bytes copied straight into
//! a spool rather than sent in chunks.

use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::BoundedText;

use super::{ArtifactIngestService, SPOOL_FILE_MODE, remove_spool};
use crate::id::mint_artifact_id;
use crate::ingest::limits::COPY_BUFFER_BYTES;
use crate::manifest_write::{
    PublishedManifest, check_artifact_owner, manifest_created_at, write_published_manifest,
};
use crate::payload_store::ContentHash;
use crate::refusals::ArtifactError;
use crate::validation::{
    SpooledPayload, Utf8Check, attachment_metadata, keep_leading_bytes, normalize_file_name,
    validate_and_store,
};

/// What the daemon's own ingest came to, short of a fault of the daemon.
pub(crate) enum InProcessIngest<Refusal> {
    /// The bytes are stored and their manifest written.
    Stored(IngestedCopy),
    /// The source failed to read, with its own failure; nothing was stored.
    SourceFailed(io::Error),
    /// The source held more bytes than it had when the ingest began; nothing was stored.
    SourceGrew,
    /// The caller's check refused what the pipeline read of the bytes; nothing was kept.
    Refused(Refusal),
}

/// One stored copy: the artifact, the name it is stored under, the media type the pipeline read
/// from its bytes, and the size measured as they were copied.
pub(crate) struct IngestedCopy {
    /// The new artifact.
    pub(crate) artifact_id: ArtifactId,
    /// The name the manifest keeps.
    pub(crate) file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// The media type read from the bytes.
    pub(crate) media_type: String,
    /// The bytes copied.
    pub(crate) size_bytes: u64,
}

/// What the copy into the spool came to.
enum Spooled {
    /// Every byte of the source, with what was counted as it was written.
    Whole {
        content_hash: ContentHash,
        leading_bytes: Vec<u8>,
        is_utf8: bool,
        size_bytes: u64,
    },
    /// The source failed to read.
    SourceFailed(io::Error),
    /// The source held more than `size_bytes`.
    SourceGrew,
}

impl ArtifactIngestService {
    /// Copies `size_bytes` from `source` into `session_id`'s artifacts under `file_name`, through
    /// the uploads' one admission and the pipeline a stream's completion runs. `refuse` is asked,
    /// with the media type read from the bytes and their size, before any manifest is written; a
    /// refusal keeps nothing. Fails with `session.notFound`, with the admission's refusals,
    /// `artifact.tooLarge` and `artifact.ingest.capacityExhausted`, and with a fault of the
    /// spool, the store or the manifest's write.
    pub(crate) async fn ingest_in_process<Refusal>(
        &self,
        session_id: SessionId,
        file_name: &str,
        marks: Option<serde_json::Value>,
        size_bytes: u64,
        source: Box<dyn Read + Send>,
        refuse: impl FnOnce(&str, u64) -> Option<Refusal> + Send,
    ) -> Result<InProcessIngest<Refusal>, ArtifactError>
    where
        Refusal: Send,
    {
        check_artifact_owner(&self.reads, session_id, None).await?;
        // A mark label contains the page's path, never a source file path.
        let file_name = if marks.is_some() {
            BoundedText::new(
                sidekicks_std::text_cut::cut_to_code_points(file_name, FILE_PATH_MAX_LEN)
                    .to_owned(),
            )
            .expect("a mark label is not empty")
        } else {
            normalize_file_name(file_name)
        };
        // Held until the copy is stored or refused, which gives its place and room back.
        let _upload = self
            .admission
            .admit(size_bytes, Some(file_name.as_str()))
            .await?;
        let spool_path = self
            .admission
            .spool_folder()
            .join(mint_uuid_v7().to_string());
        let copied_path = spool_path.clone();
        let spooled =
            tokio::task::spawn_blocking(move || spool_source(source, &copied_path, size_bytes))
                .await;
        let (content_hash, leading_bytes, is_utf8, copied_bytes) = match spooled {
            Ok(Ok(Spooled::Whole {
                content_hash,
                leading_bytes,
                is_utf8,
                size_bytes,
            })) => (content_hash, leading_bytes, is_utf8, size_bytes),
            Ok(Ok(Spooled::SourceFailed(failure))) => {
                return discard_spool(spool_path, InProcessIngest::SourceFailed(failure)).await;
            }
            Ok(Ok(Spooled::SourceGrew)) => {
                return discard_spool(spool_path, InProcessIngest::SourceGrew).await;
            }
            Ok(Err(failure)) => {
                return Err(fail_with_spool_discarded(spool_path, failure.into()).await);
            }
            Err(interrupted) => {
                return Err(fail_with_spool_discarded(spool_path, interrupted.into()).await);
            }
        };
        let artifact_id = mint_artifact_id();
        let manifest = PublishedManifest {
            artifact_id,
            session_id,
            run_id: None,
            created_by: None,
            client_idempotency_key: None,
            artifact_type: ArtifactType::File,
            content_hash: content_hash.clone(),
            size_bytes: SafeInt::new(copied_bytes)
                .expect("an admitted copy is no larger than the free disk, a safe size"),
            media_type: String::new(),
            natural_size: None,
            metadata: attachment_metadata(&file_name, marks),
            workspace_path: None,
            plan_id: None,
            created_at: manifest_created_at(self.clock.as_ref()),
        };
        let payload = SpooledPayload {
            spool_path: spool_path.clone(),
            content_hash: content_hash.clone(),
            leading_bytes,
            is_utf8,
            declared_media_type: None,
        };
        let appender = &self.appender;
        let stored = validate_and_store(&self.payloads, payload, |reading| {
            let refusal = refuse(&reading.media_type, copied_bytes);
            async move {
                if let Some(refusal) = refusal {
                    return Ok(Err(refusal));
                }
                write_published_manifest(
                    appender,
                    PublishedManifest {
                        media_type: reading.media_type,
                        natural_size: reading.natural_size,
                        ..manifest
                    },
                )
                .await
                .map(|_manifest| Ok(()))
            }
        })
        .await;
        let stored = match stored {
            Ok(stored) => stored,
            // A spool the store already took is gone, which its deletion counts as done.
            Err(failure) => return Err(fail_with_spool_discarded(spool_path, failure).await),
        };
        if let Err(refusal) = stored.recorded {
            // The bytes reached the store with no manifest naming them.
            self.payloads
                .reclaim_unreferenced(&self.reads, [content_hash])
                .await;
            return Ok(InProcessIngest::Refused(refusal));
        }
        Ok(InProcessIngest::Stored(IngestedCopy {
            artifact_id,
            file_name,
            media_type: stored.derived_media_type,
            size_bytes: copied_bytes,
        }))
    }
}

// Copies `source` into a new spool at `spool_path`, hashing, checking and keeping the leading
// bytes of each read as the stream's chunks are. Fails only as the spool's own writes do.
fn spool_source(
    mut source: Box<dyn Read + Send>,
    spool_path: &Path,
    size_bytes: u64,
) -> io::Result<Spooled> {
    let mut spool = sidekicks_platforms::create_new_file(spool_path, SPOOL_FILE_MODE)?;
    let mut content_hash = Sha256::new();
    let mut utf8 = Utf8Check::default();
    let mut leading_bytes = Vec::new();
    let mut copied_bytes = 0_u64;
    let mut buffer = vec![0_u8; COPY_BUFFER_BYTES];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(failure) if failure.kind() == io::ErrorKind::Interrupted => continue,
            Err(failure) => return Ok(Spooled::SourceFailed(failure)),
        };
        copied_bytes += u64::try_from(read).expect("a read's length fits in u64");
        if copied_bytes > size_bytes {
            return Ok(Spooled::SourceGrew);
        }
        let chunk = &buffer[..read];
        spool.write_all(chunk)?;
        content_hash.update(chunk);
        utf8.feed(chunk);
        keep_leading_bytes(&mut leading_bytes, chunk);
    }
    Ok(Spooled::Whole {
        content_hash: ContentHash::of_sha256(&content_hash.finalize()),
        leading_bytes,
        is_utf8: utf8.is_utf8(),
        size_bytes: copied_bytes,
    })
}

// Deletes a spool nothing will store and answers `outcome`, or the deletion's failure.
async fn discard_spool<Outcome>(
    spool_path: PathBuf,
    outcome: Outcome,
) -> Result<Outcome, ArtifactError> {
    tokio::task::spawn_blocking(move || remove_spool(&spool_path)).await??;
    Ok(outcome)
}

// `failure`, with the failure of deleting its spool beside it when that failed too.
async fn fail_with_spool_discarded(spool_path: PathBuf, failure: ArtifactError) -> ArtifactError {
    let removal = tokio::task::spawn_blocking(move || remove_spool(&spool_path)).await;
    let cleanup_failures = match removal {
        Ok(Ok(())) => Vec::new(),
        Ok(Err(removal_failure)) => vec![removal_failure],
        Err(interrupted) => vec![io::Error::other(interrupted)],
    };
    failure.with_cleanup_failures(cleanup_failures, "copying into the artifact store")
}
