//! One artifact's read: the version in view, picked within its path's group when a chat wrote it,
//! with how many versions the group has, a picture's size, and as much of its payload as the
//! request picks. Chats holding the same managed folder share one history per path.
//! Each manifest names its current owner. A viewer can open the group with any version's id
//! and omit the version to read the newest. A download requires the exact id and version.
//! A plan or any artifact no chat wrote is version 1 of 1.

use std::sync::LazyLock;

use bytes::Bytes as ByteBuffer;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactManifest;
use sidekicks_contracts::artifacts::operations::{
    ArtifactPayloadSelection, ArtifactPdfPreview, ArtifactPictureSize, ArtifactReadDeferred,
    ArtifactReadInline, ArtifactReadRequest, ArtifactReadResponse,
};
use sidekicks_contracts::jsonrpc::framing::MAX_ONE_ATTACHMENT_BYTES;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::attachment::Bytes;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{ComposedText, NonEmptyText};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};

use crate::export::exportable_original;
use crate::manifest_write::{
    MANIFEST_COLUMN_COUNT, MANIFEST_COLUMNS, read_manifest, stored_workspace_path,
};
use crate::payload_store::{ContentHash, PayloadStore};
use crate::refusals::{ArtifactError, artifact_not_found};

// The one version of an artifact no chat wrote.
const ONLY_VERSION: SafeInt<1> = SafeInt::new(1).expect("1 is a safe integer from 1");

// The named manifest's chat folder and path when a chat wrote it; the schema sets the folder
// exactly when it sets the path.
const GROUP_OF_SQL: &str = "SELECT repo_mount_id, workspace_path
  FROM artifact_manifests WHERE id = @artifactId";

// How many versions a path's group holds.
const VERSION_COUNT_SQL: &str = "SELECT MAX(version_number)
  FROM artifact_manifests WHERE repo_mount_id = @repoMountId AND workspace_path = @workspacePath";

// A PDF's first-page picture and its page count; no row for any other artifact.
const PDF_PREVIEW_SQL: &str = "SELECT id, page_count
  FROM artifact_manifests WHERE first_page_of = @artifactId";

/// A reference must name the bytes selected by its manifest, including their length.
pub(crate) const PAYLOAD_MATCH: &str =
    "refs.storage_path = manifests.content_hash AND refs.size_bytes = manifests.size_bytes";

// Steps open the original version directly. A generated page is only for the quick look.
static STEP_ATTACHMENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT manifests.content_hash, manifests.size_bytes, refs.media_type
  FROM artifact_manifests AS manifests
  JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifests.id AND {PAYLOAD_MATCH}
  WHERE manifests.id = @artifactId AND manifests.session_id = @sessionId
    AND manifests.first_page_of IS NULL"
    )
});

static VERSION_SQL: LazyLock<String> = LazyLock::new(|| {
    version_sql(
        "manifests.repo_mount_id = @repoMountId AND manifests.workspace_path = @workspacePath
    AND manifests.version_number = @versionNumber",
    )
});

static ARTIFACT_SQL: LazyLock<String> = LazyLock::new(|| version_sql("manifests.id = @artifactId"));

fn version_sql(predicate: &str) -> String {
    format!(
        "SELECT {MANIFEST_COLUMNS}, refs.storage_path, refs.pixel_width, refs.pixel_height,
       manifests.session_id
  FROM artifact_manifests AS manifests
  JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifests.id AND {PAYLOAD_MATCH}
  WHERE manifests.session_id IS NOT NULL AND {predicate}"
    )
}

/// The version a read lands on, as its rows hold it.
struct StoredVersion {
    manifest: ArtifactManifest,
    workspace_path: Option<ComposedText>,
    content_hash: ContentHash,
    natural_size: Option<ArtifactPictureSize>,
    pdf_preview: Option<ArtifactPdfPreview>,
    version_number: SafeInt<1>,
    version_count: SafeInt<1>,
}

/// Read one version and its selected bytes. An absent version or a download the viewing
/// session can no longer claim returns `artifact.notFound`.
pub async fn read_artifact(
    reads: &DatabaseReadPool,
    payloads: &PayloadStore,
    request: ArtifactReadRequest,
) -> Result<ArtifactReadResponse, ArtifactError> {
    let artifact_id = request.artifact_id;
    let version = request.version;
    let stored = reads
        .read(ReadLength::Short, move |connection| {
            let unavailable = || ArtifactError::from(artifact_not_found(artifact_id, version));
            let mut stored =
                read_version(connection, artifact_id, version)?.ok_or_else(unavailable)?;
            // A group alias can open another version in the viewer. A download can only
            // continue with the exact manifest the viewer selected and still holds.
            if let Some(session_id) = request.export_session_id
                && (stored.manifest.id != artifact_id
                    || Some(stored.version_number) != version
                    || exportable_original(connection, session_id, artifact_id)?
                        != Some((stored.content_hash.clone(), stored.manifest.size.get())))
            {
                return Err(unavailable());
            }
            stored.pdf_preview = read_pdf_preview(connection, &stored.manifest.id)?;
            Ok::<_, ArtifactError>(stored)
        })
        .await?;
    let size = stored.manifest.size.get();
    let window = match request.payload_selection {
        ArtifactPayloadSelection::None {} => None,
        ArtifactPayloadSelection::Whole {} => usize::try_from(size)
            .ok()
            .filter(|length| *length <= MAX_ONE_ATTACHMENT_BYTES)
            .map(|length| (0, length)),
        ArtifactPayloadSelection::Range { offset, length } => {
            let start = offset.get().min(size);
            let length = u64::try_from(length.get())
                .expect("a window's length is at least 1")
                .min(size - start);
            Some((
                start,
                usize::try_from(length).expect("a window is at most one chunk"),
            ))
        }
    };
    let payload_handle =
        NonEmptyText::new(stored.content_hash.to_string()).expect("a content hash is never empty");
    let response = match window {
        None => ArtifactReadResponse::Deferred(ArtifactReadDeferred {
            manifest: stored.manifest,
            workspace_path: stored.workspace_path,
            version_number: stored.version_number,
            version_count: stored.version_count,
            natural_size: stored.natural_size,
            pdf_preview: stored.pdf_preview,
            payload_handle,
            payload: None,
        }),
        Some(window) => {
            let bytes = payloads
                .read_bytes(&stored.content_hash, size, Some(window))
                .await?;
            ArtifactReadResponse::Inline(ArtifactReadInline {
                manifest: stored.manifest,
                workspace_path: stored.workspace_path,
                version_number: stored.version_number,
                version_count: stored.version_count,
                natural_size: stored.natural_size,
                pdf_preview: stored.pdf_preview,
                payload_handle: Some(payload_handle),
                payload: Bytes::new(ByteBuffer::from(bytes))
                    .expect("a window is at most one message's attachment"),
            })
        }
    };
    Ok(response)
}

/// Reads the exact manifest a step references, including for a versioned path. An artifact of
/// another session is unavailable until posted into this session under its own manifest.
pub(crate) async fn read_step_attachment(
    reads: &DatabaseReadPool,
    session_id: SessionId,
    artifact_id: ArtifactId,
) -> Result<(ContentHash, SafeInt<0>, NonEmptyText), ArtifactError> {
    reads
        .read(ReadLength::Short, move |connection| {
            connection
                .prepare_cached(&STEP_ATTACHMENT_SQL)?
                .query_row(
                    named_params! {
                        "@artifactId": artifact_id.text().as_str(),
                        "@sessionId": session_id.text().as_str(),
                    },
                    |row| {
                        Ok((
                            text_column(row, 0, ContentHash::from_stored)?,
                            safe_int_column(row, 1)?,
                            text_column(row, 2, closed_word)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(|| ArtifactError::from(artifact_not_found(artifact_id, None)))
        })
        .await
}

/// Returns the live version count only for a manifest from this exact chat folder and path.
/// Missing or standalone manifests have no group. Unreadable manifests fail the check.
pub fn workspace_version_count(
    connection: &Connection,
    artifact_id: ArtifactId,
    mount: RepoMountId,
    path: &str,
) -> rusqlite::Result<Option<SafeInt<1>>> {
    read_group(connection, artifact_id)
        .optional()?
        .flatten()
        .filter(|(owner, name)| *owner == mount && name.as_str() == path)
        .map(|(owner, name)| read_version_count(connection, owner, &name))
        .transpose()
}

// Keep the distinction between no matching manifest (no row) and a standalone version (no group).
fn read_group(
    connection: &Connection,
    artifact_id: ArtifactId,
) -> rusqlite::Result<Option<(RepoMountId, ComposedText)>> {
    connection.prepare_cached(GROUP_OF_SQL)?.query_row(
        named_params! { "@artifactId": artifact_id.text().as_str() },
        |row| {
            let mount = optional_text_column(row, 0, |text| RepoMountId::new(&text))?;
            Ok(mount.zip(optional_text_column(row, 1, stored_workspace_path)?))
        },
    )
}

fn read_version_count(
    connection: &Connection,
    repo_mount_id: RepoMountId,
    workspace_path: &ComposedText,
) -> rusqlite::Result<SafeInt<1>> {
    connection.prepare_cached(VERSION_COUNT_SQL)?.query_row(
        named_params! {
            "@repoMountId": repo_mount_id.text().as_str(),
            "@workspacePath": workspace_path.as_str(),
        },
        |row| safe_int_column(row, 0),
    )
}

// The version `version` of `artifact_id`'s group, the newest when `None`; `None` for an id no
// manifest holds or a version past the count.
fn read_version(
    connection: &Connection,
    artifact_id: ArtifactId,
    version: Option<SafeInt<1>>,
) -> Result<Option<StoredVersion>, ArtifactError> {
    let Some(group) = read_group(connection, artifact_id).optional()? else {
        return Ok(None);
    };
    let Some((repo_mount_id, workspace_path)) = group else {
        if version.is_some_and(|version| version.get() != 1) {
            return Ok(None);
        }
        return Ok(connection
            .prepare_cached(&ARTIFACT_SQL)?
            .query_row(
                named_params! { "@artifactId": artifact_id.text().as_str() },
                |row| read_stored_version(row, ONLY_VERSION, ONLY_VERSION, None),
            )
            .optional()?);
    };
    let version_count = read_version_count(connection, repo_mount_id, &workspace_path)?;
    let version_number = version.unwrap_or(version_count);
    if version_number.get() > version_count.get() {
        return Ok(None);
    }
    Ok(connection
        .prepare_cached(&VERSION_SQL)?
        .query_row(
            named_params! {
                "@repoMountId": repo_mount_id.text().as_str(),
                "@workspacePath": workspace_path.as_str(),
                "@versionNumber": i64::from(version_number),
            },
            |row| {
                read_stored_version(
                    row,
                    version_number,
                    version_count,
                    Some(workspace_path.clone()),
                )
            },
        )
        .optional()?)
}

// A version's manifest, under its current owning session, and its payload reference, read from a
// row of one of the version reads.
fn read_stored_version(
    row: &rusqlite::Row<'_>,
    version_number: SafeInt<1>,
    version_count: SafeInt<1>,
    workspace_path: Option<ComposedText>,
) -> rusqlite::Result<StoredVersion> {
    let width = optional_safe_int(row, MANIFEST_COLUMN_COUNT + 1)?;
    let height = optional_safe_int(row, MANIFEST_COLUMN_COUNT + 2)?;
    let session_id = text_column(row, MANIFEST_COLUMN_COUNT + 3, |text| SessionId::new(&text))?;
    Ok(StoredVersion {
        manifest: read_manifest(row, session_id)?,
        workspace_path,
        content_hash: text_column(row, MANIFEST_COLUMN_COUNT, ContentHash::from_stored)?,
        natural_size: width
            .zip(height)
            .map(|(width, height)| ArtifactPictureSize { width, height }),
        pdf_preview: None,
        version_number,
        version_count,
    })
}

// The first-page picture of the PDF `pdf_id`, with its page count; `None` for an artifact that is
// no PDF or whose preview was not drawn.
fn read_pdf_preview(
    connection: &Connection,
    pdf_id: &ArtifactId,
) -> Result<Option<ArtifactPdfPreview>, ArtifactError> {
    Ok(connection
        .prepare_cached(PDF_PREVIEW_SQL)?
        .query_row(
            named_params! { "@artifactId": pdf_id.text().as_str() },
            |row| {
                Ok(ArtifactPdfPreview {
                    first_page_artifact_id: text_column(row, 0, |text| ArtifactId::new(&text))?,
                    page_count: safe_int_column(row, 1)?,
                })
            },
        )
        .optional()?)
}

// A pixel count a payload reference holds, or `None` for a payload that is no picture.
fn optional_safe_int(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<SafeInt<1>>> {
    match row.get::<_, Option<i64>>(index)? {
        None => Ok(None),
        Some(_) => safe_int_column(row, index).map(Some),
    }
}
