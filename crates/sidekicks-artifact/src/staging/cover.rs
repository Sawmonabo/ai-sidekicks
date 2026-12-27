//! Replace only the unsent picture. Send, remove and a second cover compete for its staged row.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::session::draft::{
    SessionAttachmentCoverRequest, SessionAttachmentSummary,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::attachments::PictureRefusal;
use sidekicks_session::draft_store::replace_attachment_statement;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{safe_int_column, text_column};

use super::StagedAttachmentStore;
use crate::attachment_resolver::StoredTextUnfit;
use crate::detection::detect_media_type;
use crate::id::mint_artifact_id;
use crate::manifest_write::{PublishedManifest, manifest_created_at, published_manifest_write};
use crate::payload_store::ContentHash;
use crate::read::PAYLOAD_MATCH;
use crate::refusals::{ArtifactError, artifact_not_found};
use crate::validation::{MANIFEST_FILE_NAME_SQL, attachment_metadata};

static PICTURE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT refs.storage_path, refs.size_bytes, refs.pixel_width, refs.pixel_height,
        {MANIFEST_FILE_NAME_SQL}
     FROM session_staged_attachments AS staged
     JOIN artifact_manifests AS manifests ON manifests.id = staged.artifact_id
        AND manifests.session_id = staged.session_id
     JOIN artifact_payload_refs AS refs ON refs.manifest_id = manifests.id
        AND {PAYLOAD_MATCH}
     WHERE manifests.id = ?1 AND manifests.session_id = ?2
        AND refs.pixel_width IS NOT NULL AND refs.pixel_height IS NOT NULL"
    )
});

impl StagedAttachmentStore {
    /// Finds the session whose strip owns the id. A sent, removed or unknown id is not found.
    pub async fn picture_session(&self, id: ArtifactId) -> Result<SessionId, ArtifactError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                reader
                    .prepare_cached(
                        "SELECT manifests.session_id FROM artifact_manifests AS manifests
                         JOIN session_staged_attachments AS staged
                           ON staged.session_id = manifests.session_id
                             AND staged.artifact_id = manifests.id
                         WHERE manifests.id = ?1",
                    )?
                    .query_row([id.text().as_str()], |row| {
                        text_column(row, 0, |text| SessionId::new(&text))
                    })
                    .optional()?
                    .ok_or_else(|| ArtifactError::from(artifact_not_found(id, None)))
            })
            .await
    }

    /// Writes a new, metadata-free picture, replacing the staged and draft references atomically.
    /// Refuses a non-picture or a file no longer staged without changing the store.
    pub async fn cover(
        &self,
        session: SessionId,
        request: SessionAttachmentCoverRequest,
        limit: Option<PictureRefusal>,
    ) -> Result<SessionAttachmentSummary, ArtifactError> {
        let previous = request.attachment_id;
        let (source, length, size, file_name) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                reader
                    .prepare_cached(&PICTURE_SQL)?
                    .query_row([previous.text().as_str(), session.text().as_str()], |row| {
                        Ok((
                            text_column(row, 0, ContentHash::from_stored)?,
                            safe_int_column::<0>(row, 1)?,
                            ArtifactPictureSize {
                                width: safe_int_column(row, 2)?,
                                height: safe_int_column(row, 3)?,
                            },
                            text_column(row, 4, |text| {
                                BoundedText::new(text).ok_or(StoredTextUnfit("file name"))
                            })?,
                        ))
                    })
                    .optional()?
                    .ok_or_else(|| ArtifactError::from(artifact_not_found(previous, None)))
            })
            .await?;
        let pipeline = &self.ingest.pipeline;
        let covered = pipeline
            .worker
            .cover(
                pipeline.payloads.open_file(&source, length.get(), None),
                length.get(),
                size,
                source.clone(),
                request.boxes.into_vec(),
                Arc::clone(&pipeline.admission),
            )
            .await?;
        let format = detect_media_type(&covered.leading_bytes)
            .expect("the worker's output was checked as a picture");
        let media_type = format.media_type();
        if let Some(sentence) =
            limit.and_then(|limit| (limit.refusal)(media_type, covered.size_bytes.get()))
        {
            return Err(DomainError::new(sentence, RefusalCode::SessionAttachmentRefused).into());
        }
        let next = mint_artifact_id();
        let manifest = PublishedManifest {
            artifact_id: next,
            session_id: session,
            run_id: None,
            created_by: None,
            client_idempotency_key: None,
            artifact_type: ArtifactType::File,
            content_hash: covered.content_hash,
            size_bytes: covered.size_bytes,
            media_type: media_type.to_owned(),
            natural_size: Some(size),
            preview: None,
            // Element hit text in a marked page can repeat what the person just covered.
            metadata: attachment_metadata(&file_name, None),
            workspace_path: None,
            plan_id: None,
            created_at: manifest_created_at(self.ingest.clock.as_ref()),
        };
        pipeline
            .store(
                Some(covered.spool.to_path_buf()),
                manifest,
                |manifest| async {
                    let mut write = published_manifest_write(manifest);
                    let now = &write.manifest.created_at;
                    write.statements.push(WriteStatement {
                        sql: Cow::Borrowed(
                            "UPDATE session_staged_attachments
                    SET artifact_id = @next, staged_at = @now
                    WHERE session_id = @session AND artifact_id = @previous",
                        ),
                        bindings: StatementBindings::Named(vec![
                            text_binding("@session", session.text().as_str()),
                            text_binding("@previous", previous.text().as_str()),
                            text_binding("@next", next.text().as_str()),
                            text_binding("@now", now.as_str()),
                        ]),
                        expected_row_count: Some(1),
                    });
                    write
                        .statements
                        .push(replace_attachment_statement(session, previous, next, now));
                    for sql in [
                        "DELETE FROM artifact_payload_refs WHERE manifest_id = @previous",
                        "DELETE FROM artifact_manifests WHERE id = @previous",
                    ] {
                        write.statements.push(WriteStatement {
                            sql: Cow::Borrowed(sql),
                            bindings: StatementBindings::Named(vec![text_binding(
                                "@previous",
                                previous.text().as_str(),
                            )]),
                            expected_row_count: Some(1),
                        });
                    }
                    match write.append(&self.ingest.appender, None).await {
                        Err(ArtifactError::Append(error))
                            if error.refused_statement_index().is_some() =>
                        {
                            Err(artifact_not_found(previous, None).into())
                        }
                        result => result,
                    }
                },
            )
            .await?;
        pipeline
            .payloads
            .reclaim_unreferenced(&self.reads, [source])
            .await;
        Ok(SessionAttachmentSummary {
            artifact_id: next,
            file_name,
            mime_type: NonEmptyText::new(media_type.to_owned())
                .expect("a picture has a media type"),
            size_bytes: covered.size_bytes,
            mark_count: None,
        })
    }
}
