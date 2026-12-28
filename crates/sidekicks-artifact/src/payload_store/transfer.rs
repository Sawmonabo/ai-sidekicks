//! Only manifests referenced by this conversation and their generated previews travel.
//! The receiver selects every payload by validated digest, never by a sender's path.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::{ArtifactType, Extensible};
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{HeldFolder, create_new_private_folder};
use sidekicks_session::create::transfer::{
    TransferAttachment as Attachment, TransferAttachments, TransferError, TransferFiles,
    TransferIds,
};
use sidekicks_store::database::stored_column::{optional_text_column, safe_int_column};
use sidekicks_store::events::projection::{SessionProjection, SessionProjectionFold};

use super::{ContentHash, OBJECTS, PayloadStore, copy_checked};
use crate::manifest_write::{
    MANIFEST_COLUMN_COUNT, MANIFEST_COLUMNS, PublishedManifest, append_manifest_rows, read_manifest,
};
use crate::plans::projection::PlansProjection;
use crate::spool::Spool;

fn changed() -> TransferError {
    TransferError::Refused("A session attachment changed or is unavailable")
}

fn hash(item: &Attachment) -> Result<ContentHash, TransferError> {
    ContentHash::from_stored(item.manifest.digest.as_str().to_owned()).map_err(|_| changed())
}

fn read(
    reader: &Connection,
    session: SessionId,
    ids: &HashSet<ArtifactId>,
) -> Result<Vec<Attachment>, TransferError> {
    let sql = format!(
        "WITH selected AS (SELECT value FROM json_each(?1))
            SELECT {MANIFEST_COLUMNS},refs.media_type,refs.pixel_width,refs.pixel_height,
                manifests.plan_id,manifests.first_page_of,manifests.page_count
            FROM artifact_manifests manifests
            JOIN artifact_payload_refs refs ON refs.manifest_id=manifests.id
            WHERE manifests.session_id=?2
              AND (manifests.id IN selected OR manifests.first_page_of IN selected)
              AND refs.size_bytes=manifests.size_bytes AND refs.storage_path=manifests.content_hash
            ORDER BY manifests.first_page_of IS NOT NULL, manifests.id"
    );
    let rows = reader
        .prepare(&sql)?
        .query_map([serde_json::to_string(ids)?, session.to_string()], |row| {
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
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn inventory(rows: &[Attachment], selected: &HashSet<ArtifactId>) -> Result<(), TransferError> {
    let mut originals = HashSet::new();
    let mut previews = HashSet::new();
    let mut seen = HashSet::new();
    for item in rows {
        if !seen.insert(item.manifest.id) {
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
    if &originals != selected {
        return Err(changed());
    }
    Ok(())
}

impl TransferAttachments for PayloadStore {
    fn plans(&self, session: SessionId) -> Box<dyn SessionProjectionFold> {
        PlansProjection.fold(&session)
    }

    fn capture(
        &self,
        reader: &Connection,
        root: &Path,
        session: SessionId,
        ids: &HashSet<ArtifactId>,
    ) -> Result<Vec<PathBuf>, TransferError> {
        let rows = read(reader, session, ids)?;
        inventory(&rows, ids)?;
        create_new_private_folder(root)?;
        let index = root.join("inventory");
        let mut writer = BufWriter::new(File::create_new(&index)?);
        serde_json::to_writer(&mut writer, &rows)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        let mut paths = vec![index];
        let mut copied = HashSet::new();
        for row in rows {
            let hash = hash(&row)?;
            if !copied.insert(hash.clone()) {
                continue;
            }
            let path = root.join(hash.hex());
            let mut file = File::create_new(&path)?;
            if !self.copy_verified(&hash, row.manifest.size.get(), &mut file, || false)? {
                return Err(changed());
            }
            file.sync_all()?;
            paths.push(path);
        }
        Ok(paths)
    }

    fn restore(
        &self,
        reader: &Connection,
        root: &Path,
        session: SessionId,
        ids: &mut TransferIds,
        files: &HashSet<ArtifactId>,
        activate: bool,
    ) -> Result<TransferFiles, TransferError> {
        let folder = self.data.select(root)?;
        let held = HeldFolder::open_stored(self.data.path(), root)?;
        let open = |name: &str| -> Result<File, TransferError> {
            Ok(held
                .open_isolated_file(root, Path::new(name))?
                .ok_or_else(changed)?
                .0)
        };
        let rows: Vec<Attachment> = serde_json::from_reader(BufReader::new(open("inventory")?))?;
        inventory(&rows, files)?;
        let mut statements = Vec::new();
        let mut holds = Vec::new();
        let mut verified = HashMap::new();
        for row in rows {
            let hash = hash(&row)?;
            let manifest = row.manifest;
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
                    copy_checked(input, &hash, size, &mut file, || false)?;
                    drop(file);
                    self.move_into_store(&spool, &hash, size)?;
                } else {
                    hash.verified(input, size, || false)?;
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
            let Extensible::Known(kind) = manifest.artifact_type else {
                return Err(changed());
            };
            if kind == ArtifactType::WorkflowOutput {
                return Err(changed());
            }
            let preview = row
                .preview_of
                .map(|(parent, count)| {
                    ArtifactId::new(&ids.map(parent)).map(|parent| (parent, count))
                })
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
                &mut statements,
                PublishedManifest {
                    artifact_id: id,
                    session_id: session,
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
        }
        Ok(TransferFiles {
            statements,
            holds: Box::new(holds),
        })
    }
}
