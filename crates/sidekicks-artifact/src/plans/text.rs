//! A fresh session keeps the original plan artifact even across providers. The private
//! queue item keeps the Markdown actually delivered to the destination. Both outlive the
//! planning session and can outlive the hand-off that authorized them.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::PlanMessageKind;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::port::plan::HandOffPlan;
use sidekicks_session::create::hand_off::{HandOffLead, seed_not_admitted_sql};
use sidekicks_session::queue_store::plan_message::{PlanPrompt, SeedMarkdown};
use sidekicks_session::queue_store::{QueueItemBody, QueueItemReader, RecordedQueueItemState};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{closed_word, safe_int_column, text_column};

use super::service::PlanError;
use crate::payload_store::ContentHash;
use crate::publish::ArtifactPublishService;

// A withdrawal can lose to admission. Only then does reactivation keep the seed.
// A live hand-off with no matching manifest fails the read at the missing id.
static SEED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT m.id, m.content_hash, m.size_bytes, h.plan_id, h.planning_session_id,
                h.client_idempotency_key, h.lead, h.seed_queued
         FROM session_hand_offs AS h
         JOIN sessions AS s ON s.id = h.session_id AND s.state = '{active}'
         LEFT JOIN artifact_manifests AS m
           ON m.session_id = h.session_id AND m.plan_id = h.plan_id AND m.run_id IS NULL
           AND json_extract(m.metadata, '$.sourceSessionId') = h.planning_session_id
         WHERE h.session_id = ?1 AND (h.end_requested = 0 OR NOT ({unadmitted}))",
        active = <&'static str>::from(SessionState::Active),
        unadmitted = seed_not_admitted_sql("h"),
    )
});

/// The original artifact and the one hand-off that can authorize it.
#[derive(PartialEq, Eq)]
pub(super) struct SeedManifest {
    /// The destination's own plan artifact.
    pub(super) artifact: ArtifactId,
    /// The original plan's digest.
    pub(super) hash: ContentHash,
    /// The original plan's length in bytes.
    pub(super) size: SafeInt<0>,
    /// The plan that was handed off.
    pub(super) plan: PlanId,
    /// The session that proposed it.
    pub(super) source: SessionId,
    /// The key of the original seed message.
    pub(super) key: ClientUuid,
    /// The provider chosen for this hand-off.
    pub(super) provider: ProviderId,
}

impl SeedManifest {
    /// Reads the authorized copy and whether the first send has committed.
    pub(super) fn read(
        reader: &Connection,
        session: SessionId,
    ) -> rusqlite::Result<Option<(Self, bool)>> {
        reader
            .prepare_cached(&SEED)?
            .query_one([session.text().as_str()], |row| {
                let lead: HandOffLead = text_column(row, 6, |text| serde_json::from_str(&text))?;
                Ok((
                    Self {
                        artifact: text_column(row, 0, |id| ArtifactId::new(&id))?,
                        hash: text_column(row, 1, ContentHash::from_stored)?,
                        size: safe_int_column(row, 2)?,
                        plan: text_column(row, 3, |id| PlanId::new(&id))?,
                        source: text_column(row, 4, |id| SessionId::new(&id))?,
                        key: text_column(row, 5, closed_word)?,
                        provider: lead.selected().provider_name.clone(),
                    },
                    row.get(7)?,
                ))
            })
            .optional()
    }

    // Only the effective attempt can authorize resupply. A retry takes its own key
    // while preserving the same hand-off, source, artifact and prompt.
    fn queued_markdown(
        &self,
        reader: &Connection,
        session: SessionId,
    ) -> Result<Option<SeedMarkdown>, PlanError> {
        let item = QueueItemReader::new(reader)
            .get_plan_message(&session, &self.plan, PlanMessageKind::Seed)?
            .ok_or(PlanError::SeedMismatch)?;
        if let QueueItemBody::PlanMessage {
            plan_message,
            text: PlanPrompt::Seed { markdown, .. },
            is_retry,
        } = item.body
            && (is_retry || item.client_idempotency_key.as_ref() == Some(&self.key))
            && item.child_handle.is_none()
            && plan_message.kind == PlanMessageKind::Seed
            && plan_message.plan_id == self.plan
            && plan_message.seed_artifact_id == Some(self.artifact)
            && plan_message.source_session_id == Some(self.source)
        {
            return Ok((item.state == RecordedQueueItemState::Admitted).then_some(markdown));
        }
        Err(PlanError::SeedMismatch)
    }
}

/// Recheck authorization after the file wait, without holding a connection during I/O.
/// A switch to another provider never gives that provider the previous recipient's prompt.
pub(super) async fn read_seed(
    reads: &DatabaseReadPool,
    publisher: &ArtifactPublishService,
    session: SessionId,
    provider: ProviderId,
) -> Result<Option<HandOffPlan>, PlanError> {
    let Some((seed, _)) = reads
        .read(ReadLength::Short, move |reader| {
            Ok::<_, PlanError>(SeedManifest::read(reader, session)?)
        })
        .await?
    else {
        return Ok(None);
    };
    if seed.provider != provider {
        return Ok(None);
    }
    let text = publisher
        .payload_store()
        .read_text(&seed.hash, seed.size)
        .await;
    reads
        .read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let Some((current, queued)) = SeedManifest::read(&snapshot, session)? else {
                return Ok(None);
            };
            if current != seed {
                return Ok(None);
            }
            let original = text?;
            if !queued {
                return Ok(Some(HandOffPlan::Pending));
            }
            let Some(markdown) = seed.queued_markdown(&snapshot, session)? else {
                return Ok(Some(HandOffPlan::Pending));
            };
            let ready = match markdown {
                SeedMarkdown::Original(words) if words.as_str() == original.trim_end() => original,
                SeedMarkdown::Original(_) => return Err(PlanError::SeedMismatch),
                SeedMarkdown::Crossing(words) => words.into_string(),
            };
            Ok(Some(HandOffPlan::Ready(ready)))
        })
        .await
}
