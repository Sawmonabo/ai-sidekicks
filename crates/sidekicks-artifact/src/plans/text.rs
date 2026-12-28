//! A fresh session keeps the original plan artifact even across providers. The private
//! queue item keeps the Markdown actually delivered to the destination. Both outlive the
//! planning session and can outlive the hand-off that authorized them.

use std::sync::LazyLock;

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::plan::PlanId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::queue::{PlanMessageKind, QueueItemId};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::port::plan::HandOffPlan;
use sidekicks_session::create::hand_off::{HandOffLead, seed_not_admitted_sql};
use sidekicks_session::create::transfer::{AdmittedSeed, read_admitted_seed};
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
                h.client_idempotency_key, h.lead, h.seed_queued, h.title
         FROM session_hand_offs AS h
         JOIN sessions AS s ON s.id = h.session_id
           AND (s.state = '{active}' OR (?2 AND s.state = '{archived}'))
         LEFT JOIN artifact_manifests AS m
           ON m.session_id = h.session_id AND m.plan_id = h.plan_id AND m.run_id IS NULL
           AND json_extract(m.metadata, '$.sourceSessionId') = h.planning_session_id
         WHERE h.session_id = ?1 AND (h.end_requested = 0 OR NOT ({unadmitted}))",
        active = <&'static str>::from(SessionState::Active),
        archived = <&'static str>::from(SessionState::Archived),
        unadmitted = seed_not_admitted_sql("h"),
    )
});

/// The original artifact and the one hand-off that can authorize it.
#[derive(PartialEq, Eq)]
pub(crate) struct SeedManifest {
    /// The destination's own plan artifact.
    pub(crate) artifact: ArtifactId,
    /// The original plan's digest.
    pub(super) hash: ContentHash,
    /// The original plan's length in bytes.
    pub(super) size: SafeInt<0>,
    /// The plan that was handed off.
    pub(crate) plan: PlanId,
    /// The session that proposed it.
    pub(crate) source: SessionId,
    /// The title assigned when the plan was handed off.
    pub(crate) title: String,
    /// The key of the original seed message.
    pub(super) key: ClientUuid,
    /// The provider chosen for this hand-off.
    pub(crate) provider: ProviderId,
}

impl SeedManifest {
    /// Reads the authorized copy and whether the first send has committed.
    pub(super) fn read(
        reader: &Connection,
        session: SessionId,
    ) -> rusqlite::Result<Option<(Self, bool)>> {
        Self::read_for_history(reader, session, false)
    }

    /// Archived recipients can supply historical proof to a local fork.
    /// Sending and provider resupply require the active session.
    pub(crate) fn read_for_history(
        reader: &Connection,
        session: SessionId,
        allow_archived: bool,
    ) -> rusqlite::Result<Option<(Self, bool)>> {
        reader
            .prepare_cached(&SEED)?
            .query_one((session.text().as_str(), allow_archived), |row| {
                let lead: HandOffLead = text_column(row, 6, |text| serde_json::from_str(&text))?;
                Ok((
                    Self {
                        artifact: text_column(row, 0, |id| ArtifactId::new(&id))?,
                        hash: text_column(row, 1, ContentHash::from_stored)?,
                        size: safe_int_column(row, 2)?,
                        plan: text_column(row, 3, |id| PlanId::new(&id))?,
                        source: text_column(row, 4, |id| SessionId::new(&id))?,
                        title: row.get(8)?,
                        key: text_column(row, 5, closed_word)?,
                        provider: lead.selected().provider_name.clone(),
                    },
                    row.get(7)?,
                ))
            })
            .optional()
    }

    /// Read the effective lead attempt. Reject mismatches and withhold unadmitted prompts.
    pub(crate) fn queued_markdown(
        &self,
        reader: &Connection,
        session: SessionId,
    ) -> Result<Option<(QueueItemId, SeedMarkdown)>, PlanError> {
        let item = QueueItemReader::new(reader)
            .get_plan_message(&session, &self.plan, PlanMessageKind::Seed)?
            .ok_or(PlanError::SeedMismatch)?;
        if let QueueItemBody::PlanMessage {
            plan_message,
            text: PlanPrompt::Seed { markdown },
            is_retry,
        } = item.body
            && (is_retry || item.client_idempotency_key.as_ref() == Some(&self.key))
            && item.child_handle.is_none()
            && plan_message.kind == PlanMessageKind::Seed
            && plan_message.plan_id == self.plan
            && plan_message.seed_artifact_id == Some(self.artifact)
            && plan_message.source_session_id == Some(self.source)
        {
            return Ok(
                (item.state == RecordedQueueItemState::Admitted).then_some((item.id, markdown))
            );
        }
        Err(PlanError::SeedMismatch)
    }
}

#[derive(PartialEq, Eq)]
enum Supply {
    Live(SeedManifest),
    Retained(AdmittedSeed, ContentHash, SafeInt<0>),
}

impl Supply {
    fn read(reader: &Connection, session: SessionId) -> Result<Option<(Self, bool)>, PlanError> {
        let Some(seed) = read_admitted_seed(reader, session)? else {
            return Ok(SeedManifest::read(reader, session)?
                .map(|(seed, queued)| (Self::Live(seed), queued)));
        };
        // A receipt outlives its active session, just like the original hand-off.
        let payload = reader
            .prepare_cached(
                "SELECT m.content_hash, m.size_bytes FROM sessions s
               LEFT JOIN artifact_manifests m ON m.session_id=s.id AND m.id=?2
                 AND m.plan_id=?3 AND m.run_id IS NULL
                 AND json_extract(m.metadata, '$.sourceSessionId')=?4
               WHERE s.id=?1 AND s.state=?5",
            )?
            .query_row(
                rusqlite::params![
                    session.to_string(),
                    seed.artifact.to_string(),
                    seed.plan.to_string(),
                    seed.source.to_string(),
                    <&'static str>::from(SessionState::Active)
                ],
                |row| {
                    Ok((
                        text_column(row, 0, ContentHash::from_stored)?,
                        safe_int_column(row, 1)?,
                    ))
                },
            )
            .optional()?;
        Ok(payload.map(|(hash, size)| (Self::Retained(seed, hash, size), true)))
    }
}

/// The original retains its final whitespace. A crossing keeps exactly the prepared words.
fn supplied_text(original: String, markdown: SeedMarkdown) -> Result<String, PlanError> {
    match markdown {
        SeedMarkdown::Original(words) if words.as_str() == original.trim_end() => Ok(original),
        SeedMarkdown::Original(_) => Err(PlanError::SeedMismatch),
        SeedMarkdown::Crossing(words) => Ok(words.into_string()),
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
            let snapshot = reader.unchecked_transaction()?;
            Supply::read(&snapshot, session)
        })
        .await?
    else {
        return Ok(None);
    };
    let (recipient, hash, size) = match &seed {
        Supply::Live(seed) => (&seed.provider, &seed.hash, seed.size),
        Supply::Retained(seed, hash, size) => (&seed.provider, hash, *size),
    };
    if *recipient != provider {
        return Ok(None);
    }
    let text = publisher.payload_store().read_text(hash, size).await;
    reads
        .read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let Some((current, queued)) = Supply::read(&snapshot, session)? else {
                return Ok(None);
            };
            if current != seed {
                return Ok(None);
            }
            let original = text?;
            if !queued {
                return Ok(Some(HandOffPlan::Pending));
            }
            let markdown = match seed {
                Supply::Live(seed) => {
                    let Some((_, markdown)) = seed.queued_markdown(&snapshot, session)? else {
                        return Ok(Some(HandOffPlan::Pending));
                    };
                    markdown
                }
                Supply::Retained(seed, _, _) => seed.markdown(&snapshot, session)?,
            };
            let ready = supplied_text(original, markdown)?;
            Ok(Some(HandOffPlan::Ready(ready)))
        })
        .await
}
