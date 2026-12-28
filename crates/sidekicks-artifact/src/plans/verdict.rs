//! A plan's verdict: the person keeps planning, builds the plan in its own session or hands it to a
//! fresh one. A verdict settles a plan only while it waits, in one write that takes the caller's
//! own statements after the settle and the verdict's event last; a plan no longer waiting is read
//! back, so the caller answers its stored state. Each plan has a lock, held by every step that
//! reads the plan's state and acts on it before the verdict settles, so two verdicts never both
//! act.
//!
//! A hand-off also writes the plan's text again into the fresh session, under the same stored
//! bytes and naming the same plan, at most once per fresh session; that copy lists there as
//! accepted. A hand-off whose fresh session goes before a run admitted its seed ends under the
//! same lock. One write deletes its row and restores the card unless a newer plan waits.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes as ByteBuffer;
use rusqlite::{OptionalExtension as _, named_params};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::artifacts::manifest::ArtifactType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::{
    PlanAcceptedPayload, PlanHandedOffPayload, PlanHoldEndedReason, PlanId, PlanKeptPayload,
    PlanState,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::AnyValue;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_session::create::hand_off::{
    SessionHandOff, delete_unseeded_hand_off_statement, has_hand_off,
};
use sidekicks_session::plan_holds::HeldPlan;
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::append_lock::SESSION_APPEND_LOCK;
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventLinkage,
};

use crate::id::mint_artifact_id;
use crate::manifest_write::{
    PublishedManifestWrite, manifest_write_failure, published_manifest_write,
};
use crate::payload_store::ContentHash;
use crate::plans::service::{PLAN_MEDIA_TYPE, PlanError};
use crate::plans::store::{hold_end_write, restored_plan_run, settle_verdict_statement};
use crate::plans::text::SeedManifest;
use crate::publish::{ArtifactPublishService, DaemonPayload};

pub(crate) mod pending;

/// The index of a settle's write at which the caller's own statements begin, after the settle's
/// guarded update; a refusal at or past it is the caller's statement's.
pub const FIRST_CALLER_STATEMENT_INDEX: usize = 1;

// One plan's row, by its id.
const PLAN_BY_ID_SQL: &str =
    "SELECT session_id, state, holds_request, fresh_session_id, title, run_id
  FROM plans WHERE id = @planId";

// The hash and size of the plan's own artifact. Seed copies carry the same plan id.
const PLAN_TEXT_SQL: &str = "SELECT m.content_hash, m.size_bytes, seed.id IS NOT NULL
  FROM plans AS p JOIN artifact_manifests AS m
    ON m.id = p.artifact_id AND m.session_id = p.session_id AND m.plan_id = p.id
  LEFT JOIN artifact_manifests AS seed
    ON seed.session_id = p.fresh_session_id AND seed.plan_id = p.id
  WHERE p.id = @planId AND p.session_id = @source AND p.fresh_session_id = @destination
    AND (seed.id IS NULL OR (seed.run_id IS NULL AND seed.content_hash = m.content_hash
         AND seed.size_bytes = m.size_bytes
         AND json_extract(seed.metadata, '$.sourceSessionId') = p.session_id))";

// Holds a seed copy's write to one manifest of its plan in its fresh session: the one the write
// itself inserts, so a second copy refuses here and leaves the first.
const ONE_SEED_PER_SESSION_SQL: &str = "SELECT 1 WHERE (
    SELECT count(*) FROM artifact_manifests WHERE session_id = @sessionId AND plan_id = @planId
  ) = 1";

/// A plan's row as a verdict reads it back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredPlan {
    /// The planning session.
    pub session_id: SessionId,
    /// The run that submitted the plan, including a native helper or an independent agent.
    pub run_id: RunId,
    /// The plan's state word.
    pub state: PlanState,
    /// Whether a held provider request waits on the verdict.
    pub holds_request: bool,
    /// The fresh session the plan was handed to, set exactly while it reads handed off.
    pub fresh_session_id: Option<SessionId>,
    /// The plan's first heading.
    pub title: String,
}

/// What a person decided for a waiting plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanSettleVerdict {
    /// Keep planning: the plan settles open with `plan.kept`.
    Keep,
    /// Build it in its own session: the plan settles accepted with `plan.accepted`.
    Build,
    /// Build it in a fresh session: the plan settles handed off to it with `plan.handedOff`.
    HandOff {
        /// The fresh session, under the id the verdict fixed.
        fresh_session_id: SessionId,
    },
}

/// How a settle ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanSettleOutcome {
    /// The verdict, the caller's statements and the event were written.
    Settled,
    /// The plan no longer waited, so nothing was written; its row as it now stands.
    Unchanged(StoredPlan),
    /// No plan has the id, so nothing was written.
    Gone,
}

/// How a hand-off's end ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandOffEnd {
    /// The hand-off's row was deleted. The plan holds no request and waits again unless a
    /// newer plan waits, in which case it reopens.
    Ended,
    /// The plan is gone or not handed off to the fresh session, so nothing was written.
    NotHandedOff,
    /// The fresh session holds no hand-off row, so nothing was written.
    RowGone,
    /// A run admitted the hand-off's seed, so the hand-off stands and nothing was written.
    SeedAdmitted,
}

/// Settles plans' verdicts under each plan's lock, reads a plan's text and writes a hand-off's
/// seed copy.
pub struct PlanVerdicts {
    publisher: Arc<ArtifactPublishService>,
    appender: Arc<SessionEventAppender>,
    reads: Arc<DatabaseReadPool>,
    plan_locks: KeyedLock<PlanId>,
}

impl PlanVerdicts {
    /// Verdicts keeping a seed copy through `publisher`, writing through `appender` and reading
    /// the plan rows through `reads`.
    pub fn new(
        publisher: Arc<ArtifactPublishService>,
        appender: Arc<SessionEventAppender>,
        reads: Arc<DatabaseReadPool>,
    ) -> Self {
        Self {
            publisher,
            appender,
            reads,
            plan_locks: KeyedLock::new(),
        }
    }

    /// The per-plan lock a verdict, its hand-off's steps and the hand-off's end each hold, one
    /// holder per plan at a time; code a holder calls takes the hold by reference.
    pub fn plan_lock(&self) -> &KeyedLock<PlanId> {
        &self.plan_locks
    }

    /// The row of `plan_id`, or `None` when no plan has it. Fails as the read fails, or when a
    /// stored column does not read as its type.
    pub async fn read_plan(&self, plan_id: PlanId) -> Result<Option<StoredPlan>, PlanError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let stored = reader
                    .prepare_cached(PLAN_BY_ID_SQL)?
                    .query_row(
                        named_params! { "@planId": plan_id.text().as_str() },
                        |row| {
                            Ok(StoredPlan {
                                session_id: text_column(row, 0, |text| SessionId::new(&text))?,
                                state: text_column(row, 1, closed_word)?,
                                holds_request: row.get(2)?,
                                fresh_session_id: optional_text_column(row, 3, |text| {
                                    SessionId::new(&text)
                                })?,
                                title: row.get(4)?,
                                run_id: text_column(row, 5, |text| RunId::new(&text))?,
                            })
                        },
                    )
                    .optional()?;
                Ok::<_, PlanError>(stored)
            })
            .await
    }

    /// The writer's original Markdown, unless this destination already has its copy.
    /// Fails if the plan no longer names this hand-off or its stored bytes fail verification.
    pub async fn read_seed_source(
        &self,
        hand_off: &SessionHandOff,
    ) -> Result<Option<String>, PlanError> {
        let plan_id = hand_off.plan_id;
        let source = hand_off.planning_session_id;
        let destination = hand_off.session_id;
        let (content_hash, size, copied) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let payload = reader.prepare_cached(PLAN_TEXT_SQL)?.query_one(
                    named_params! {
                        "@planId": plan_id.text().as_str(),
                        "@source": source.text().as_str(),
                        "@destination": destination.text().as_str(),
                    },
                    |row| {
                        Ok((
                            text_column(row, 0, ContentHash::from_stored)?,
                            safe_int_column::<0>(row, 1)?,
                            row.get::<_, bool>(2)?,
                        ))
                    },
                )?;
                Ok::<_, PlanError>(payload)
            })
            .await?;
        if copied {
            return Ok(None);
        }
        Ok(Some(
            self.publisher
                .payload_store()
                .read_text(&content_hash, size)
                .await?,
        ))
    }

    /// Reads the destination's verified copy for the first send. A late commit wins
    /// before another vocabulary lookup. Missing or mismatched hand-offs fail the read.
    pub async fn seed_for_delivery(
        &self,
        hand_off: &SessionHandOff,
    ) -> Result<Option<(ArtifactId, String)>, PlanError> {
        let session = hand_off.session_id;
        let (seed, queued) = self
            .reads
            .read(ReadLength::Short, move |reader| {
                SeedManifest::read(reader, session)?.ok_or(PlanError::SeedMismatch)
            })
            .await?;
        if seed.plan != hand_off.plan_id
            || seed.source != hand_off.planning_session_id
            || seed.key != hand_off.client_idempotency_key
            || seed.provider != hand_off.lead.selected().provider_name
        {
            return Err(PlanError::SeedMismatch);
        }
        if queued {
            return Ok(None);
        }
        let text = self
            .publisher
            .payload_store()
            .read_text(&seed.hash, seed.size)
            .await?;
        Ok(Some((seed.artifact, text)))
    }

    /// Resolves a lost provider request even when its withdrawal notification is still in flight.
    pub async fn request_withdrawn(
        &self,
        hold: &KeyHold<'_, PlanId>,
        session_id: SessionId,
    ) -> Result<PlanSettleOutcome, PlanError> {
        let plan_id = *hold.key();
        crate::plans::service::end_hold(
            &self.appender,
            HeldPlan {
                plan_id,
                session_id,
            },
            PlanHoldEndedReason::Withdrawn,
        )
        .await?;
        Ok(match self.read_plan(plan_id).await? {
            Some(stored) => PlanSettleOutcome::Unchanged(stored),
            None => PlanSettleOutcome::Gone,
        })
    }

    /// Settles the plan `hold` holds, of the planning session `session_id`, with `verdict` from
    /// `device_id`, in one write: the guarded settle at index 0, then `caller_statements`, then the
    /// verdict's event, which records the instant the settle stores. A plan no longer waiting
    /// answers [`PlanSettleOutcome::Unchanged`] and an unknown one [`PlanSettleOutcome::Gone`],
    /// nothing written; any other refusal fails [`PlanError::Append`], whose refused index the
    /// caller reads against [`FIRST_CALLER_STATEMENT_INDEX`].
    pub async fn settle(
        &self,
        hold: &KeyHold<'_, PlanId>,
        session_id: SessionId,
        verdict: PlanSettleVerdict,
        device_id: DeviceId,
        caller_statements: Vec<WriteStatement>,
    ) -> Result<PlanSettleOutcome, PlanError> {
        let plan_id = *hold.key();
        let (event, linkage) =
            Self::verdict_write(hold, session_id, verdict, device_id, caller_statements);
        let appended = self.appender.append(event, linkage).await;
        match appended {
            Ok(_receipt) => Ok(PlanSettleOutcome::Settled),
            // Under the hold nothing puts a plan back to waiting, so the row read is final.
            Err(failure) if failure.refused_statement_index() == Some(0) => {
                Ok(match self.read_plan(plan_id).await? {
                    Some(stored) => PlanSettleOutcome::Unchanged(stored),
                    None => PlanSettleOutcome::Gone,
                })
            }
            Err(failure) => Err(failure.into()),
        }
    }

    /// Builds the guarded verdict write for the planning log. A build with a follow-up commits
    /// this with the queue item, so a restart can never leave a sent build awaiting a verdict.
    pub fn verdict_write(
        hold: &KeyHold<'_, PlanId>,
        session_id: SessionId,
        verdict: PlanSettleVerdict,
        device_id: DeviceId,
        caller_statements: Vec<WriteStatement>,
    ) -> (SessionEventDraft, SessionEventLinkage) {
        let plan_id = *hold.key();
        let resolved_at = WireInstant::now();
        let settle = |state, destination: Option<&SessionId>| {
            settle_verdict_statement(
                session_id,
                &plan_id,
                state,
                destination,
                &device_id,
                &resolved_at,
            )
        };
        let (statement, event) = match verdict {
            PlanSettleVerdict::Keep => (
                settle(PlanState::Open, None),
                SessionEvent::PlanKept(PlanKeptPayload {
                    plan_id,
                    session_id,
                    device_id,
                }),
            ),
            PlanSettleVerdict::Build => (
                settle(PlanState::Accepted, None),
                SessionEvent::PlanAccepted(PlanAcceptedPayload {
                    plan_id,
                    session_id,
                    device_id,
                }),
            ),
            PlanSettleVerdict::HandOff { fresh_session_id } => (
                settle(PlanState::HandedOff, Some(&fresh_session_id)),
                SessionEvent::PlanHandedOff(PlanHandedOffPayload {
                    plan_id,
                    session_id,
                    fresh_session_id,
                    device_id,
                }),
            ),
        };
        let event = SessionEventDraft::of_session(session_id, &event)
            .expect("a plan verdict's payload names only checked ids");
        let mut transactional_prelude = Vec::with_capacity(1 + caller_statements.len());
        transactional_prelude.push(statement);
        transactional_prelude.extend(caller_statements);
        (
            event,
            SessionEventLinkage {
                occurred_at: Some(resolved_at),
                transactional_prelude,
                ..SessionEventLinkage::default()
            },
        )
    }

    /// Ends the hand-off of the plan `hold` holds to `fresh_session_id`, in one write on the
    /// planning session's log. Before seed admission, `plan.hold.ended {freshSessionGone}`
    /// deletes the hand-off row and restores the card, or reopens the plan when a newer card
    /// stands. A missing plan or row, a different destination and an admitted seed each return
    /// their own outcome without writing. Other refusals fail [`PlanError::Append`], and read
    /// errors propagate.
    pub async fn end_hand_off(
        &self,
        hold: &KeyHold<'_, PlanId>,
        fresh_session_id: SessionId,
    ) -> Result<HandOffEnd, PlanError> {
        let plan_id = *hold.key();
        let Some(stored) = self.read_plan(plan_id).await? else {
            return Ok(HandOffEnd::NotHandedOff);
        };
        if stored.state != PlanState::HandedOff || stored.fresh_session_id != Some(fresh_session_id)
        {
            return Ok(HandOffEnd::NotHandedOff);
        }
        let session = SESSION_APPEND_LOCK.acquire(stored.session_id).await;
        let mut is_read_again = false;
        let appended = loop {
            let restored = self
                .reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, PlanError>(restored_plan_run(reader, plan_id)?)
                })
                .await?;
            let (plan_statements, event) = hold_end_write(
                stored.session_id,
                plan_id,
                PlanHoldEndedReason::FreshSessionGone,
                restored,
            );
            let mut transactional_prelude = Vec::with_capacity(1 + plan_statements.len());
            transactional_prelude.push(delete_unseeded_hand_off_statement(&fresh_session_id));
            transactional_prelude.extend(plan_statements);
            // A verdict queued before the append lock can settle the newer card after our read.
            // The last plan statement refuses a stale attention event. Read the order once more.
            let guard = transactional_prelude.len() - 1;
            let appended = self
                .appender
                .append_held(
                    &session,
                    event,
                    SessionEventLinkage {
                        transactional_prelude,
                        ..SessionEventLinkage::default()
                    },
                )
                .await;
            match appended {
                Err(failure)
                    if !is_read_again && failure.refused_statement_index() == Some(guard) =>
                {
                    is_read_again = true;
                }
                result => break result,
            }
        };
        drop(session);
        match appended {
            Ok(_receipt) => Ok(HandOffEnd::Ended),
            // Best effort: a purge of the fresh session takes no plan lock, so the row can go
            // between the refusal and this read.
            Err(failure) if failure.refused_statement_index() == Some(0) => {
                let has_row = self
                    .reads
                    .read(ReadLength::Short, move |reader| {
                        Ok::<_, PlanError>(has_hand_off(reader, &fresh_session_id)?)
                    })
                    .await?;
                Ok(if has_row {
                    HandOffEnd::SeedAdmitted
                } else {
                    HandOffEnd::RowGone
                })
            }
            Err(failure) => Err(failure.into()),
        }
    }

    /// Writes the hand-off's plan into the fresh session as a manifest naming the plan, with its
    /// `artifact.published`, unless the session already holds one, which is left as it is. `text`
    /// is the plan's own artifact's bytes, already stored under the planning session's manifest,
    /// so a refused copy never leaves bytes no manifest names. Fails with `session.notFound` once
    /// the fresh session is gone, on withdrawal or as the spool, the store or the write fails.
    pub async fn write_seed_manifest(
        &self,
        hand_off: &SessionHandOff,
        text: String,
    ) -> Result<(), PlanError> {
        let fresh_session_id = hand_off.session_id;
        let planning_session_id = hand_off.planning_session_id;
        let plan_id = hand_off.plan_id;
        let provisioning = hand_off.provisioning_guard();
        let payload = DaemonPayload {
            artifact_id: mint_artifact_id(),
            session_id: fresh_session_id,
            run_id: None,
            artifact_type: ArtifactType::Summary,
            payload: ByteBuffer::from(text.into_bytes()),
            media_type: PLAN_MEDIA_TYPE.to_owned(),
            metadata: JsonRecord::new(BTreeMap::from([(
                "sourceSessionId".to_owned(),
                AnyValue(serde_json::Value::String(planning_session_id.to_string())),
            )]))
            .expect("the source session key is a valid metadata name"),
        };
        let appender = Arc::clone(&self.appender);
        self.publisher
            .store_daemon_payload(payload, move |mut manifest| async move {
                manifest.plan_id = Some(plan_id);
                let created_at = manifest.created_at.clone();
                let PublishedManifestWrite {
                    mut statements,
                    event,
                    manifest,
                } = published_manifest_write(manifest, None);
                // Keep the session and run checks at their original indexes. Only a
                // duplicate copy counts as success when its guard refuses the append.
                let guard_index = statements.len();
                statements.push(one_seed_per_session_statement(fresh_session_id, plan_id));
                statements.push(provisioning);
                let appended = appender
                    .append(
                        event,
                        SessionEventLinkage {
                            occurred_at: Some(created_at),
                            transactional_prelude: statements,
                            ..SessionEventLinkage::default()
                        },
                    )
                    .await;
                match appended {
                    Ok(_receipt) => Ok(()),
                    Err(failure) if failure.refused_statement_index() == Some(guard_index) => {
                        Ok(())
                    }
                    Err(failure) => Err(manifest_write_failure(&manifest, failure)),
                }
            })
            .await
            .map_err(PlanError::from)
    }
}

// The guard that leaves `fresh_session_id` one manifest of `plan_id`.
fn one_seed_per_session_statement(fresh_session_id: SessionId, plan_id: PlanId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(ONE_SEED_PER_SESSION_SQL),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", fresh_session_id.text().as_str()),
            text_binding("@planId", plan_id.text().as_str()),
        ]),
        expected_row_count: Some(1),
    }
}

#[cfg(test)]
mod tests;
