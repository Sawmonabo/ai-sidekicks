//! The plan card and unfinished hand-offs, projected without reloading the transcript or Markdown.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::plan::{
    FailedPlanHandOff, PlanFreshSession, PlanHandOffCompletedPayload, PlanHandOffFailedPayload,
    PlanId, PlanPendingResponse, PlanState, WaitingPlan,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::links::SessionLinkKind;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_session::create::hand_off::{HandOffLead, SessionHandOff};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use sidekicks_store::database::stored_column::{
    closed_word, optional_text_column, safe_int_column, text_column,
};
use sidekicks_store::events::session::appender::{SessionEventDraft, SessionEventLinkage};

use super::PlanVerdicts;
use crate::plans::service::PlanError;

const WAITING: &str = "SELECT id, title, step_count, file_count
  FROM plans WHERE session_id = ?1 AND state = ?2";

const HAND_OFFS: &str = "SELECT p.hand_off_failure, h.lead, h.permission_level
  FROM plans AS p JOIN session_hand_offs AS h
    ON h.session_id = p.fresh_session_id AND h.plan_id = p.id
 WHERE p.session_id = ?1 AND h.seed_queued = 0 AND h.end_requested = 0
 ORDER BY p.resolved_at, p.id";

const SEED_MANIFEST: &str = "SELECT id FROM artifact_manifests
 WHERE session_id = ?1 AND plan_id = ?2";

impl PlanVerdicts {
    /// The waiting plan and failed attempts in one snapshot. Returns None for an unknown session.
    pub fn pending(
        reader: &Connection,
        session_id: &SessionId,
    ) -> rusqlite::Result<Option<PlanPendingResponse>> {
        let snapshot = reader.unchecked_transaction()?;
        if !session_exists(&snapshot, session_id)? {
            return Ok(None);
        }
        let id = session_id.text();
        let waiting = snapshot
            .prepare_cached(WAITING)?
            .query_row([id.as_str(), PlanState::Waiting.into()], |row| {
                Ok(WaitingPlan {
                    plan_id: text_column(row, 0, |id| PlanId::new(&id))?,
                    title: row.get(1)?,
                    step_count: safe_int_column(row, 2)?,
                    file_count: safe_int_column(row, 3)?,
                })
            })
            .optional()?;
        let mut is_handing_off = false;
        let mut failures = Vec::new();
        let mut hand_offs = snapshot.prepare_cached(HAND_OFFS)?;
        let mut rows = hand_offs.query([id.as_str()])?;
        while let Some(row) = rows.next()? {
            let Some(failure) = optional_text_column(row, 0, |text| serde_json::from_str(&text))?
            else {
                is_handing_off = true;
                continue;
            };
            let lead: HandOffLead = text_column(row, 1, |text| serde_json::from_str(&text))?;
            failures.push(FailedPlanHandOff {
                failure,
                fresh: PlanFreshSession {
                    provider_name: lead.selected().provider_name.clone(),
                    level: text_column(row, 2, closed_word)?,
                    // A retry resumes the recorded destination without making a new choice.
                    fallback_for: None,
                },
            });
        }
        Ok(Some(PlanPendingResponse {
            waiting,
            is_handing_off,
            failures,
        }))
    }

    /// Reads the fresh session's own copy to identify the plan its opening message shows.
    /// Fails if activation left no seed or the stored id does not read.
    pub async fn seed_artifact_id(
        &self,
        session_id: SessionId,
        plan_id: PlanId,
    ) -> Result<ArtifactId, PlanError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader.prepare_cached(SEED_MANIFEST)?.query_row(
                    [session_id.text().as_str(), plan_id.text().as_str()],
                    |row| text_column(row, 0, |id| ArtifactId::new(&id)),
                )?)
            })
            .await
    }

    /// Records a step failure on the planning log. A late success or a withdrawal wins.
    pub async fn record_hand_off_failure(
        &self,
        hold: &KeyHold<'_, PlanId>,
        planning: SessionId,
        failure: PlanHandOffFailedPayload,
    ) -> Result<bool, PlanError> {
        let progress = hand_off_progress(
            planning,
            *hold.key(),
            failure.fresh_session_id,
            Some(&failure),
        );
        let guard = hand_off_statement(
            "SELECT 1 FROM session_hand_offs WHERE session_id = @sessionId
             AND seed_queued = 0 AND end_requested = 0",
            failure.fresh_session_id,
        );
        let event =
            SessionEventDraft::of_session(planning, &SessionEvent::PlanHandOffFailed(failure))
                .expect("checked ids and a bounded failure serialize");
        let linkage = SessionEventLinkage {
            transactional_prelude: vec![guard, progress],
            ..SessionEventLinkage::default()
        };
        match self.appender.append(event, linkage).await {
            Ok(_) => Ok(true),
            Err(error) if error.refused_statement_index() == Some(0) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Completes the hand-off on the planning log in the same transaction as its first send.
    pub fn hand_off_completion(
        hand_off: &SessionHandOff,
    ) -> (SessionEventDraft, SessionEventLinkage) {
        let fresh_session_id = hand_off.session_id;
        let plan_id = hand_off.plan_id;
        let completed_at = WireInstant::now();
        let event = SessionEventDraft::of_session(
            hand_off.planning_session_id,
            &SessionEvent::PlanHandOffCompleted(PlanHandOffCompletedPayload {
                plan_id,
                fresh_session_id,
            }),
        )
        .expect("checked plan and session ids serialize");
        let guard = hand_off_statement(
            "UPDATE session_hand_offs SET seed_queued = 1 WHERE session_id = @sessionId
             AND seed_queued = 0 AND end_requested = 0",
            fresh_session_id,
        );
        (
            event,
            SessionEventLinkage {
                transactional_prelude: vec![
                    guard,
                    hand_off_progress(
                        hand_off.planning_session_id,
                        plan_id,
                        fresh_session_id,
                        None,
                    ),
                    recorded_session_link_statement(&RecordedSessionLink {
                        source_session_id: fresh_session_id,
                        target_session_id: hand_off.planning_session_id,
                        kind: SessionLinkKind::CopiedFrom,
                        occurred_at: completed_at.as_str().to_owned(),
                    }),
                ],
                occurred_at: Some(completed_at),
                ..SessionEventLinkage::default()
            },
        )
    }
}

fn hand_off_statement(sql: &'static str, fresh_session_id: SessionId) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(sql),
        bindings: StatementBindings::Named(vec![text_binding(
            "@sessionId",
            fresh_session_id.text().as_str(),
        )]),
        expected_row_count: Some(1),
    }
}

/// Applies a failure or completion only to the hand-off the event names, including on replay.
pub(crate) fn hand_off_progress(
    planning_session_id: SessionId,
    plan_id: PlanId,
    fresh_session_id: SessionId,
    failure: Option<&PlanHandOffFailedPayload>,
) -> WriteStatement {
    let failure =
        failure.map(|value| serde_json::to_string(value).expect("a checked failure serializes"));
    WriteStatement {
        sql: Cow::Borrowed(
            "UPDATE plans SET hand_off_failure = @failure
             WHERE id = @planId AND session_id = @planningId AND fresh_session_id = @sessionId",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@planningId", planning_session_id.text().as_str()),
            text_binding("@planId", plan_id.text().as_str()),
            text_binding("@sessionId", fresh_session_id.text().as_str()),
            nullable_text_binding("@failure", failure.as_deref()),
        ]),
        expected_row_count: Some(1),
    }
}
