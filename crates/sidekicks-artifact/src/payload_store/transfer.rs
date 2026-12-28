//! Only manifests referenced by this conversation and their generated previews travel.
//! The receiver selects every payload by validated digest, never by a sender's path.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::{ArtifactType, Extensible};
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_session::create::transfer::{
    AttachmentSelection, TransferAttachment as Attachment, TransferAttachments, TransferError,
    TransferFiles, TransferIds, write_transfer_file,
};
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{optional_text_column, safe_int_column};
use sidekicks_store::events::projection::{SessionProjection, SessionProjectionFold};
use tokio_util::sync::CancellationToken;

use super::{ContentHash, OBJECTS, PayloadStore, copy_checked};
use crate::manifest_write::{
    MANIFEST_COLUMN_COUNT, MANIFEST_COLUMNS, PublishedManifest, append_manifest_rows, read_manifest,
};
use crate::plans::projection::PlansProjection;
use crate::read::PAYLOAD_MATCH;
use crate::spool::Spool;

fn changed() -> TransferError {
    TransferError::Refused("A session attachment changed or is unavailable")
}

fn hash(item: &Attachment) -> Result<ContentHash, TransferError> {
    ContentHash::from_stored(item.manifest.digest.as_str().to_owned()).map_err(|_| changed())
}

// A publication alone cannot grant access to an unsent picture. A transfer explicitly
// carries its own draft and staging strip, while an ordinary fork carries neither.
const NOT_STAGED: &str = "NOT EXISTS (SELECT 1 FROM session_staged_attachments AS staged
    WHERE staged.session_id=manifests.session_id AND staged.artifact_id=manifests.id)";

fn read(
    reader: &Connection,
    session: SessionId,
    files: &AttachmentSelection,
) -> Result<Vec<Attachment>, TransferError> {
    let sql = format!(
        "WITH selected AS (
            SELECT value FROM json_each(?1)
            UNION
            SELECT manifests.id FROM artifact_manifests manifests
             WHERE manifests.session_id=?2 AND manifests.id IN (SELECT value FROM json_each(?3))
               AND {NOT_STAGED}
        )
            SELECT {MANIFEST_COLUMNS},refs.media_type,refs.pixel_width,refs.pixel_height,
                manifests.plan_id,manifests.first_page_of,manifests.page_count
            FROM artifact_manifests manifests
            LEFT JOIN artifact_payload_refs refs
              ON refs.manifest_id=manifests.id AND {PAYLOAD_MATCH}
            WHERE manifests.session_id=?2
              AND (manifests.id IN selected OR manifests.first_page_of IN selected)
            ORDER BY manifests.first_page_of IS NOT NULL, manifests.id"
    );
    let rows = reader
        .prepare(&sql)?
        .query_map(
            params![
                serde_json::to_string(&files.required)?,
                session.to_string(),
                serde_json::to_string(&files.published)?
            ],
            |row| {
                let offset = MANIFEST_COLUMN_COUNT;
                let size = if row.get::<_, Option<i64>>(offset + 1)?.is_some() {
                    Some(ArtifactPictureSize {
                        width: safe_int_column(row, offset + 1)?,
                        height: safe_int_column(row, offset + 2)?,
                    })
                } else {
                    None
                };
                let parent = optional_text_column(row, offset + 4, |text| ArtifactId::new(&text))?;
                Ok(Attachment {
                    manifest: read_manifest(row, session)?,
                    media_type: row.get(offset)?,
                    size,
                    plan: optional_text_column(row, offset + 3, |text| PlanId::new(&text))?,
                    preview_of: parent.zip(row.get(offset + 5)?),
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    inventory(&rows, session, files)?;
    Ok(rows)
}

fn inventory(
    rows: &[Attachment],
    session: SessionId,
    selected: &AttachmentSelection,
) -> Result<(), TransferError> {
    let mut originals = HashSet::new();
    let mut previews = HashSet::new();
    let mut seen = HashSet::new();
    for item in rows {
        if item.manifest.session_id != session || !seen.insert(item.manifest.id) {
            return Err(changed());
        }
        if let Some((parent, count)) = item.preview_of {
            if count == 0 || !originals.contains(&parent) || !previews.insert(parent) {
                return Err(changed());
            }
        } else {
            originals.insert(item.manifest.id);
        }
    }
    if !selected.required.is_subset(&originals)
        || originals
            .difference(&selected.required)
            .any(|id| !selected.published.contains(id))
    {
        return Err(changed());
    }
    Ok(())
}

impl TransferAttachments for PayloadStore {
    fn inherit(
        &self,
        reader: &Connection,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
    ) -> Result<Vec<WriteStatement>, TransferError> {
        let mut statements = Vec::new();
        for row in read(reader, ids.source, files)? {
            let hash = hash(&row)?;
            let original = row.manifest.id;
            // No second blob copy. If the parent was purged or the attachment withdrawn
            // after the read, refuse the entire fork before publishing any reference.
            statements.push(WriteStatement {
                sql: format!(
                    "SELECT 1 FROM artifact_manifests manifests
                     JOIN artifact_payload_refs refs ON refs.manifest_id=manifests.id
                     WHERE manifests.session_id=? AND manifests.id=?
                       AND manifests.content_hash=? AND manifests.size_bytes=?
                       AND {PAYLOAD_MATCH} AND {NOT_STAGED}"
                )
                .into(),
                bindings: StatementBindings::Positional(vec![
                    ids.source.to_string().into(),
                    original.to_string().into(),
                    hash.to_string().into(),
                    i64::from(row.manifest.size).into(),
                ]),
                expected_row_count: Some(1),
            });
            let id = ArtifactId::new(&ids.map(original)).map_err(|_| changed())?;
            append(&mut statements, row, id, hash, ids)?;
        }
        Ok(statements)
    }

    fn plans(&self, session: SessionId) -> Box<dyn SessionProjectionFold> {
        PlansProjection.fold(&session)
    }

    fn capture(
        &self,
        reader: &Connection,
        root: &StoredTree,
        session: SessionId,
        files: &AttachmentSelection,
        cancel: &CancellationToken,
    ) -> Result<Vec<PathBuf>, TransferError> {
        let rows = read(reader, session, files)?;
        write_transfer_file(root, "inventory", |file| {
            serde_json::to_writer(file, &rows)?;
            Ok(())
        })?;
        let mut paths = vec![root.path().join("inventory")];
        let mut copied = HashSet::new();
        for row in rows {
            let hash = hash(&row)?;
            if !copied.insert(hash.clone()) {
                continue;
            }
            let name = hash.hex();
            write_transfer_file(root, name, |file| {
                if !self.copy_verified(&hash, row.manifest.size.get(), file, || {
                    cancel.is_cancelled()
                })? {
                    return Err(changed());
                }
                Ok(())
            })?;
            paths.push(root.path().join(name));
        }
        Ok(paths)
    }

    fn restore(
        &self,
        reader: &Connection,
        root: &StoredTree,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
        activate: bool,
        _mount: RepoMountId,
        cancel: &CancellationToken,
    ) -> Result<TransferFiles, TransferError> {
        let folder = root.clone();
        let open = |name: &str| -> Result<File, TransferError> {
            Ok(root
                .held()?
                .open_isolated_file(root.path(), Path::new(name))?
                .ok_or_else(changed)?
                .0)
        };
        let rows: Vec<Attachment> = serde_json::from_reader(BufReader::new(open("inventory")?))?;
        inventory(&rows, ids.source, files)?;
        let session = ids.destination;
        let mut statements = Vec::new();
        let mut holds = Vec::new();
        let mut verified = HashMap::new();
        for row in rows {
            let hash = hash(&row)?;
            let manifest = &row.manifest;
            let size = manifest.size.get();
            if let Some(previous) = verified.insert(hash.clone(), size) {
                if previous != size {
                    return Err(changed());
                }
            } else {
                let input = open(hash.hex())?;
                if activate {
                    holds.push(
                        OBJECTS
                            .try_acquire(self.object_path_of(&hash))
                            .map_err(|_| {
                                TransferError::Refused("An attachment is in use. Try again.")
                            })?,
                    );
                    let (spool, mut file) = Spool::temporary(
                        folder.clone(),
                        PathBuf::from(mint_uuid_v7().to_string()),
                    )?;
                    copy_checked(input, &hash, size, &mut file, || cancel.is_cancelled())?;
                    drop(file);
                    self.move_into_store(&spool, &hash, size)?;
                } else {
                    hash.verified(input, size, || cancel.is_cancelled())?;
                }
            }
            let id = ArtifactId::new(&ids.map(manifest.id)).map_err(|_| changed())?;
            let previous = reader
                .query_row(
                    "SELECT session_id,content_hash,size_bytes
                FROM artifact_manifests WHERE id=?",
                    [id.to_string()],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, u64>(2)?,
                        ))
                    },
                )
                .optional()?;
            if let Some(previous) = previous {
                if previous != (session.to_string(), hash.to_string(), size) {
                    return Err(changed());
                }
                continue;
            }
            append(&mut statements, row, id, hash, ids)?;
        }
        Ok(TransferFiles {
            statements,
            holds: Box::new(holds),
        })
    }
}

fn append(
    statements: &mut Vec<WriteStatement>,
    row: Attachment,
    id: ArtifactId,
    hash: ContentHash,
    ids: &mut TransferIds,
) -> Result<(), TransferError> {
    let manifest = row.manifest;
    let Extensible::Known(kind) = manifest.artifact_type else {
        return Err(changed());
    };
    if kind == ArtifactType::WorkflowOutput {
        return Err(changed());
    }
    let preview = row
        .preview_of
        .map(|(parent, count)| ArtifactId::new(&ids.map(parent)).map(|parent| (parent, count)))
        .transpose()
        .map_err(|_| changed())?;
    let run_id = manifest
        .run_id
        .map(|run| RunId::new(&ids.map(run)))
        .transpose()
        .map_err(|_| changed())?;
    let plan_id = row
        .plan
        .map(|id| PlanId::new(&ids.map(id)))
        .transpose()
        .map_err(|_| changed())?;
    append_manifest_rows(
        statements,
        PublishedManifest {
            artifact_id: id,
            session_id: ids.destination,
            run_id,
            created_by: manifest.created_by,
            client_idempotency_key: None,
            artifact_type: kind,
            content_hash: hash,
            size_bytes: manifest.size,
            media_type: row.media_type,
            natural_size: row.size,
            preview: None,
            metadata: manifest.metadata,
            workspace_path: None,
            plan_id,
            created_at: manifest.created_at,
        },
        preview,
    );
    Ok(())
}
