//! Binds each attachment a message carries to the stored copy its manifest names, in the order the
//! sender staged them. An attachment that can no longer be bound keeps its place as an unresolved
//! marker naming why, so the list never shortens and the recipient reads which file is missing: a
//! damaged row marks its own file and is logged, and never fails the read of the others.

use std::error::Error;
use std::sync::{Arc, LazyLock};

use futures::FutureExt;
use futures::future::BoxFuture;
use rusqlite::{Connection, OptionalExtension, named_params};
use sidekicks_contracts::artifacts::attachment_reference::{
    UnresolvedAttachmentCause, UnresolvedAttachmentMarker,
};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
use sidekicks_provider::driver::attachments::{
    AttachmentReadError, AttachmentResolver, PictureMarks, ProviderAttachment, ResolvedAttachment,
};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{
    optional_safe_int_column, optional_text_column, safe_int_column, text_column,
};

use crate::payload_store::{ContentHash, PayloadStore, changed_payload};
use crate::read::PAYLOAD_MATCH;
use crate::refusals::ArtifactError;
use crate::validation::{MANIFEST_FILE_NAME_SQL, MANIFEST_MARKS_SQL};

// The manifest's newest payload reference within the message's session, with its size and the
// file name the manifest records; a manifest whose payload was reclaimed has none.
static SELECT_PAYLOAD_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT CASE WHEN {PAYLOAD_MATCH} THEN refs.storage_path END,
        refs.media_type, refs.size_bytes, {MANIFEST_FILE_NAME_SQL},
    {MANIFEST_MARKS_SQL}, json_array_length({MANIFEST_MARKS_SQL}, '$.marks')
  FROM artifact_manifests AS manifests
  JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifests.id
  WHERE manifests.id = @artifactId AND manifests.session_id = @sessionId
    AND manifests.first_page_of IS NULL
  ORDER BY refs.created_at DESC, refs.id DESC
  LIMIT 1"
    )
});

// The file name a manifest within its session records, where it records one as text.
static SELECT_FILE_NAME_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT {MANIFEST_FILE_NAME_SQL} FROM artifact_manifests
  WHERE id = @artifactId AND session_id = @sessionId AND first_page_of IS NULL"
    )
});

/// A stored media type or file name that does not fit its type, which no write stores.
#[derive(Debug, thiserror::Error)]
#[error("the stored {0} does not fit its type")]
pub(crate) struct StoredTextUnfit(
    /// What the stored text was to be: a media type, a file name.
    pub(crate) &'static str,
);

/// One attachment's stored payload as its row names it.
struct StoredPayload {
    content_hash: ContentHash,
    media_type: NonEmptyText,
    size_bytes: SafeInt<0>,
    file_name: Option<BoundedText<1, FILE_PATH_MAX_LEN>>,
    marks: Option<PictureMarks>,
}

/// Resolves a message's attachments against the session's manifests and the payload store.
pub struct ArtifactAttachmentResolver {
    reads: Arc<DatabaseReadPool>,
    payloads: Arc<PayloadStore>,
}

impl ArtifactAttachmentResolver {
    /// A resolver reading through the daemon's read pool and naming paths in `payloads`.
    pub fn new(reads: Arc<DatabaseReadPool>, payloads: Arc<PayloadStore>) -> Self {
        Self { reads, payloads }
    }

    // Each id bound to its stored copy, named as it was sent or by its id where its manifest
    // records no name; the `deleted` marker where the session holds no payload for it, and the
    // `unreadable` marker where its row is damaged or storage is unsafe to open. One row per
    // id, so a single file is a short read and a list of several, a whole queue's among them, a
    // long one.
    async fn resolve(
        &self,
        session_id: SessionId,
        artifact_ids: Vec<ArtifactId>,
    ) -> Result<Vec<ProviderAttachment>, ArtifactError> {
        let payloads = Arc::clone(&self.payloads);
        let length = if artifact_ids.len() > 1 {
            ReadLength::Long
        } else {
            ReadLength::Short
        };
        self.reads
            .read(length, move |connection| {
                artifact_ids
                    .into_iter()
                    .map(|artifact_id| {
                        let stored = match read_stored_payload(
                            connection,
                            &session_id,
                            &artifact_id,
                        ) {
                            Ok(stored) => stored,
                            Err(ArtifactError::Database(error)) if is_damaged_value(&error) => {
                                tracing::warn!(
                                    session_id = %session_id,
                                    artifact_id = %artifact_id,
                                    error = &error as &(dyn Error + 'static),
                                    "a message's file is marked unreadable: its stored row does \
                                     not read"
                                );
                                return Ok(unresolved(
                                    artifact_id,
                                    UnresolvedAttachmentCause::Unreadable,
                                ));
                            }
                            Err(error) => return Err(error),
                        };
                        let Some(stored) = stored else {
                            return Ok(unresolved(artifact_id, UnresolvedAttachmentCause::Deleted));
                        };
                        let length = stored.size_bytes.get();
                        if let Err(error) = payloads.open(&stored.content_hash, Some(length)) {
                            tracing::warn!(
                                %session_id, %artifact_id, %error,
                                "a message's stored file is unreadable"
                            );
                            return Ok(unresolved(
                                artifact_id,
                                UnresolvedAttachmentCause::Unreadable,
                            ));
                        }
                        Ok(ProviderAttachment::Resolved(ResolvedAttachment {
                            artifact_id,
                            path: payloads.object_path_of(&stored.content_hash),
                            file_name: stored.file_name.unwrap_or_else(|| {
                                BoundedText::new(artifact_id.text().as_str().to_owned())
                                    .expect("an artifact id is a name that fits")
                            }),
                            media_type: stored.media_type,
                            size_bytes: stored.size_bytes,
                            marks: stored.marks,
                        }))
                    })
                    .collect()
            })
            .await
    }
}

/// The file name the manifest `artifact_id` of `session_id` records, read on `connection`; `None`
/// when the session holds no such manifest or its name is not text. Fails as SQLite does.
pub fn read_manifest_file_name(
    connection: &Connection,
    session_id: &SessionId,
    artifact_id: &ArtifactId,
) -> rusqlite::Result<Option<String>> {
    let file_name = connection
        .prepare_cached(&SELECT_FILE_NAME_SQL)?
        .query_row(
            named_params! {
                "@artifactId": artifact_id.text().as_str(),
                "@sessionId": session_id.text().as_str(),
            },
            |row| row.get(0),
        )
        .optional()?;
    Ok(file_name.flatten())
}

impl AttachmentResolver for ArtifactAttachmentResolver {
    fn resolve_attachments(
        &self,
        session_id: SessionId,
        artifact_ids: Vec<ArtifactId>,
    ) -> BoxFuture<'_, Result<Vec<ProviderAttachment>, AttachmentReadError>> {
        async move {
            self.resolve(session_id, artifact_ids)
                .await
                .map_err(attachment_error)
        }
        .boxed()
    }

    fn read_inline<'a>(
        &'a self,
        session_id: SessionId,
        file: &'a ResolvedAttachment,
    ) -> BoxFuture<'a, Result<Vec<u8>, AttachmentReadError>> {
        async move {
            let id = file.artifact_id;
            let stored = self
                .reads
                .read(ReadLength::Short, move |connection| {
                    read_stored_payload(connection, &session_id, &id)
                })
                .await
                .map_err(attachment_error)?
                .filter(|stored| {
                    file.path == self.payloads.object_path_of(&stored.content_hash)
                        && file.size_bytes == stored.size_bytes
                        && file.media_type == stored.media_type
                })
                .ok_or_else(|| attachment_error(changed_payload().into()))?;
            self.payloads
                .read_bytes(&stored.content_hash, stored.size_bytes.get(), None)
                .await
                .map_err(attachment_error)
        }
        .boxed()
    }
}

fn attachment_error(error: ArtifactError) -> AttachmentReadError {
    if matches!(error, ArtifactError::Read(DatabaseReadError::Closed)) {
        AttachmentReadError::StoreClosed
    } else {
        AttachmentReadError::Failed(Box::new(error))
    }
}

// The marker in the place of `artifact_id`, which could not be bound for `cause`.
fn unresolved(artifact_id: ArtifactId, cause: UnresolvedAttachmentCause) -> ProviderAttachment {
    ProviderAttachment::Unresolved(UnresolvedAttachmentMarker {
        artifact_id,
        cause,
        file_name: None,
        mime_type: None,
        size_bytes: None,
    })
}

// Whether `error`, a read of one row, is a stored value that does not read as its type, which
// only a damaged row holds, rather than SQLite failing the read.
fn is_damaged_value(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
    )
}

// The newest payload of `artifact_id` within `session_id`, with its size and the file name its
// manifest records; a file name that is not text reads as none. Fails as SQLite does, or when a
// stored key is no content hash, a stored size no safe integer, or a stored media type or file
// name does not fit its type.
fn read_stored_payload(
    connection: &Connection,
    session_id: &SessionId,
    artifact_id: &ArtifactId,
) -> Result<Option<StoredPayload>, ArtifactError> {
    Ok(connection
        .prepare_cached(&SELECT_PAYLOAD_SQL)?
        .query_row(
            named_params! {
                "@artifactId": artifact_id.text().as_str(),
                "@sessionId": session_id.text().as_str(),
            },
            |row| {
                Ok(StoredPayload {
                    content_hash: text_column(row, 0, ContentHash::from_stored)?,
                    media_type: text_column(row, 1, |text| {
                        NonEmptyText::new(text).ok_or(StoredTextUnfit("media type"))
                    })?,
                    size_bytes: safe_int_column(row, 2)?,
                    marks: match optional_safe_int_column(row, 5)? {
                        None => None,
                        Some(count) => Some(PictureMarks {
                            count,
                            text: row.get(4)?,
                        }),
                    },
                    file_name: optional_text_column(row, 3, |text| {
                        BoundedText::new(text).ok_or(StoredTextUnfit("file name"))
                    })?,
                })
            },
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use sidekicks_contracts::artifacts::attachment_reference::{
        UnresolvedAttachmentCause, UnresolvedAttachmentMarker,
    };
    use sidekicks_contracts::artifacts::id::ArtifactId;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
    use sidekicks_provider::driver::attachments::{
        AttachmentResolver, ProviderAttachment, ResolvedAttachment,
    };
    use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
    use sidekicks_store::database::writer::test_file::test_session_id;

    use super::ArtifactAttachmentResolver;
    use crate::id::mint_artifact_id;
    use crate::test_store::ArtifactTestStore;

    /// A manifest of another session never binds, so one session cannot read another's file; the
    /// session's own binds in its place, a missing one keeps its place as a marker, and one whose
    /// stored row is damaged is marked unreadable without failing the read of the others.
    #[tokio::test]
    async fn binds_only_the_sessions_own_manifests_in_staging_order() {
        let store = ArtifactTestStore::open().await;
        let content_hash = store.store_unreferenced(b"notes", "notes").await;
        let own = mint_artifact_id();
        let others = mint_artifact_id();
        let missing = mint_artifact_id();
        let damaged = mint_artifact_id();
        let other_session = test_session_id();
        let session_text = store.session_id.text();
        let mut statements = manifest_rows(
            &own,
            session_text.as_str(),
            content_hash.as_str(),
            content_hash.as_str(),
        );
        statements.extend(manifest_rows(
            &others,
            other_session.text().as_str(),
            content_hash.as_str(),
            content_hash.as_str(),
        ));
        statements.extend(manifest_rows(
            &damaged,
            session_text.as_str(),
            content_hash.as_str(),
            "not a content hash",
        ));
        store
            .writer
            .write(statements)
            .await
            .expect("the test writes two manifests");
        let resolver = ArtifactAttachmentResolver::new(store.reads.clone(), store.payloads.clone());

        let attachments = resolver
            .resolve_attachments(store.session_id, vec![others, damaged, own, missing])
            .await
            .expect("the resolver reads the store");

        assert_eq!(
            attachments,
            vec![
                ProviderAttachment::Unresolved(UnresolvedAttachmentMarker {
                    artifact_id: others,
                    cause: UnresolvedAttachmentCause::Deleted,
                    file_name: None,
                    mime_type: None,
                    size_bytes: None,
                }),
                ProviderAttachment::Unresolved(UnresolvedAttachmentMarker {
                    artifact_id: damaged,
                    cause: UnresolvedAttachmentCause::Unreadable,
                    file_name: None,
                    mime_type: None,
                    size_bytes: None,
                }),
                ProviderAttachment::Resolved(ResolvedAttachment {
                    artifact_id: own,
                    path: store.payloads.object_path_of(&content_hash),
                    file_name: BoundedText::new("notes.txt".to_owned())
                        .expect("the test's name fits"),
                    media_type: NonEmptyText::new("text/plain".to_owned())
                        .expect("the test's media type fits"),
                    marks: None,
                    size_bytes: SafeInt::new(5).expect("the test's size is a safe integer"),
                }),
                ProviderAttachment::Unresolved(UnresolvedAttachmentMarker {
                    artifact_id: missing,
                    cause: UnresolvedAttachmentCause::Deleted,
                    file_name: None,
                    mime_type: None,
                    size_bytes: None,
                }),
            ]
        );
    }

    // A manifest of `session_id` with one payload reference stored under `storage_path`, named
    // `notes.txt`.
    fn manifest_rows(
        artifact_id: &ArtifactId,
        session_id: &str,
        hash: &str,
        storage_path: &str,
    ) -> Vec<WriteStatement> {
        let artifact_text = artifact_id.text();
        vec![
            WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO artifact_manifests (id, session_id, artifact_type,
                       content_hash, size_bytes, metadata, created_at)
                     VALUES (@id, @sessionId, 'file', @hash, 5,
                       '{\"fileName\":\"notes.txt\"}', '2026-10-18T09:00:00.000Z')",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", artifact_text.as_str()),
                    text_binding("@sessionId", session_id),
                    text_binding("@hash", hash),
                ]),
                expected_row_count: Some(1),
            },
            WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO artifact_payload_refs (id, manifest_id, storage_path, media_type,
                       size_bytes, created_at)
                     VALUES (@id, @id, @path, 'text/plain', 5, '2026-10-18T09:00:00.000Z')",
                ),
                bindings: StatementBindings::Named(vec![
                    text_binding("@id", artifact_text.as_str()),
                    text_binding("@path", storage_path),
                ]),
                expected_row_count: Some(1),
            },
        ]
    }
}
