//! Save a chosen original, independently of the rendered preview and the live workspace file.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::operations::{ArtifactExportRequest, ArtifactExportResponse};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{CopyAccess, HeldFolder, PathRules, file_mode_of, real_path};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_std::file::clone_open_file::clone_bytes;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::text_column;
use tokio_util::sync::CancellationToken;

use crate::chat_file_versions::FOLDER_MEDIA_TYPE;
use crate::payload_store::{ContentHash, PayloadStore};
use crate::refusals::{ArtifactError, artifact_not_found};

/// Original manifests available to session ?1, including every version from another chat
/// sharing its folder. Keep the two arms disjoint for both full and single-file exports.
pub const SESSION_ORIGINALS_SQL: &str = "SELECT * FROM artifact_manifests
 WHERE session_id = ?1 AND first_page_of IS NULL
 UNION ALL
 SELECT manifests.* FROM managed_folder_holds AS hold
 JOIN artifact_manifests AS manifests ON manifests.repo_mount_id = hold.repo_mount_id
 WHERE hold.session_id = ?1 AND manifests.session_id <> ?1
   AND manifests.workspace_path IS NOT NULL AND manifests.first_page_of IS NULL";

// An unsent picture can still be replaced by a covered copy. Do not grant export of its bytes.
static ORIGINAL_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT original.content_hash, original.size_bytes
           FROM ({SESSION_ORIGINALS_SQL}) AS original
           JOIN artifact_payload_refs AS refs ON refs.manifest_id = original.id
          WHERE original.id = ?2 AND refs.media_type <> ?3
            AND refs.storage_path = original.content_hash AND refs.size_bytes = original.size_bytes
            AND (refs.pixel_width IS NULL OR NOT EXISTS (
                SELECT 1 FROM session_staged_attachments
                 WHERE session_id = original.session_id AND artifact_id = original.id
            ))"
    )
});

/// Write only the selected manifest's original bytes. Refuse expired references and fail
/// closed on cancellation, a displaced destination, a corrupt object or a storage error.
pub async fn export_artifact(
    reads: &DatabaseReadPool,
    payloads: Arc<PayloadStore>,
    data_folder: PathBuf,
    request: ArtifactExportRequest,
    cancellation: CancellationToken,
) -> Result<ArtifactExportResponse, HandlerError> {
    let stop = cancellation.clone();
    let result = reads
        .read(ReadLength::Long, move |reader| {
            let original = || exportable_original(reader, request.session_id, request.artifact_id);
            let (hash, size) =
                original()?.ok_or_else(|| artifact_not_found(request.artifact_id, None))?;
            let destination = Path::new(request.file_path.as_str());
            publish(
                destination,
                &data_folder,
                |file| {
                    if !payloads.copy_verified(&hash, size, file, || stop.is_cancelled())? {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    Ok(())
                },
                || {
                    // No transaction spans the copy. Check the session and reference again after
                    // flushing, including a hand-off withdrawal or loss of a shared folder hold.
                    if original().map_err(io::Error::other)? != Some((hash.clone(), size)) {
                        return Err(io::ErrorKind::NotFound.into());
                    }
                    if stop.is_cancelled() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    Ok(())
                },
            )?;
            Ok::<_, ArtifactError>(ArtifactExportResponse {
                artifact_id: request.artifact_id,
            })
        })
        .await;
    match result {
        Err(_) if cancellation.is_cancelled() => Err(HandlerError::Canceled),
        result => Ok(result?),
    }
}

/// Resolve the original this viewing session can save on this machine or a linked device.
pub(crate) fn exportable_original(
    reader: &Connection,
    session_id: SessionId,
    artifact_id: ArtifactId,
) -> rusqlite::Result<Option<(ContentHash, u64)>> {
    if !session_exists(reader, &session_id)? {
        return Ok(None);
    }
    reader
        .prepare_cached(&ORIGINAL_SQL)?
        .query_row(
            (
                session_id.text().as_str(),
                artifact_id.text().as_str(),
                FOLDER_MEDIA_TYPE,
            ),
            |row| Ok((text_column(row, 0, ContentHash::from_stored)?, row.get(1)?)),
        )
        .optional()
}

fn publish(
    destination: &Path,
    data_folder: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let Some((directory, name)) = destination.parent().zip(destination.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !destination.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let folder = HeldFolder::open(directory)?;
    let check_destination = || {
        let selected = real_path(directory)?.join(name);
        if PathRules::NATIVE.is_within(&real_path(data_folder)?, &selected) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        folder.require_named_entry(directory)
    };
    check_destination()?;
    let existing = folder.open_isolated_file(directory, Path::new(name))?;
    let replacing = existing.as_ref().map(|(file, _)| file);
    let mode = match replacing {
        Some(file) => {
            if file.metadata()?.permissions().readonly() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            file_mode_of(file)?
        }
        None => folder
            .creation_mode(PathRules::WRITABLE_FILE_MODE)?
            .ok_or(io::ErrorKind::PermissionDenied)?,
    };
    folder
        .copy_file_while(
            destination,
            CopyAccess::Exact { mode, replacing },
            None,
            clone_bytes,
            |file, _| write(file),
            || {
                check()?;
                check_destination()
            },
        )
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::AlreadyExists)?;
    Ok(())
}
