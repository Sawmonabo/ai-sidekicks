//! Publish a level choice and any model selection that prompted it together.
//! A live process must accept the complete settings before either becomes visible.

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::agent::provider_binding::AgentProviderBindingChangedPayload;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::queue::FirstSendDestination;
use sidekicks_contracts::session::controls::events::{ProviderWarningSource, SessionNotice};
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_control::{PermissionCheck, UpdatePermissionLevelParams};
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::run::posture::{compose_execution_posture, resolve_posture};
use sidekicks_session::permission_level::SessionPermission;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};

use super::{
    MovedControls, NoticeWriteError, OpenedProcess, PermissionTarget, ProviderSessionError,
    ProviderSessions, notice_draft,
};

/// The conversation that supplied the selected model and its automatic review default.
pub struct ModelReview {
    /// The provider's warning for a confirmed change to automatic review.
    pub warning: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    /// The lead's existing binding.
    pub leg: RuntimeBindingId,
    /// Opaque identity of the conversation on which the model catalog was read.
    pub conversation: Option<ProviderToken>,
}

pub(super) enum LevelAction<'a> {
    Control(Option<&'a FirstSendDestination>),
    Model(Box<ModelSelection<'a>>),
}

pub(super) struct ModelSelection<'a> {
    change: &'a AgentProviderBindingChangedPayload,
    warning: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    previous: SessionPermission,
    draft: SessionEventDraft,
    linkage: SessionEventLinkage,
}

impl ProviderSessions {
    /// Apply a provider's review default only at settlement of a lead's explicit model
    /// change. Fails on a stale binding, refusal or failed write, leaving the switch pending.
    pub async fn apply_model_selection(
        &self,
        change: &AgentProviderBindingChangedPayload,
        review: ModelReview,
        draft: SessionEventDraft,
        linkage: SessionEventLinkage,
    ) -> Result<(), ProviderSessionError> {
        let id = change.session_id;
        let _hold = self.deps.transition_lock.acquire(id).await;
        self.refuse_ended(id).await?;
        self.require_writer(id, WriterRead::Current).await?;
        let (stored, mode) = self.read_controls(id).await?;
        let scope = self.review_target(id, None).await?;
        let scope = scope
            .filter(|scope| {
                scope.authenticated()
                    && scope.leg.as_ref() == Some(&review.leg)
                    && scope.conversation == review.conversation
                    && scope.account == change.landed_provider_account_id
                    && scope.lead.agent_id == change.agent_id
                    && scope.lead.binding == change.from
            })
            .ok_or_else(PermissionCheck::expired)?;
        let next = SessionPermission::at(None, PermissionLevel::Reviewed);
        self.apply_level(
            id,
            stored,
            next,
            mode,
            Some(&scope),
            LevelAction::Model(Box::new(ModelSelection {
                change,
                warning: review.warning,
                previous: stored,
                draft,
                linkage,
            })),
        )
        .await
    }

    pub(super) async fn apply_level(
        &self,
        session_id: SessionId,
        stored: SessionPermission,
        mut next: SessionPermission,
        session_mode: SessionMode,
        target: Option<&PermissionTarget>,
        action: LevelAction<'_>,
    ) -> Result<(), ProviderSessionError> {
        self.verify_scope(session_id, target).await?;
        if let LevelAction::Control(first_send) = action
            && stored.effective == next.effective
        {
            // A deliberate choice of Ask while Reviewed is suspended clears the preference
            // without touching the process, its runs or any open cards.
            return self
                .record_move(
                    session_id,
                    next,
                    session_mode,
                    MovedControls::Level,
                    target,
                    first_send,
                )
                .await
                .map(drop)
                .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause });
        }
        let process = self.process_state(session_id)?;
        // The live actor checks its own serving connection at dispatch. Only a
        // cold session needs to consult the account catalog before publication.
        if let LevelAction::Model(selection) = &action
            && !matches!(
                &process,
                Some(OpenedProcess {
                    state: SessionProcessState::Live | SessionProcessState::Restarting,
                    ..
                })
            )
        {
            let (effective, checked) = self
                .read_scoped_level(
                    session_id,
                    None,
                    stored,
                    PermissionLevel::Reviewed,
                    Some(&selection.change.to.model_id),
                )
                .await?;
            if checked.as_ref() != target {
                return Err(PermissionCheck::expired().into());
            }
            if !matches!(effective, PermissionLevel::Reviewed | PermissionLevel::Ask) {
                return action
                    .store(self, session_id, stored, session_mode, target, false)
                    .await
                    .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause });
            }
            next = SessionPermission::at(Some(PermissionLevel::Reviewed), effective);
        }
        let level = next.effective;
        let mut posture = self.level_posture(session_id, level).await?;
        let mut resolved = resolve_posture(&posture)
            .await
            .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
        self.verify_scope(session_id, target).await?;
        let (opened, driver) = match process {
            Some(OpenedProcess {
                state: SessionProcessState::Live | SessionProcessState::Restarting,
                opened,
                driver,
            }) => (opened, driver),
            down @ (Some(OpenedProcess {
                state: SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop,
                ..
            })
            | None) => {
                // No process can enforce this choice before the write. Ask the account that
                // will run it and keep that same account and model through the write.
                let checked = if level == PermissionLevel::Sandboxed {
                    Some(self.require_level(session_id, stored, level).await?)
                } else {
                    None
                };
                let target = checked.as_ref().or(target);
                action
                    .store(self, session_id, next, session_mode, target, false)
                    .await
                    .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause })?;
                // A process gone but kept opened brings its runs back at the stored level.
                if down.is_some() {
                    self.set_posture(session_id, posture);
                }
                // Its next process opens at the stored level, which its runs gate at.
                self.deps
                    .execution_postures
                    .note_level_stored(&session_id, &resolved);
                return Ok(());
            }
        };
        let selected = match &action {
            LevelAction::Control(_) => None,
            LevelAction::Model(selection) => Some(&selection.change.to),
        };
        let check = target.map(|scope| scope.check(self, session_id, level, selected));
        let moved = UpdatePermissionLevelParams {
            session_id,
            execution_posture: posture.clone(),
            is_provider_reported: false,
            check: check.clone(),
        };
        driver.update_permission_level(moved).await?;
        if selected.is_some()
            && check
                .as_ref()
                .and_then(PermissionCheck::confirmed_level)
                .is_none()
        {
            return Err(PermissionCheck::expired().into());
        }
        let replacement = target
            .zip(
                check
                    .as_ref()
                    .and_then(PermissionCheck::replacement_conversation),
            )
            .map(|(scope, handle)| {
                let mut replacement = scope.clone();
                replacement.conversation = Some(handle.clone());
                replacement
            });
        let target = replacement.as_ref().or(target);
        if let Some(check) = &check {
            if check.model_only() {
                next = stored;
            } else if let Some(actual) = check.confirmed_level() {
                // A reviewer can be withdrawn while the request waits for a turn.
                next = SessionPermission::at(Some(next.requested), actual);
            }
            if next.effective != level && !check.model_only() {
                posture = compose_execution_posture(next.effective, opened.git_folder.clone());
                resolved = resolve_posture(&posture)
                    .await
                    .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
            }
        }
        let level = next.effective;
        // A provider can finish a pending account switch while taking this request.
        // Do not publish success for the account or model we just left.
        let changed = self.verify_scope(session_id, target).await.err();
        let stored_result = if changed.is_none() {
            let enabled = check.as_ref().is_some_and(PermissionCheck::enabled_review);
            action
                .store(self, session_id, next, session_mode, target, enabled)
                .await
        } else {
            Err(NoticeWriteError::from(PermissionCheck::expired()))
        };
        let Err(stored_error) = stored_result else {
            if check.as_ref().is_some_and(PermissionCheck::model_only) {
                return Ok(());
            }
            self.set_posture(session_id, posture);
            self.deps
                .execution_postures
                .move_session(&session_id, resolved);
            return Ok(());
        };
        if (stored.effective == PermissionLevel::Reviewed
            && matches!(level, PermissionLevel::Ask | PermissionLevel::Readonly))
            || (stored.effective == PermissionLevel::Yolo && level != PermissionLevel::Yolo)
        {
            // A failed publication cannot grant a withdrawn privilege. Keep the
            // already applied restriction on the open process and admitted runs.
            self.set_posture(session_id, posture);
            self.deps
                .execution_postures
                .move_session(&session_id, resolved);
            return Err(ProviderSessionError::LevelNotStored {
                session_id,
                cause: stored_error,
            });
        }
        let back = UpdatePermissionLevelParams {
            check: check.as_ref().and_then(PermissionCheck::rollback),
            session_id,
            execution_posture: opened.execution_posture,
            is_provider_reported: false,
        };
        match driver.update_permission_level(back).await {
            Ok(()) => Err(changed.unwrap_or(ProviderSessionError::LevelNotStored {
                session_id,
                cause: stored_error,
            })),
            Err(moved_back) => Err(ProviderSessionError::LevelNotMovedBack {
                session_id,
                stored: stored_error,
                moved_back,
            }),
        }
    }
}

impl LevelAction<'_> {
    async fn store(
        self,
        sessions: &ProviderSessions,
        session_id: SessionId,
        level: SessionPermission,
        session_mode: SessionMode,
        target: Option<&PermissionTarget>,
        enabled_review: bool,
    ) -> Result<(), NoticeWriteError> {
        let mut selection = match self {
            Self::Control(first_send) => {
                return sessions
                    .record_move(
                        session_id,
                        level,
                        session_mode,
                        MovedControls::Level,
                        target,
                        first_send,
                    )
                    .await
                    .map(drop);
            }
            Self::Model(selection) => selection,
        };
        let changes = &mut selection.linkage.transactional_prelude;
        if let Some(scope) = target {
            scope.guard(sessions, session_id, changes);
        }
        let notices = &mut selection.linkage.preceding_events;
        if selection.previous != level {
            let (notice, _) = MovedControls::Level.stage(session_id, level, session_mode, changes);
            notices.push(notice_draft(session_id, notice)?);
        }
        if enabled_review {
            notices.push(notice_draft(
                session_id,
                SessionNotice::ProviderWarning {
                    session_id,
                    source: ProviderWarningSource::Warning,
                    text: Some(selection.warning),
                    details: None,
                },
            )?);
        }
        sessions
            .deps
            .appender
            .append(selection.draft, selection.linkage)
            .await
            .map(drop)
            .map_err(|error| NoticeWriteError::from(SessionEventEmitError::from(error)))
    }
}
