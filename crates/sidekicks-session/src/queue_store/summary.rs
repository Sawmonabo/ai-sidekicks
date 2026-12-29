//! Each stored item's sender, recipient and pending row, each message's files read with the rows
//! in one call: a file as the daemon holds it, or the marker in its place where its stored copy no
//! longer reads.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;

use sidekicks_contracts::artifacts::attachment_reference::MessageAttachmentSummary;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::summary::{
    QueueCompactionSummary, QueueItemSummary, QueueMessageSummary, QueuePlanMessageSummary,
    QueueReviewSummary,
};
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::session::draft::SessionAttachmentSummary;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_provider::driver::attachments::{
    AttachmentReadError, AttachmentResolver, ProviderAttachment, ResolvedAttachment,
    resolve_message_attachments,
};

use crate::queue_store::{
    HelperFollowup, QueueItemBody, QueueItemRecord, QueueMessageBody, RecordedQueueItemState,
};

/// The read of a queue's message files failed, so its stored items could not be read as the
/// pending rows a screen draws; the resolver's own failure is kept beneath.
#[derive(Debug, thiserror::Error)]
#[error("the queued messages' files could not be read")]
pub struct QueueItemSummaryReadError(#[source] pub AttachmentReadError);

/// The pending rows a screen draws for `records`, all of `session_id`, in their order, each
/// message's files in its own staging order, and each waiting compaction `compacting` holds read
/// as running now: every message's files are bound in one call to `resolver`, which nothing asks
/// when no message carries a file. Fails with [`QueueItemSummaryReadError`] when the files cannot
/// be read.
pub async fn read_queue_item_summaries<Hasher: BuildHasher>(
    resolver: &dyn AttachmentResolver,
    session_id: &SessionId,
    records: Vec<QueueItemRecord>,
    compacting: &HashSet<QueueItemId, Hasher>,
) -> Result<Vec<QueueItemSummary>, QueueItemSummaryReadError> {
    let mut seen = HashSet::new();
    let artifact_ids: Vec<ArtifactId> = records
        .iter()
        .filter_map(|record| record.body.as_message())
        .flat_map(QueueMessageBody::attachment_ids)
        .filter(|artifact_id| seen.insert(*artifact_id))
        .collect();
    let files = read_attachment_summaries(resolver, session_id, &artifact_ids)
        .await?
        .into_iter()
        .collect();
    Ok(records
        .into_iter()
        .map(|record| summary_of(record, &files, compacting))
        .collect())
}

/// A message's files in staging order with missing files represented in place.
pub async fn read_attachment_summaries(
    resolver: &dyn AttachmentResolver,
    session_id: &SessionId,
    artifact_ids: &[ArtifactId],
) -> Result<Vec<(ArtifactId, MessageAttachmentSummary)>, QueueItemSummaryReadError> {
    Ok(
        resolve_message_attachments(resolver, session_id, artifact_ids)
            .await
            .map_err(QueueItemSummaryReadError)?
            .into_iter()
            .map(attachment_summary_of)
            .collect(),
    )
}

// A bound file as its row draws it, under its own artifact id; the path the provider reads stays
// behind.
fn attachment_summary_of(attachment: ProviderAttachment) -> (ArtifactId, MessageAttachmentSummary) {
    match attachment {
        ProviderAttachment::Resolved(ResolvedAttachment {
            artifact_id,
            file_name,
            media_type,
            size_bytes,
            marks,
            ..
        }) => {
            let summary = SessionAttachmentSummary {
                artifact_id,
                file_name,
                mime_type: media_type,
                size_bytes,
                mark_count: marks.map(|marks| marks.count),
            };
            (artifact_id, MessageAttachmentSummary::Stored(summary))
        }
        ProviderAttachment::Unresolved(marker) => (
            marker.artifact_id,
            MessageAttachmentSummary::Unresolved(marker),
        ),
    }
}

impl QueueItemRecord {
    /// Only a person's text has a draft destination.
    pub fn person_message(&self) -> Option<&QueueMessageBody> {
        self.device_id.as_ref().and_then(|_| self.body.as_message())
    }

    /// A person's helper message physically sent to the owning conversation.
    pub fn relay(&self) -> Option<&HelperFollowup> {
        self.person_message()?.followup.as_deref()
    }

    /// Whether a lead hold or a change of lead turn affects this message.
    pub fn goes_to_lead(&self) -> bool {
        self.child_handle.is_none()
            || self
                .body
                .as_message()
                .and_then(|message| message.followup.as_ref())
                .is_some_and(|followup| followup.through_lead)
    }
}

impl QueueItemBody {
    /// A native helper's message and its hand-back belong to the helper's own transcript,
    /// even when its parent delivers the instruction.
    pub fn transcript_run_id(&self, target: Option<RunId>) -> Option<RunId> {
        self.as_message()
            .and_then(|body| body.followup.as_ref())
            .map(|followup| followup.child_run_id)
            .or(target)
    }

    /// The key the client sent into this session. An original plan message uses a plan id or a
    /// hand-off key from another session for deduplication alone.
    pub fn client_send_key(&self, key: Option<ClientUuid>) -> Option<ClientUuid> {
        key.filter(|_| {
            !matches!(
                self,
                Self::PlanMessage {
                    is_retry: false,
                    ..
                }
            )
        })
    }
}

// The pending row a screen draws for `record`, its message's files taken from `files` by id and
// a waiting compaction read as running where `compacting` holds it.
fn summary_of<Hasher: BuildHasher>(
    record: QueueItemRecord,
    files: &HashMap<ArtifactId, MessageAttachmentSummary>,
    compacting: &HashSet<QueueItemId, Hasher>,
) -> QueueItemSummary {
    let QueueItemRecord {
        id,
        client_idempotency_key,
        state,
        body,
        child_handle,
        position,
        sent_now_id,
        created_at,
        updated_at,
        ..
    } = record;
    let client_idempotency_key = body.client_send_key(client_idempotency_key);
    let is_sent_now = sent_now_id.is_some();
    match body {
        QueueItemBody::Message(message) => {
            let content = message.content;
            let attachments = message.attachments.map(|list| {
                list.0
                    .iter()
                    .map(|artifact_id| {
                        files
                            .get(artifact_id)
                            .cloned()
                            .expect("the resolver answers every id it was asked")
                    })
                    .collect()
            });
            QueueItemSummary::Message(match state {
                RecordedQueueItemState::Queued => QueueMessageSummary::Queued {
                    id,
                    client_idempotency_key,
                    position,
                    content,
                    attachments,
                    agents: message.agent_picks,
                    skills: message.skill_picks,
                    mentions: message.mentions,
                    file_mentions: message.file_mentions,
                    output_speed_for_turn: message.output_speed_for_turn,
                    workspace_id: message.workspace_id,
                    child_handle,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::Admitted => QueueMessageSummary::Admitted {
                    id,
                    client_idempotency_key,
                    position,
                    content,
                    attachments,
                    skills: message.skill_picks,
                    agents: Vec::new(),
                    mentions: message.mentions,
                    file_mentions: message.file_mentions,
                    output_speed_for_turn: message.output_speed_for_turn,
                    workspace_id: message.workspace_id,
                    child_handle,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::Superseded => QueueMessageSummary::Superseded {
                    id,
                    client_idempotency_key,
                    position,
                    content,
                    attachments,
                    skills: message.skill_picks,
                    agents: Vec::new(),
                    mentions: message.mentions,
                    file_mentions: message.file_mentions,
                    output_speed_for_turn: message.output_speed_for_turn,
                    workspace_id: message.workspace_id,
                    child_handle,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::Canceled => QueueMessageSummary::Canceled {
                    id,
                    client_idempotency_key,
                    position,
                    content,
                    attachments,
                    skills: message.skill_picks,
                    agents: Vec::new(),
                    mentions: message.mentions,
                    file_mentions: message.file_mentions,
                    output_speed_for_turn: message.output_speed_for_turn,
                    workspace_id: message.workspace_id,
                    child_handle,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::NotDelivered { reason } => {
                    QueueMessageSummary::NotDelivered {
                        id,
                        client_idempotency_key,
                        position,
                        content,
                        attachments,
                        skills: message.skill_picks,
                        agents: Vec::new(),
                        mentions: message.mentions,
                        file_mentions: message.file_mentions,
                        output_speed_for_turn: message.output_speed_for_turn,
                        workspace_id: message.workspace_id,
                        child_handle,
                        is_sent_now,
                        created_at,
                        updated_at,
                        not_delivered_reason: reason,
                        handed_back_reason: None,
                    }
                }
                RecordedQueueItemState::HandedBack { reason } => QueueMessageSummary::HandedBack {
                    id,
                    client_idempotency_key,
                    position,
                    content,
                    attachments,
                    skills: message.skill_picks,
                    agents: Vec::new(),
                    mentions: message.mentions,
                    file_mentions: message.file_mentions,
                    output_speed_for_turn: message.output_speed_for_turn,
                    workspace_id: message.workspace_id,
                    child_handle,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: reason,
                },
            })
        }
        // A review waits only on the lead's queue, which no child handle names.
        QueueItemBody::Review { target } => QueueItemSummary::Review(match state {
            RecordedQueueItemState::Queued => QueueReviewSummary::Queued {
                id,
                client_idempotency_key,
                position,
                target,
                is_sent_now,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::Admitted => QueueReviewSummary::Admitted {
                id,
                client_idempotency_key,
                position,
                target,
                is_sent_now,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::Superseded => QueueReviewSummary::Superseded {
                id,
                client_idempotency_key,
                position,
                target,
                is_sent_now,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::Canceled => QueueReviewSummary::Canceled {
                id,
                client_idempotency_key,
                position,
                target,
                is_sent_now,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::NotDelivered { reason } => QueueReviewSummary::NotDelivered {
                id,
                client_idempotency_key,
                position,
                target,
                is_sent_now,
                created_at,
                updated_at,
                not_delivered_reason: reason,
                handed_back_reason: None,
            },
            RecordedQueueItemState::HandedBack { reason } => QueueReviewSummary::HandedBack {
                id,
                client_idempotency_key,
                position,
                target,
                is_sent_now,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: reason,
            },
        }),
        // A compaction waits only on the lead's queue, and carries its place and whether it runs now.
        QueueItemBody::Compaction {} => QueueItemSummary::Compaction(match state {
            RecordedQueueItemState::Queued => QueueCompactionSummary::Queued {
                id,
                client_idempotency_key,
                position,
                is_sent_now,
                is_compacting: compacting.contains(&id),
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::Admitted => QueueCompactionSummary::Admitted {
                id,
                client_idempotency_key,
                position,
                is_sent_now,
                is_compacting: false,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::Superseded => QueueCompactionSummary::Superseded {
                id,
                client_idempotency_key,
                position,
                is_sent_now,
                is_compacting: false,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::Canceled => QueueCompactionSummary::Canceled {
                id,
                client_idempotency_key,
                position,
                is_sent_now,
                is_compacting: false,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: None,
            },
            RecordedQueueItemState::NotDelivered { reason } => {
                QueueCompactionSummary::NotDelivered {
                    id,
                    client_idempotency_key,
                    position,
                    is_sent_now,
                    is_compacting: false,
                    created_at,
                    updated_at,
                    not_delivered_reason: reason,
                    handed_back_reason: None,
                }
            }
            RecordedQueueItemState::HandedBack { reason } => QueueCompactionSummary::HandedBack {
                id,
                client_idempotency_key,
                position,
                is_sent_now,
                is_compacting: false,
                created_at,
                updated_at,
                not_delivered_reason: None,
                handed_back_reason: reason,
            },
        }),
        // Retries repeat only the public label. The provider receives the original queued text.
        QueueItemBody::PlanMessage { plan_message, .. } => {
            let content = MessageText::new(plan_message.kind.label().to_owned())
                .expect("the plan label contains no NUL");
            QueueItemSummary::PlanMessage(match state {
                RecordedQueueItemState::Queued => QueuePlanMessageSummary::Queued {
                    content,
                    id,
                    client_idempotency_key,
                    position,
                    plan_message,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::Admitted => QueuePlanMessageSummary::Admitted {
                    content,
                    id,
                    client_idempotency_key,
                    position,
                    plan_message,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::Superseded => QueuePlanMessageSummary::Superseded {
                    content,
                    id,
                    client_idempotency_key,
                    position,
                    plan_message,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::Canceled => QueuePlanMessageSummary::Canceled {
                    content,
                    id,
                    client_idempotency_key,
                    position,
                    plan_message,
                    is_sent_now,
                    created_at,
                    updated_at,
                    not_delivered_reason: None,
                    handed_back_reason: None,
                },
                RecordedQueueItemState::NotDelivered { reason } => {
                    QueuePlanMessageSummary::NotDelivered {
                        content,
                        id,
                        client_idempotency_key,
                        position,
                        plan_message,
                        is_sent_now,
                        created_at,
                        updated_at,
                        not_delivered_reason: reason,
                        handed_back_reason: None,
                    }
                }
                RecordedQueueItemState::HandedBack { reason } => {
                    QueuePlanMessageSummary::HandedBack {
                        content,
                        id,
                        client_idempotency_key,
                        position,
                        plan_message,
                        is_sent_now,
                        created_at,
                        updated_at,
                        not_delivered_reason: None,
                        handed_back_reason: reason,
                    }
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::Mutex;

    use futures::FutureExt as _;
    use futures::future::BoxFuture;
    use sidekicks_contracts::artifacts::attachment_reference::{
        AttachmentReferenceList, MessageAttachmentSummary, UnresolvedAttachmentCause,
        UnresolvedAttachmentMarker,
    };
    use sidekicks_contracts::artifacts::id::ArtifactId;
    use sidekicks_contracts::run::queue::QueueItemId;
    use sidekicks_contracts::run::queue::summary::{QueueItemSummary, QueueMessageSummary};
    use sidekicks_contracts::session::draft::SessionAttachmentSummary;
    use sidekicks_contracts::session::id::SessionId;
    use sidekicks_contracts::wire::id::mint_uuid_v7;
    use sidekicks_contracts::wire::instant::WireInstant;
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText};
    use sidekicks_provider::driver::attachments::{
        AttachmentReadError, AttachmentResolver, ProviderAttachment, ResolvedAttachment,
    };
    use sidekicks_std::mutex_lock::lock;
    use sidekicks_store::database::writer::test_file::test_session_id;

    use super::read_queue_item_summaries;
    use crate::queue_store::test_items::words;
    use crate::queue_store::{
        QueueItemBody, QueueItemRecord, QueueMessageBody, RecordedQueueItemState,
    };

    /// Binds `stored` to a stored copy and marks every other id deleted, keeping each call's ids.
    struct RecordingResolver {
        stored: ArtifactId,
        calls: Mutex<Vec<Vec<ArtifactId>>>,
    }

    impl AttachmentResolver for RecordingResolver {
        fn resolve_attachments(
            &self,
            _session_id: SessionId,
            artifact_ids: Vec<ArtifactId>,
        ) -> BoxFuture<'_, Result<Vec<ProviderAttachment>, AttachmentReadError>> {
            lock(&self.calls).push(artifact_ids.clone());
            let answers = artifact_ids
                .into_iter()
                .map(|artifact_id| {
                    if artifact_id == self.stored {
                        let SessionAttachmentSummary {
                            file_name,
                            mime_type,
                            size_bytes,
                            ..
                        } = stored_summary(artifact_id);
                        ProviderAttachment::Resolved(ResolvedAttachment {
                            artifact_id,
                            path: PathBuf::from("/payloads/screenshot"),
                            file_name,
                            media_type: mime_type,
                            size_bytes,
                            marks: None,
                        })
                    } else {
                        ProviderAttachment::Unresolved(missing_marker(artifact_id))
                    }
                })
                .collect();
            async move { Ok(answers) }.boxed()
        }

        fn read_inline<'a>(
            &'a self,
            _session_id: SessionId,
            _file: &'a ResolvedAttachment,
        ) -> BoxFuture<'a, Result<Vec<u8>, AttachmentReadError>> {
            async {
                Err(AttachmentReadError::Failed(
                    "queue summaries read only metadata".into(),
                ))
            }
            .boxed()
        }
    }

    /// An edit resends the files this list names, so a file dropped, repeated or moved changes the
    /// message: each message keeps its own files in staging order, a missing one as its marker in
    /// its place, all read in one call that asks for each file once, and none for words alone.
    #[tokio::test]
    async fn each_message_keeps_its_files_in_staging_order_from_one_read() {
        let session_id = test_session_id();
        let stored = mint_artifact_id();
        let missing = mint_artifact_id();
        let resolver = RecordingResolver {
            stored,
            calls: Mutex::default(),
        };
        let records = vec![
            waiting(session_id, 0, with_files("first", &[missing, stored])),
            waiting(session_id, 1, QueueItemBody::Compaction {}),
            waiting(session_id, 2, with_files("second", &[stored])),
        ];

        let summaries = read_queue_item_summaries(&resolver, &session_id, records, &HashSet::new())
            .await
            .expect("the stub answers every file");

        assert_eq!(*lock(&resolver.calls), vec![vec![missing, stored]]);
        let stored_file = MessageAttachmentSummary::Stored(stored_summary(stored));
        let missing_file = MessageAttachmentSummary::Unresolved(missing_marker(missing));
        assert_eq!(
            summaries.iter().map(files_of).collect::<Vec<_>>(),
            vec![
                Some(vec![missing_file, stored_file.clone()]),
                None,
                Some(vec![stored_file]),
            ]
        );

        let words_only = vec![waiting(
            session_id,
            0,
            QueueItemBody::Message(words("only words")),
        )];
        read_queue_item_summaries(&resolver, &session_id, words_only, &HashSet::new())
            .await
            .expect("words alone read without the stub");
        assert_eq!(lock(&resolver.calls).len(), 1);
    }

    fn mint_artifact_id() -> ArtifactId {
        ArtifactId::try_from(mint_uuid_v7()).expect("a minted UUID is an artifact id")
    }

    // The stored file the stub binds, as its row draws it.
    fn stored_summary(artifact_id: ArtifactId) -> SessionAttachmentSummary {
        SessionAttachmentSummary {
            artifact_id,
            file_name: BoundedText::new("screenshot.png".to_owned()).expect("the name fits"),
            mime_type: NonEmptyText::new("image/png".to_owned()).expect("the type fits"),
            mark_count: None,
            size_bytes: SafeInt::new(2048).expect("the size is a safe integer"),
        }
    }

    fn missing_marker(artifact_id: ArtifactId) -> UnresolvedAttachmentMarker {
        UnresolvedAttachmentMarker {
            artifact_id,
            cause: UnresolvedAttachmentCause::Deleted,
            file_name: None,
            mime_type: None,
            size_bytes: None,
        }
    }

    fn with_files(text: &str, files: &[ArtifactId]) -> QueueItemBody {
        QueueItemBody::Message(QueueMessageBody {
            attachments: Some(AttachmentReferenceList(files.to_vec())),
            ..words(text)
        })
    }

    // A waiting item of `session_id`'s lead queue carrying `body` at `position`.
    fn waiting(session_id: SessionId, position: u64, body: QueueItemBody) -> QueueItemRecord {
        let now = WireInstant::now();
        QueueItemRecord {
            id: QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id"),
            session_id,
            device_id: None,
            state: RecordedQueueItemState::Queued,
            body,
            target_run_id: None,
            child_handle: None,
            position: SafeInt::new(position).expect("a test position is a safe integer"),
            client_idempotency_key: None,
            created_at: now.clone(),
            updated_at: now,
            sent_now_id: None,
        }
    }

    // The files a waiting message carries; none for an item that is no message.
    fn files_of(summary: &QueueItemSummary) -> Option<Vec<MessageAttachmentSummary>> {
        match summary {
            QueueItemSummary::Message(QueueMessageSummary::Queued { attachments, .. }) => {
                attachments.clone()
            }
            QueueItemSummary::Message(_)
            | QueueItemSummary::Review(_)
            | QueueItemSummary::Compaction(_)
            | QueueItemSummary::PlanMessage(_) => None,
        }
    }
}
