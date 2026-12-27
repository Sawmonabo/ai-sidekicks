//! Plan approval and the mode picker share the same level check. A plan answer
//! may already have resumed a turn, so its transition ends before any new send.

use std::future::Future;

use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::plan::{PlanId, PlanState};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::plan_verdict::{
    AnswerPlanParams, BuildAuthority, PlanVerdict, PlanVerdictAnswer,
};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_session::permission_level::SessionPermission;
use sidekicks_std::keyed_lock::KeyHold;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{LevelAction, PermissionTarget, ProviderSessionError, ProviderSessions};

/// Keeps a plan's permission check, answer and mode publication under one transition.
pub struct BuildPermission<'a> {
    sessions: &'a ProviderSessions,
    hold: KeyHold<'a, SessionId>,
    level: SessionPermission,
    mode: SessionMode,
    target: Option<PermissionTarget>,
}

impl ProviderSessions {
    /// Resolves the approved level under the transition lock. Fails if the session
    /// ended, its controls cannot be read or the required restriction failed.
    pub async fn hold_build(
        &self,
        id: SessionId,
    ) -> Result<BuildPermission<'_>, ProviderSessionError> {
        let hold = self.deps.transition_lock.acquire(id).await;
        self.refuse_ended(id).await?;
        let target = self.reviewed_target(id, None, None).await?;
        let (level, mode) = self.read_controls(id).await?;
        Ok(BuildPermission {
            sessions: self,
            hold,
            target,
            level,
            mode,
        })
    }

    // A positive model declaration can still be followed by a refusal of Auto.
    // Retry only a mode change, never an answer to a live request.
    pub(super) async fn leave_plan<T, F: Future<Output = Result<T, DriverError>>>(
        &self,
        id: SessionId,
        level: &mut SessionPermission,
        target: Option<&PermissionTarget>,
        mut send: impl FnMut(PermissionLevel) -> F,
    ) -> Result<T, ProviderSessionError> {
        match send(level.effective).await {
            Err(DriverError::Refused(error))
                if error.code == RefusalCode::SessionPermissionLevelNotOffered
                    && level.effective == PermissionLevel::Reviewed =>
            {
                let next = SessionPermission::at(Some(level.requested), PermissionLevel::Ask);
                self.apply_level(
                    id,
                    *level,
                    next,
                    SessionMode::Plan,
                    target,
                    LevelAction::Control(None),
                )
                .await?;
                *level = next;
                self.verify_scope(id, target).await?;
                Ok(send(level.effective).await?)
            }
            other => Ok(other?),
        }
    }
}

impl BuildPermission<'_> {
    /// Whether approving this plan actually changes the session mode.
    pub fn was_planning(&self) -> bool {
        self.mode == SessionMode::Plan
    }

    /// Answer the planned build at the checked level. Fails if the driver refuses
    /// the answer or a necessary change to Ask cannot be applied.
    pub async fn answer_plan(
        &mut self,
        driver: &dyn ProviderDriver,
        plan_id: PlanId,
        holds_request: bool,
    ) -> Result<PlanVerdictAnswer, ProviderSessionError> {
        let session_id = *self.hold.key();
        // A reply to an active provider request belongs to the existing turn.
        if !holds_request {
            self.sessions
                .require_writer(session_id, WriterRead::Current)
                .await?;
        }
        self.sessions
            .verify_scope(session_id, self.target.as_ref())
            .await?;
        let send = |level| {
            driver.answer_plan(AnswerPlanParams {
                session_id,
                plan_id,
                holds_request,
                verdict: PlanVerdict::Build {
                    authority: BuildAuthority::Lead {
                        level,
                        check: self
                            .target
                            .as_ref()
                            .map(|scope| scope.check(self.sessions, session_id, level, None)),
                    },
                },
            })
        };
        if holds_request || self.mode != SessionMode::Plan {
            Ok(send(self.level.effective).await?)
        } else {
            self.sessions
                .leave_plan(session_id, &mut self.level, self.target.as_ref(), send)
                .await
        }
    }

    /// Follow the confirmed move in a held answer, even if the plan is already
    /// closed. The transition lock still excludes later mode choices. This
    /// records only the mode at the stored level, never a grant on an old ticket.
    /// Fails if publication or reconciling a changed Reviewed scope fails.
    pub async fn record_confirmed_mode(self) -> Result<(), ProviderSessionError> {
        let id = *self.hold.key();
        let (current, mode) = self.sessions.read_controls(id).await?;
        if self.was_planning() && mode == SessionMode::Plan {
            self.sessions
                .store_mode(id, current, SessionMode::Build, None, None)
                .await?;
        }
        if current.effective == PermissionLevel::Reviewed
            && self
                .sessions
                .verify_scope(id, self.target.as_ref())
                .await
                .is_err()
        {
            self.sessions.check_reviewed(id, None).await?;
        }
        Ok(())
    }

    /// Store Build before queueing an unheld follow-up. Fails on a storage error.
    pub async fn record_mode(&self) -> Result<Option<BuildTransition>, ProviderSessionError> {
        if !self.was_planning() {
            return Ok(None);
        }
        let session_id = *self.hold.key();
        self.sessions
            .require_writer(session_id, WriterRead::Current)
            .await?;
        // A retry at Ask still belongs to the same attempted transition.
        let target = self.target.as_ref();
        let sequence = self
            .sessions
            .store_mode(session_id, self.level, SessionMode::Build, target, None)
            .await?;
        Ok(Some(BuildTransition {
            session_id,
            sequence,
        }))
    }
}

/// The exact Build move made by a plan approval.
pub struct BuildTransition {
    session_id: SessionId,
    sequence: i64,
}

impl BuildTransition {
    /// Restore planning after a failed submission only while this approval still
    /// owns the transition. Fails if the notice read or provider move fails.
    pub async fn rollback(
        self,
        sessions: &ProviderSessions,
        plan_id: PlanId,
    ) -> Result<(), ProviderSessionError> {
        let id = self.session_id;
        let _hold = sessions.deps.transition_lock.acquire(id).await;
        let latest = sessions
            .deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>(reader.query_row(
                    "SELECT MAX(sequence) FROM session_events WHERE session_id=?1 AND type=?2
                     AND json_extract(payload,'$.kind')='levelMoved'
                     AND EXISTS (SELECT 1 FROM plans WHERE id=?3 AND session_id=?1 AND state=?4)",
                    [
                        id.to_string(),
                        SessionEventType::SessionNoticePosted.as_str().to_owned(),
                        plan_id.to_string(),
                        <&'static str>::from(PlanState::Waiting).to_owned(),
                    ],
                    |row| row.get::<_, Option<i64>>(0),
                )?)
            })
            .await?;
        if latest == Some(self.sequence) {
            sessions
                .change_mode_held(id, SessionMode::Plan, None)
                .await?;
        }
        Ok(())
    }
}
