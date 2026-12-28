//! Carry this conversation's references and the versions in its current shared chat folder.
//! The receiver selects every payload by validated digest, never by a sender's path.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::Extensible;
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_session::create::transfer::{
    AdmittedSeed, AttachmentSelection, ChatEntry, ChatVersions, InheritedFiles,
    TransferAttachment as Attachment, TransferAttachments, TransferError, TransferFiles,
    TransferIds, read_transfer_file, write_transfer_file,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use sidekicks_store::database::stored_column::{
    optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::database::writer::history::METADATA_BYTES;
use sidekicks_store::events::projection::{SessionProjection, SessionProjectionFold};
use sidekicks_workspace::folder::usage::earliest_live_holder_sql;
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_held_chat_folder};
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

mod seed;
mod validation;

use validation::{Payload, detach_output, inventory};

fn changed() -> TransferError {
    TransferError::Refused("A session attachment changed or is unavailable")
}

// Keep the validation cause local. The refusal must never include the transferred value.
fn invalid_field(error: impl Error + 'static) -> TransferError {
    tracing::debug!(
        error = &error as &(dyn Error + 'static),
        "An attachment field failed transfer validation"
    );
    changed()
}

fn hash(item: &Attachment) -> Result<ContentHash, TransferError> {
    ContentHash::from_stored(item.manifest.digest.as_str().to_owned()).map_err(invalid_field)
}

fn staged(root: &StoredTree, hash: &ContentHash) -> io::Result<File> {
    root.held()?
        .open_isolated_file(root.path(), Path::new(hash.hex()))?
        .map(|(file, _)| file)
        .ok_or(io::ErrorKind::NotFound.into())
}

// A publication alone cannot grant access to an unsent picture. A transfer explicitly
// carries its own draft and staging strip, while an ordinary fork carries neither.
const NOT_STAGED: &str = "NOT EXISTS (SELECT 1 FROM session_staged_attachments AS staged
    WHERE staged.session_id=manifests.session_id AND staged.artifact_id=manifests.id)";

const FIELDS: &str = "refs.media_type,refs.pixel_width,refs.pixel_height,
    manifests.plan_id,manifests.first_page_of,manifests.page_count,
    manifests.workspace_path,manifests.repo_mount_id,manifests.session_id,manifests.version_number";

fn read_row(row: &Row<'_>) -> rusqlite::Result<Attachment> {
    let offset = MANIFEST_COLUMN_COUNT;
    let session = text_column(row, offset + 8, |text| SessionId::new(&text))?;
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
        version: row.get(offset + 9)?,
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
        ChatEntry::Relative(FilesystemPath::new(entry.to_owned()).map_err(invalid_field)?)
    }))
}

fn read(
    reader: &Connection,
    session: SessionId,
    files: &AttachmentSelection,
    folder: Option<&SessionWorkingFolder>,
    cancel: &CancellationToken,
) -> Result<(Vec<Attachment>, Option<ChatVersions>), TransferError> {
    let chat = folder.filter(|folder| folder.shape == SessionShape::Chat);
    let mount = if let Some(folder) = chat {
        let mount = folder
            .repository
            .as_ref()
            .ok_or_else(changed)?
            .repo_mount_id;
        if read_held_chat_folder(reader, &session, mount)
            .optional()?
            .as_ref()
            != Some(folder)
        {
            return Err(changed());
        }
        Some(mount)
    } else {
        None
    };
    // A publication proves ownership only within its own session. A version
    // is selected separately by the current mount, even after purge moved it
    // to a holder that never received the original publication event.
    let sql = format!(
        "WITH selected AS (
            SELECT manifests.id FROM artifact_manifests manifests
             WHERE manifests.session_id=?2 AND manifests.id IN (SELECT value FROM json_each(?1))
            UNION
            SELECT manifests.id FROM artifact_manifests manifests
             WHERE manifests.session_id=?2 AND manifests.id IN (SELECT value FROM json_each(?3))
               AND (?4 IS NULL OR manifests.workspace_path IS NULL)
               AND {NOT_STAGED}
            UNION
            SELECT id FROM artifact_manifests
             WHERE repo_mount_id=?4 AND workspace_path IS NOT NULL
        )
            SELECT {MANIFEST_COLUMNS},{FIELDS},
                   ({NOT_STAGED} AND EXISTS (
                      SELECT 1 FROM managed_folder_holds owner
                       WHERE owner.repo_mount_id=?4 AND owner.state<>'reserved'
                         AND owner.session_id=manifests.session_id))
            FROM artifact_manifests manifests
            LEFT JOIN artifact_payload_refs refs
              ON refs.manifest_id=manifests.id AND {PAYLOAD_MATCH}
            WHERE manifests.id IN selected OR manifests.first_page_of IN selected
            ORDER BY manifests.first_page_of IS NOT NULL, manifests.workspace_path,
                     manifests.version_number, manifests.id"
    );
    check_cancel(cancel)?;
    let mut query = reader.prepare(&sql)?;
    let mut input = query.query(params![
        serde_json::to_string(&files.required)?,
        session.to_string(),
        serde_json::to_string(&files.published)?,
        mount.map(|id| id.to_string())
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
        let mut item = read_row(row)?;
        if seed::withdrawn(reader, &item, files)? {
            continue;
        }
        detach_output(&mut item, files)?;
        if chat.is_none() {
            // A local fork already holds the original folder. Its additional
            // publication reference must not count as another write.
            item.workspace_path = None;
            item.version = 1;
        }
        if let (Some(folder), Some(ChatEntry::Relative(path))) = (chat, &item.workspace_path) {
            if !row.get::<_, bool>(MANIFEST_COLUMN_COUNT + 10)? {
                return Err(changed());
            }
            let mount: String = row.get(MANIFEST_COLUMN_COUNT + 7)?;
            item.workspace_path = relative_version(path, &mount, folder)?;
        }
        rows.push(item);
    }
    let versions = inventory(&rows, session, files, mount, cancel)?;
    Ok((rows, versions))
}

// Returning to an earlier owner retains its immutable publication. On a new
// arrival its file versions join the new local path in sender version order.
fn existing(
    reader: &Connection,
    row: &Attachment,
    files: &AttachmentSelection,
    workspace: Option<&ChatFolderPath>,
    statements: &mut Vec<WriteStatement>,
) -> Result<bool, TransferError> {
    let session = row.manifest.session_id;
    let sql = format!(
        "SELECT {MANIFEST_COLUMNS},{FIELDS} FROM artifact_manifests manifests
         LEFT JOIN artifact_payload_refs refs ON refs.manifest_id=manifests.id AND {PAYLOAD_MATCH}
         WHERE manifests.id=?"
    );
    let previous = reader
        .prepare_cached(&sql)?
        .query_row([row.manifest.id.to_string()], |stored| {
            Ok((
                read_row(stored)?,
                stored.get::<_, Option<String>>(MANIFEST_COLUMN_COUNT + 7)?,
            ))
        })
        .optional()?;
    let Some((mut old, mount)) = previous else {
        return Ok(false);
    };
    // The original host still owns the workflow behind an automatic post.
    detach_output(&mut old, files)?;
    if old.manifest != row.manifest
        || old.size != row.size
        || old.plan != row.plan
        || old.preview_of != row.preview_of
        || old.media_type != row.media_type
    {
        return Err(changed());
    }
    if let Some(new) = workspace {
        let version = old.version;
        let new_mount = new.repo_mount_id.to_string();
        let Some(ChatEntry::Relative(path)) = old.workspace_path else {
            return Err(changed());
        };
        if mount.as_deref() != Some(new_mount.as_str()) || path.as_str() != new.path.as_str() {
            let mount = mount.ok_or_else(changed)?;
            statements.push(WriteStatement {
                sql: "UPDATE artifact_manifests SET repo_mount_id=?1,workspace_path=?2,
                      version_number=(SELECT COALESCE(MAX(version_number),0)+1 \
                                      FROM artifact_manifests
                                      WHERE repo_mount_id=?1 AND workspace_path=?2)
                      WHERE id=?3 AND session_id=?4 AND repo_mount_id=?5 \
                        AND workspace_path=?6 AND version_number=?7"
                    .into(),
                bindings: StatementBindings::Positional(vec![
                    new_mount.into(),
                    new.path.as_str().to_owned().into(),
                    row.manifest.id.to_string().into(),
                    session.to_string().into(),
                    mount.clone().into(),
                    path.as_str().to_owned().into(),
                    version.into(),
                ]),
                expected_row_count: Some(1),
            });
            preserve_shared_version(statements, row.manifest.id, mount, &path, version);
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
    path: &FilesystemPath,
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
              (id, session_id, artifact_type, content_hash, size_bytes, metadata, \
               first_page_of, page_count, created_at)
              SELECT ?1, entry.session_id, page.artifact_type, page.content_hash, page.size_bytes,
                     page.metadata, entry.id, page.page_count, page.created_at
                FROM artifact_manifests page JOIN artifact_manifests entry ON entry.id=?2
               WHERE page.first_page_of=?3"
            .into(),
        bindings: StatementBindings::Positional(vec![
            page.clone().into(),
            entry.clone().into(),
            original.to_string().into(),
        ]),
        expected_row_count: None,
    });
    statements.push(WriteStatement {
        sql: "INSERT INTO artifact_payload_refs
              (id,manifest_id,storage_path,media_type,size_bytes,\
               pixel_width,pixel_height,created_at)
              SELECT CASE WHEN source.id=?1 THEN ?4 ELSE ?5 END, target.id,
                     refs.storage_path, refs.media_type, refs.size_bytes, \
                     refs.pixel_width, refs.pixel_height, refs.created_at
                FROM artifact_manifests source \
                JOIN artifact_payload_refs refs ON refs.manifest_id=source.id
                JOIN artifact_manifests target \
                  ON target.id=CASE WHEN source.id=?1 THEN ?2 ELSE ?3 END
               WHERE source.id=?1 OR source.first_page_of=?1"
            .into(),
        bindings: StatementBindings::Positional(vec![
            original.to_string().into(),
            entry.into(),
            page.into(),
            mint_uuid_v7().to_string().into(),
            mint_uuid_v7().to_string().into(),
        ]),
        expected_row_count: None,
    });
}

impl TransferAttachments for PayloadStore {
    fn inherit(
        &self,
        reader: &Connection,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
    ) -> Result<InheritedFiles, TransferError> {
        let mut statements = Vec::new();
        let cancel = CancellationToken::new();
        let (rows, _) = read(reader, ids.source, files, None, &cancel)?;
        let seed = self.select_seed(reader, ids.source, files, &rows, true, &cancel)?;
        for row in rows {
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
            let id = ArtifactId::new(&ids.map(original)).map_err(invalid_field)?;
            append(&mut statements, row, id, hash, ids, None)?;
        }
        let transcript = seed
            .map(|seed| seed.inherit(&self.data, ids, &mut statements))
            .transpose()?;
        Ok(InheritedFiles {
            statements,
            transcript,
        })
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
    ) -> Result<(Vec<PathBuf>, Option<ChatVersions>), TransferError> {
        let (rows, versions) = read(reader, session, files, Some(folder), cancel)?;
        let seed = self.select_seed(reader, session, files, &rows, false, cancel)?;
        write_transfer_file(root, "inventory", |file| {
            let receipt = seed.as_ref().map(|seed| &seed.receipt);
            serde_json::to_writer(&mut *file, &(&rows, receipt))?;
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
        if let Some(seed) = seed
            && !copied.contains(&seed::transcript_hash(&seed.receipt)?)
        {
            paths.push(seed.capture(root, cancel)?);
        }
        Ok((paths, versions))
    }

    fn verify_versions(
        &self,
        reader: &Connection,
        session: SessionId,
        folder: &SessionWorkingFolder,
        expected: Option<ChatVersions>,
        cancel: &CancellationToken,
    ) -> Result<(), TransferError> {
        if folder.shape == SessionShape::Chat {
            let (_, actual) = read(
                reader,
                session,
                &AttachmentSelection::default(),
                Some(folder),
                cancel,
            )?;
            if actual != expected {
                return Err(changed());
            }
        } else if expected.is_some() {
            return Err(changed());
        }
        Ok(())
    }

    fn restore(
        &self,
        reader: &Connection,
        root: &StoredTree,
        ids: &mut TransferIds,
        files: &AttachmentSelection,
        activate: bool,
        chat: Option<(RepoMountId, ChatVersions)>,
        cancel: &CancellationToken,
    ) -> Result<TransferFiles, TransferError> {
        check_cancel(cancel)?;
        let (rows, receipt): (Vec<Attachment>, Option<AdmittedSeed>) =
            read_transfer_file(root, "inventory")?;
        let (destination, versions) = chat.unzip();
        let mount = versions.as_ref().map(|versions| versions.mount);
        if inventory(&rows, ids.source, files, mount, cancel)? != versions {
            return Err(changed());
        }
        if let Some(seed) = &receipt {
            seed::check_plan(seed, files, &rows, cancel, |hash, _| staged(root, hash))?;
        }
        let previews = rows
            .iter()
            .filter(|row| row.preview_of.is_some())
            .map(hash)
            .collect::<Result<HashSet<_>, _>>()?;
        let mut statements = Vec::new();
        if let Some(mount) = destination {
            // Numbering starts at one on the freshly reserved chat mount.
            // Keep this true through the same commit that makes it current.
            const EMPTY: &str = "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM artifact_manifests
                     WHERE repo_mount_id=? AND workspace_path IS NOT NULL)";
            if !reader.prepare(EMPTY)?.exists([mount.to_string()])? {
                return Err(changed());
            }
            statements.push(WriteStatement {
                sql: EMPTY.into(),
                bindings: StatementBindings::Positional(vec![mount.to_string().into()]),
                expected_row_count: Some(1),
            });
        }
        let mut holds = Vec::new();
        let mut verified = HashMap::<ContentHash, Payload>::new();
        let mut shared = HashMap::new();
        for mut row in rows {
            check_cancel(cancel)?;
            let hash = hash(&row)?;
            let size = row.manifest.size.get();
            if let Some(payload) = verified.get(&hash) {
                payload.check(&row)?;
            } else {
                let input = staged(root, &hash)?;
                let (input, payload) =
                    Payload::inspect(input, &hash, size, previews.contains(&hash), cancel)?;
                payload.check(&row)?;
                root.verify()?;
                let hold = OBJECTS
                    .try_acquire(self.object_path_of(&hash))
                    .map_err(|_wait| io::Error::from(io::ErrorKind::WouldBlock))?;
                let canceled = || cancel.is_cancelled();
                if let Some(stored) = self.open(&hash, Some(size)).none_if_missing()? {
                    self.confirm_object(&hash, stored, size, canceled)?;
                } else {
                    let name = PathBuf::from(format!("prepared-{}", hash.hex()));
                    let spool = Spool::prepare_transfer(root, &name, &hash, size, input, canceled)?;
                    if activate {
                        self.move_into_store(&spool, &hash, size)?;
                    }
                }
                if activate {
                    holds.push(hold);
                }
                verified.insert(hash.clone(), payload);
            }
            let workspace = match (&row.workspace_path, &destination) {
                (None, _) | (Some(ChatEntry::Root), Some(_)) => None,
                (Some(_), None) => return Err(changed()),
                (Some(ChatEntry::Relative(path)), Some(mount)) => Some(ChatFolderPath {
                    repo_mount_id: *mount,
                    path: managed_name(path.as_str().to_owned()).ok_or_else(changed)?,
                }),
            };
            let original = row.manifest.id;
            let id = if ids.destination != ids.source {
                ArtifactId::new(&ids.map(original)).map_err(invalid_field)?
            } else if row.workspace_path.is_some()
                && !files.required.contains(&original)
                && !files.published.contains(&original)
            {
                // The session carries the folder's history but has no event
                // naming this version. Never move a sibling's existing row
                // when the session returns to a machine that still holds it.
                let fresh = mint_artifact_id();
                shared.insert(original, fresh);
                fresh
            } else if let Some((parent, _)) = &mut row.preview_of
                && let Some(fresh) = shared.get(parent)
            {
                *parent = *fresh;
                mint_artifact_id()
            } else {
                if row.manifest.session_id != ids.source {
                    return Err(changed());
                }
                if existing(reader, &row, files, workspace.as_ref(), &mut statements)? {
                    continue;
                }
                original
            };
            append(&mut statements, row, id, hash, ids, workspace)?;
        }
        // A returning manifest may already exist, but its private companion still
        // needs verification and its receipt must agree with the original admission.
        let transcript =
            self.restore_seed(reader, root, ids, receipt.as_ref(), &mut statements, cancel)?;
        root.verify()?;
        Ok(TransferFiles {
            statements,
            holds: Box::new(holds),
            transcript,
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
        .map_err(invalid_field)?;
    let run_id = manifest
        .run_id
        .map(|run| RunId::new(&ids.map(run)))
        .transpose()
        .map_err(invalid_field)?;
    let plan_id = row
        .plan
        .map(|id| PlanId::new(&ids.map(id)))
        .transpose()
        .map_err(invalid_field)?;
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
