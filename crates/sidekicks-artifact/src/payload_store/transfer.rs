//! Only manifests referenced by this conversation and their generated previews travel.
//! The receiver selects every payload by validated digest, never by a sender's path.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::Extensible;
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_session::create::transfer::{
    AttachmentSelection, ChatDestination, ChatEntry, TransferAttachment as Attachment,
    TransferAttachments, TransferError, TransferFiles, TransferIds, read_transfer_file,
    write_transfer_file,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{optional_text_column, safe_int_column};
use sidekicks_store::database::writer::history::METADATA_BYTES;
use sidekicks_store::events::projection::{SessionProjection, SessionProjectionFold};
use sidekicks_workspace::folder::usage::earliest_live_holder_sql;
use sidekicks_workspace::working_folder::SessionWorkingFolder;
use tokio_util::sync::CancellationToken;

use super::{ContentHash, OBJECTS, PayloadStore};
use crate::chat_file_versions::folder::{managed_name, relative_path};
use crate::id::mint_artifact_id;
use crate::manifest_write::{
    ChatFolderPath, MANIFEST_COLUMN_COUNT, MANIFEST_COLUMNS, PublishedManifest,
    append_manifest_rows, read_manifest,
};
use crate::plans::projection::PlansProjection;
use crate::read::PAYLOAD_MATCH;
use crate::spool::Spool;

mod validation;

use validation::{Payload, inventory};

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

const FIELDS: &str = "refs.media_type,refs.pixel_width,refs.pixel_height,
    manifests.plan_id,manifests.first_page_of,manifests.page_count,
    manifests.workspace_path,manifests.repo_mount_id";

fn read_row(row: &Row<'_>, session: SessionId) -> rusqlite::Result<Attachment> {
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
        workspace_path: optional_text_column(row, offset + 6, FilesystemPath::new)?
            .map(ChatEntry::Relative),
    })
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), TransferError> {
    if cancel.is_cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    Ok(())
}

fn too_large() -> TransferError {
    TransferError::Refused("The attachment list is too large to transfer")
}

// Stored versions are relative to their mount. Only send the portion under the
// actual working directory, including after an earlier arrival on this machine.
fn relative_version(
    path: &FilesystemPath,
    mount: &str,
    folder: &SessionWorkingFolder,
) -> Result<Option<ChatEntry>, TransferError> {
    let repo = folder.repository.as_ref().ok_or_else(changed)?;
    if repo.is_project() {
        return Ok(None);
    }
    if repo.repo_mount_id.to_string() != mount {
        return Err(changed());
    }
    let (working, _) = sidekicks_workspace::git::transfer::source(folder)?;
    if working == repo.repository_root {
        return Ok(Some(ChatEntry::Relative(path.clone())));
    }
    let prefix =
        relative_path(folder.place.as_ref(), &repo.repository_root, working).ok_or_else(changed)?;
    let rest = path
        .as_str()
        .strip_prefix(prefix.as_str())
        .ok_or_else(changed)?;
    Ok(Some(if rest.is_empty() {
        ChatEntry::Root
    } else {
        let entry = rest.strip_prefix('/').ok_or_else(changed)?;
        ChatEntry::Relative(FilesystemPath::new(entry.to_owned()).map_err(|_| changed())?)
    }))
}

fn read(
    reader: &Connection,
    session: SessionId,
    files: &AttachmentSelection,
    folder: Option<&SessionWorkingFolder>,
    cancel: &CancellationToken,
) -> Result<Vec<Attachment>, TransferError> {
    let sql = format!(
        "WITH selected AS (
            SELECT value FROM json_each(?1)
            UNION
            SELECT manifests.id FROM artifact_manifests manifests
             WHERE manifests.session_id=?2 AND manifests.id IN (SELECT value FROM json_each(?3))
               AND {NOT_STAGED}
        )
            SELECT {MANIFEST_COLUMNS},{FIELDS}
            FROM artifact_manifests manifests
            LEFT JOIN artifact_payload_refs refs
              ON refs.manifest_id=manifests.id AND {PAYLOAD_MATCH}
            WHERE manifests.session_id=?2
              AND (manifests.id IN selected OR manifests.first_page_of IN selected)
            ORDER BY manifests.first_page_of IS NOT NULL, manifests.workspace_path,
                     manifests.version_number, manifests.id"
    );
    check_cancel(cancel)?;
    let mut query = reader.prepare(&sql)?;
    let mut input = query.query(params![
        serde_json::to_string(&files.required)?,
        session.to_string(),
        serde_json::to_string(&files.published)?
    ])?;
    let mut rows = Vec::new();
    let mut remaining = METADATA_BYTES;
    while let Some(row) = input.next()? {
        check_cancel(cancel)?;
        remaining = remaining
            .checked_sub(size_of::<Attachment>())
            .ok_or_else(too_large)?;
        for column in 0..row.as_ref().column_count() {
            if let ValueRef::Text(text) = row.get_ref(column)? {
                remaining = remaining.checked_sub(text.len()).ok_or_else(too_large)?;
            }
        }
        let mut item = read_row(row, session)?;
        if folder.is_none() {
            // A local fork already holds the original folder. Its additional
            // publication reference must not count as another write.
            item.workspace_path = None;
        }
        if let (Some(folder), Some(ChatEntry::Relative(path))) = (folder, &item.workspace_path) {
            let mount: String = row.get(MANIFEST_COLUMN_COUNT + 7)?;
            item.workspace_path = relative_version(path, &mount, folder)?;
        }
        rows.push(item);
    }
    inventory(&rows, session, files, cancel)?;
    Ok(rows)
}

// Returning to an earlier owner retains its immutable publication. On a new
// arrival its file versions join the new local path in sender version order.
fn existing(
    reader: &Connection,
    row: &Attachment,
    workspace: Option<&ChatFolderPath>,
    statements: &mut Vec<WriteStatement>,
) -> Result<bool, TransferError> {
    let session = row.manifest.session_id;
    let sql = format!(
        "SELECT {MANIFEST_COLUMNS},{FIELDS},manifests.session_id,manifests.version_number FROM artifact_manifests manifests
         LEFT JOIN artifact_payload_refs refs ON refs.manifest_id=manifests.id AND {PAYLOAD_MATCH}
         WHERE manifests.id=?"
    );
    let previous = reader
        .prepare_cached(&sql)?
        .query_row([row.manifest.id.to_string()], |stored| {
            Ok((
                read_row(stored, session)?,
                stored.get::<_, Option<String>>(MANIFEST_COLUMN_COUNT + 7)?,
                stored.get::<_, String>(MANIFEST_COLUMN_COUNT + 8)?,
                stored.get::<_, i64>(MANIFEST_COLUMN_COUNT + 9)?,
            ))
        })
        .optional()?;
    let Some((old, mount, owner, version)) = previous else {
        return Ok(false);
    };
    if owner != session.to_string()
        || old.manifest != row.manifest
        || old.size != row.size
        || old.plan != row.plan
        || old.preview_of != row.preview_of
        || old.media_type != row.media_type
    {
        return Err(changed());
    }
    if let Some(new) = workspace {
        let new_mount = new.repo_mount_id.to_string();
        let Some(ChatEntry::Relative(path)) = old.workspace_path else {
            return Err(changed());
        };
        if mount.as_deref() != Some(new_mount.as_str()) || path.as_str() != new.path.as_str() {
            let mount = mount.ok_or_else(changed)?;
            statements.push(WriteStatement {
                sql: "UPDATE artifact_manifests SET repo_mount_id=?1,workspace_path=?2,
                      version_number=(SELECT COALESCE(MAX(version_number),0)+1 FROM artifact_manifests
                                      WHERE repo_mount_id=?1 AND workspace_path=?2)
                      WHERE id=?3 AND session_id=?4 AND repo_mount_id=?5 AND workspace_path=?6 AND version_number=?7".into(),
                bindings: StatementBindings::Positional(vec![
                    new_mount.into(), new.path.as_str().to_owned().into(), row.manifest.id.to_string().into(),
                    owner.into(), mount.clone().into(), path.as_str().to_owned().into(), version.into(),
                ]),
                expected_row_count: Some(1),
            });
            preserve_shared_version(statements, row.manifest.id, mount, path, version);
        }
    }
    Ok(true)
}

// The old mount may still be a sibling's working folder. Keep its numbered
// entry (and its page) under the same holder that purge would choose. Only the
// references are new. Both versions continue to point at the same stored bytes.
fn preserve_shared_version(
    statements: &mut Vec<WriteStatement>,
    original: ArtifactId,
    mount: String,
    path: FilesystemPath,
    version: i64,
) {
    let entry = mint_artifact_id().to_string();
    let page = mint_artifact_id().to_string();
    let holder = earliest_live_holder_sql("?3", Some("source.session_id"));
    statements.push(WriteStatement {
        sql: format!(
            "INSERT INTO artifact_manifests
            (id, session_id, artifact_type, content_hash, size_bytes, metadata,
             repo_mount_id, workspace_path, version_number, created_at)
            SELECT ?1, {holder}, source.artifact_type, source.content_hash, source.size_bytes,
                   source.metadata, ?3, ?4, ?5, source.created_at
              FROM artifact_manifests source WHERE source.id=?2 AND {holder} IS NOT NULL"
        )
        .into(),
        bindings: StatementBindings::Positional(vec![
            entry.clone().into(),
            original.to_string().into(),
            mount.into(),
            path.as_str().to_owned().into(),
            version.into(),
        ]),
        expected_row_count: None,
    });
    statements.push(WriteStatement {
        sql: "INSERT INTO artifact_manifests
              (id, session_id, artifact_type, content_hash, size_bytes, metadata, first_page_of, page_count, created_at)
              SELECT ?1, entry.session_id, page.artifact_type, page.content_hash, page.size_bytes,
                     page.metadata, entry.id, page.page_count, page.created_at
                FROM artifact_manifests page JOIN artifact_manifests entry ON entry.id=?2
               WHERE page.first_page_of=?3".into(),
        bindings: StatementBindings::Positional(vec![page.clone().into(), entry.clone().into(), original.to_string().into()]),
        expected_row_count: None,
    });
    statements.push(WriteStatement {
        sql: "INSERT INTO artifact_payload_refs
              (id,manifest_id,storage_path,media_type,size_bytes,pixel_width,pixel_height,created_at)
              SELECT CASE WHEN source.id=?1 THEN ?4 ELSE ?5 END, target.id,
                     refs.storage_path, refs.media_type, refs.size_bytes, refs.pixel_width, refs.pixel_height, refs.created_at
                FROM artifact_manifests source JOIN artifact_payload_refs refs ON refs.manifest_id=source.id
                JOIN artifact_manifests target ON target.id=CASE WHEN source.id=?1 THEN ?2 ELSE ?3 END
               WHERE source.id=?1 OR source.first_page_of=?1".into(),
        bindings: StatementBindings::Positional(vec![original.to_string().into(),entry.into(),page.into(),
            mint_uuid_v7().to_string().into(),mint_uuid_v7().to_string().into()]),
        expected_row_count: None,
    });
}

impl TransferAttachments for PayloadStore {
    fn inherit(
        &self,
        reader: &Connection,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
    ) -> Result<Vec<WriteStatement>, TransferError> {
        let mut statements = Vec::new();
        for row in read(reader, ids.source, files, None, &CancellationToken::new())? {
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
            append(&mut statements, row, id, hash, ids, None)?;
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
        folder: &SessionWorkingFolder,
        files: &AttachmentSelection,
        cancel: &CancellationToken,
    ) -> Result<Vec<PathBuf>, TransferError> {
        let rows = read(reader, session, files, Some(folder), cancel)?;
        write_transfer_file(root, "inventory", |file| {
            serde_json::to_writer(&mut *file, &rows)?;
            io::Write::flush(file)?;
            if file.get_ref().metadata()?.len() > METADATA_BYTES as u64 {
                return Err(too_large());
            }
            check_cancel(cancel)?;
            Ok(())
        })?;
        let mut paths = vec![root.path().join("inventory")];
        let mut copied = HashSet::new();
        for row in rows {
            check_cancel(cancel)?;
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
        chat: Option<ChatDestination>,
        cancel: &CancellationToken,
    ) -> Result<TransferFiles, TransferError> {
        check_cancel(cancel)?;
        let rows: Vec<Attachment> = read_transfer_file(root, "inventory")?;
        inventory(&rows, ids.source, files, cancel)?;
        let previews = rows
            .iter()
            .filter(|row| row.preview_of.is_some())
            .map(hash)
            .collect::<Result<HashSet<_>, _>>()?;
        let mut statements = Vec::new();
        let mut holds = Vec::new();
        let mut verified = HashMap::<ContentHash, Payload>::new();
        for row in rows {
            check_cancel(cancel)?;
            let hash = hash(&row)?;
            let size = row.manifest.size.get();
            if let Some(payload) = verified.get(&hash) {
                payload.check(&row)?;
            } else {
                let (input, _) = root
                    .held()?
                    .open_isolated_file(root.path(), Path::new(hash.hex()))?
                    .ok_or_else(changed)?;
                let (input, payload) =
                    Payload::inspect(input, &hash, size, previews.contains(&hash), cancel)?;
                payload.check(&row)?;
                root.verify()?;
                let hold = OBJECTS
                    .try_acquire(self.object_path_of(&hash))
                    .map_err(|_| TransferError::Refused("An attachment is in use. Try again."))?;
                let canceled = || cancel.is_cancelled();
                if let Some(stored) = self.open(&hash, Some(size)).none_if_missing()? {
                    hash.verified(stored, size, canceled)?;
                } else {
                    let name = PathBuf::from(format!("prepared-{}", hash.hex()));
                    let spool = Spool::prepare_transfer(root, name, &hash, size, input, canceled)?;
                    if activate {
                        self.move_into_store(&spool, &hash, size)?;
                    }
                }
                if activate {
                    holds.push(hold);
                }
                verified.insert(hash.clone(), payload);
            }
            let workspace = match (&row.workspace_path, &chat) {
                (None, _) => None,
                (Some(_), None) => return Err(changed()),
                (Some(entry), Some(chat)) => {
                    let name = match (entry, &chat.prefix) {
                        (ChatEntry::Root, prefix) => prefix.clone(),
                        (ChatEntry::Relative(path), None) => Some(path.as_str().to_owned()),
                        (ChatEntry::Relative(path), Some(prefix)) => {
                            Some(format!("{prefix}/{}", path.as_str()))
                        }
                    };
                    name.map(|name| {
                        Ok::<_, TransferError>(ChatFolderPath {
                            repo_mount_id: chat.mount,
                            path: managed_name(name).ok_or_else(changed)?,
                        })
                    })
                    .transpose()?
                }
            };
            if ids.destination == ids.source
                && existing(reader, &row, workspace.as_ref(), &mut statements)?
            {
                continue;
            }
            let id = ArtifactId::new(&ids.map(row.manifest.id)).map_err(|_| changed())?;
            append(&mut statements, row, id, hash, ids, workspace)?;
        }
        root.verify()?;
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
    workspace_path: Option<ChatFolderPath>,
) -> Result<(), TransferError> {
    let manifest = row.manifest;
    let Extensible::Known(kind) = manifest.artifact_type else {
        return Err(changed());
    };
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
            workspace_path,
            plan_id,
            created_at: manifest.created_at,
        },
        preview,
    );
    Ok(())
}
