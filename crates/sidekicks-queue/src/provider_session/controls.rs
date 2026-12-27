//! The session controls that act on a session's provider process: its level and mode moves, the
//! follow of a level or mode its provider reported moving to. A move reads the driver under the
//! session's transition lock: a process that runs, or that the driver brings back itself, takes the
//! move first; a session with none takes it from the store when its next process opens. Each move
//! is stored with the `LevelMoved` notice every client reads the session's level and mode from.

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::settings::CompactPercent;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::FirstSendDestination;
use sidekicks_contracts::session::controls::events::{SessionNotice, SessionNoticePostedPayload};
use sidekicks_contracts::session::controls::methods::{
    AutoCompactPercent, PermissionLevel, SessionAutoCompactUpdateRequest,
    SessionAutoCompactUpdateResponse, SessionMode,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_control::{
    PermissionCheck, UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::run::posture::{RunDelivery, compose_execution_posture, resolve_posture};
use sidekicks_session::console_state::{read_session_mode, session_mode_change_statement};
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::driver_resolution::read_session_provider;
use sidekicks_session::permission_level::{
    SessionPermission, permission_level_change_statement, read_session_permission,
};
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_session::run::agent::{FirstSendAction, SessionLead, first_send_guard};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{WriteStatement, run_statement};
use sidekicks_store::events::log_service::EventAppendError;
use sidekicks_store::events::session::appender::{
    SessionEventAppendError, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};

use super::errors::ProviderSessionError;
use super::{OpenedProcess, ProviderSessions};

/// Why a session notice, with any change it tells of, was not stored; nothing of its write is kept.
/// Both failures are boxed, so the session errors that carry it stay small.
#[derive(Debug, thiserror::Error)]
pub enum NoticeWriteError {
    /// The session took no write: `session.notFound` for one gone meanwhile, or its history's own
    /// refusal while it is rebuilt or damaged.
    #[error(transparent)]
    Refused(Box<DomainError>),
    /// The notice was not drafted, or its write was not kept.
    #[error(transparent)]
    Emit(Box<SessionEventEmitError>),
}

// Which of a session's controls a stored move changes.
#[derive(Clone, Copy)]
enum MovedControls {
    Level,
    Mode,
    Both,
}

mod build;
mod reviewed;
pub use build::{BuildPermission, BuildTransition};
pub use reviewed::PermissionTarget;

impl ProviderSessions {
    /// The run's effective access after opening and any queued level changes.
    /// Fails when this session no longer holds the run's grant.
    pub(crate) fn posture_for_delivery(
        &self,
        session_id: SessionId,
        run_id: RunId,
    ) -> Result<RunDelivery, ProviderSessionError> {
        RunDelivery::for_existing(&self.deps.execution_postures, session_id, run_id)
            .ok_or(ProviderSessionError::NoPosture { session_id })
    }

    /// Rechecks a saved Reviewed choice on the actual lead, including after hand-back. A
    /// failed capability read stays at Ask and is retried by the next read or admission.
    /// Fails if the level cannot be read, applied or stored.
    pub async fn reconcile_reviewed(
        &self,
        session_id: SessionId,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        match self.refuse_ended(session_id).await {
            Ok(()) => self.check_reviewed(session_id, None).await,
            Err(
                ProviderSessionError::Closed { .. } | ProviderSessionError::BeingDeleted { .. },
            ) => Ok(()),
            Err(error) => Err(error),
        }
    }

    // The opening's account and transition holds protect an explicit destination. Otherwise
    // the current binding must still match after the driver's read.
    pub(super) async fn check_reviewed(
        &self,
        session_id: SessionId,
        opening: Option<(&SessionLead, &ProviderAccountId)>,
    ) -> Result<(), ProviderSessionError> {
        self.reviewed_target(session_id, opening, None)
            .await
            .map(drop)
    }

    async fn reviewed_target(
        &self,
        session_id: SessionId,
        opening: Option<(&SessionLead, &ProviderAccountId)>,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<Option<PermissionTarget>, ProviderSessionError> {
        let (stored, mode) = self.read_controls(session_id).await?;
        if stored.requested != PermissionLevel::Reviewed {
            return Ok(None);
        }
        let (effective, target) = self
            .read_scoped_level(session_id, opening, stored, PermissionLevel::Reviewed)
            .await?;
        let next = SessionPermission::at(Some(stored.requested), effective);
        if next != stored {
            match self
                .apply_level(session_id, stored, next, mode, target.as_ref(), first_send)
                .await
            {
                Err(ProviderSessionError::Driver(DriverError::Refused(refusal)))
                    if effective == PermissionLevel::Reviewed
                        && refusal.code == RefusalCode::SessionPermissionLevelNotOffered =>
                {
                    return Ok(None);
                }
                result => result?,
            }
        }
        Ok(target)
    }

    /// Chooses `level` and records the move, including an explicit choice of Ask while
    /// Reviewed is suspended. Resolves the posture over the session's git folder where
    /// it names one, so a level whose folder is gone or not yet set is refused before anything
    /// moves. A process that runs, or that its driver brings back, is moved next, so the record
    /// never names a level the provider refused. A failed store rolls back a grant but
    /// retains a restriction on the process and its admitted runs. A session with no
    /// process stores the level, which its
    /// next process opens at and its runs gate at. Fails with
    /// [`ProviderSessionError::PostureRefused`] for a level whose posture does not resolve or whose
    /// folder is unavailable, and as the driver's move fails, both with nothing changed, with
    /// [`ProviderSessionError::GitFolder`] where the folder's read fails, with
    /// [`ProviderSessionError::Closed`] or [`ProviderSessionError::BeingDeleted`] for a closed
    /// session, and with [`ProviderSessionError::LevelNotStored`] carrying `session.notFound` for
    /// one gone meanwhile.
    pub async fn change_level(
        &self,
        session_id: SessionId,
        level: PermissionLevel,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        self.refuse_ended(session_id).await?;
        self.check_draft_edit(session_id, first_send).await?;
        let (stored, session_mode) = self.read_controls(session_id).await?;
        let target = if level == PermissionLevel::Reviewed
            || (level == PermissionLevel::Ask && stored.effective == PermissionLevel::Readonly)
        {
            Some(self.require_level(session_id, stored, level).await?)
        } else if level == PermissionLevel::Ask && stored.effective != level {
            self.review_target(session_id, None)
                .await?
                .filter(PermissionTarget::authenticated)
        } else {
            None
        };
        let chosen = SessionPermission::at(None, level);
        if stored == chosen {
            return Ok(());
        }
        self.apply_level(
            session_id,
            stored,
            chosen,
            session_mode,
            target.as_ref(),
            first_send,
        )
        .await
    }

    async fn apply_level(
        &self,
        session_id: SessionId,
        stored: SessionPermission,
        next: SessionPermission,
        session_mode: SessionMode,
        target: Option<&PermissionTarget>,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<(), ProviderSessionError> {
        let level = next.effective;
        self.verify_scope(session_id, target).await?;
        if stored.effective == level {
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
        let posture = self.level_posture(session_id, level).await?;
        let resolved = resolve_posture(&posture)
            .await
            .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
        self.verify_scope(session_id, target).await?;
        let (opened, driver) = match self.process_state(session_id)? {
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
                self.record_move(
                    session_id,
                    next,
                    session_mode,
                    MovedControls::Level,
                    target,
                    first_send,
                )
                .await
                .map(drop)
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
        let check = target.map(|scope| scope.check(self, session_id, level));
        let moved = UpdatePermissionLevelParams {
            session_id,
            execution_posture: posture.clone(),
            is_provider_reported: false,
            check: check.clone(),
        };
        driver.update_permission_level(moved).await?;
        // A provider can finish a pending account switch while taking this request.
        // Do not publish success for the account or model we just left.
        let changed = self.verify_scope(session_id, target).await.err();
        let stored_result = if changed.is_none() {
            self.record_move(
                session_id,
                next,
                session_mode,
                MovedControls::Level,
                target,
                first_send,
            )
            .await
        } else {
            Err(NoticeWriteError::from(PermissionCheck::expired()))
        };
        let Err(stored_error) = stored_result else {
            self.set_posture(session_id, posture);
            self.deps
                .execution_postures
                .move_session(&session_id, resolved);
            return Ok(());
        };
        if matches!(
            stored.effective,
            PermissionLevel::Reviewed | PermissionLevel::Yolo
        ) && matches!(level, PermissionLevel::Ask | PermissionLevel::Readonly)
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

    /// Moves the next turn's compaction point within the current model's range. The provider
    /// takes it first, then the store. A failed write puts the old setting back.
    pub async fn change_auto_compact(
        &self,
        request: SessionAutoCompactUpdateRequest,
        default: Option<CompactPercent>,
        readings: &ContextReadings,
    ) -> Result<SessionAutoCompactUpdateResponse, HandlerError> {
        let session_id = request.session_id;
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        self.refuse_ended(session_id).await?;
        let unavailable = || {
            DomainError::new(
                "Range opens after the first reply".to_owned(),
                RefusalCode::SessionChangeRefused,
            )
        };
        let (provider, _) = read_session_provider::<ProviderSessionError>(
            &self.deps.pool,
            self.deps.read_damaged_from_sequence.as_ref(),
            session_id,
        )
        .await?
        .ok_or_else(|| session_not_found(&session_id))?;
        let (reading, previous) = readings.read_for_change(session_id).await?;
        let process = self.process_state(session_id)?;
        if provider != request.provider
            || process
                .as_ref()
                .is_some_and(|process| process.opened.provider != provider)
            || reading
                .as_ref()
                .is_some_and(|reading| reading.provider != provider)
        {
            return Err(DomainError::new(
                "The session’s provider changed. Check the compaction range again.",
                RefusalCode::SessionChangeRefused,
            )
            .into());
        }
        let reading = reading
            .filter(|reading| reading.usage.is_some())
            .ok_or_else(unavailable)?;
        let mut bound = reading.compaction.clone().ok_or_else(|| {
            DomainError::new(
                "The provider hasn’t reported a compaction limit.".to_owned(),
                RefusalCode::SessionChangeRefused,
            )
        })?;
        let bottom = bound.bottom_stop_percent.ok_or_else(unavailable)?;
        let range = bottom.get()..=bound.top_stop_percent.get();
        if bound.model_window_tokens != request.model_window_tokens
            || request
                .percent
                .is_some_and(|percent| !range.contains(&percent.get()))
        {
            return Err(DomainError::new(
                "Check the current model window and choose a value within its compaction range.",
                RefusalCode::SessionChangeRefused,
            )
            .into());
        }
        CompactionSetting::apply(default.map(CompactionSetting::Provider), &mut bound);
        let provider_bound =
            AutoCompactPercent::new(bound.bound_percent.get()).ok_or_else(unavailable)?;
        let selected = request.percent.filter(|percent| *percent != provider_bound);
        let setting = CompactionSetting::for_session(default, selected);
        let driver = if let Some(OpenedProcess {
            state: SessionProcessState::Live | SessionProcessState::Restarting,
            driver,
            ..
        }) = process
        {
            driver.update_auto_compact(session_id, setting).await?;
            Some(driver)
        } else {
            None
        };
        if let Err(error) = readings.store_compaction(reading, setting).await {
            if let Some(driver) = driver
                && let Err(rollback) = driver
                    .update_auto_compact(
                        session_id,
                        CompactionSetting::for_session(default, previous),
                    )
                    .await
            {
                tracing::error!(%session_id, %rollback, "could not restore the compaction bound");
            }
            return Err(error.into());
        }
        Ok(SessionAutoCompactUpdateResponse {
            session_id,
            percent: selected.unwrap_or(provider_bound),
            session_override: selected.is_some(),
        })
    }

    /// Moves the session to `mode` and stores it with the `LevelMoved` notice, unless it stands
    /// there already, as
    /// [`ProviderSessions::change_level`] moves a level: a process that runs, or that its driver
    /// brings back, is moved first and moved back when the store fails; a session with no process
    /// stores the mode, which its next process opens in. Fails as the driver's move fails, with
    /// nothing changed, as the level's move fails for a closed session, and with
    /// [`ProviderSessionError::ModeNotStored`] carrying `session.notFound` for one gone meanwhile.
    pub async fn change_mode(
        &self,
        session_id: SessionId,
        mode: SessionMode,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        self.change_mode_held(session_id, mode, first_send).await
    }

    async fn change_mode_held(
        &self,
        session_id: SessionId,
        mode: SessionMode,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<(), ProviderSessionError> {
        self.check_draft_edit(session_id, first_send).await?;
        let target = if mode == SessionMode::Build {
            self.refuse_ended(session_id).await?;
            self.reviewed_target(session_id, None, first_send).await?
        } else {
            None
        };
        let Some((mut level, stored)) = self.controls_before_mode_move(session_id, mode).await?
        else {
            return Ok(());
        };
        let driver = match self.process_state(session_id)? {
            Some(OpenedProcess {
                state: SessionProcessState::Live | SessionProcessState::Restarting,
                driver,
                ..
            }) => driver,
            Some(OpenedProcess {
                state: SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop,
                ..
            })
            | None => {
                return self
                    .store_mode(session_id, level, mode, target.as_ref(), first_send)
                    .await
                    .map(drop);
            }
        };
        let send = |effective| {
            driver.update_session_mode(UpdateSessionModeParams {
                session_id,
                mode,
                check: target
                    .as_ref()
                    .map(|scope| scope.check(self, session_id, effective)),
                is_provider_reported: false,
            })
        };
        if mode == SessionMode::Build {
            self.leave_plan(session_id, &mut level, target.as_ref(), send)
                .await?;
        } else {
            send(level.effective).await?;
        }
        let Err(stored_error) = self
            .record_move(
                session_id,
                level,
                mode,
                MovedControls::Mode,
                target.as_ref(),
                first_send,
            )
            .await
        else {
            return Ok(());
        };
        let back = UpdateSessionModeParams {
            session_id,
            mode: stored,
            check: None,
            is_provider_reported: false,
        };
        match driver.update_session_mode(back).await {
            Ok(()) => Err(ProviderSessionError::ModeNotStored {
                session_id,
                cause: stored_error,
            }),
            Err(moved_back) => Err(ProviderSessionError::ModeNotMovedBack {
                session_id,
                stored: stored_error,
                moved_back,
            }),
        }
    }

    /// Follows the level or mode the session's live process reported moving to on its own, read
    /// from its driver's newest report under the session's transition lock, so a report that lands
    /// during another move is read once that move is stored. A reported level moves the stored
    /// level, then the process's posture and its live runs, as [`ProviderSessions::change_level`]
    /// does, the driver told the move, and the mode it moves with, as the provider's own before
    /// either; a reported mode moves the stored mode the same way, with the level or alone. A
    /// report is followed whole: what it moves is stored in one write with the `LevelMoved` notice
    /// of the level and mode it names. A report the store already matches, none, or a process no
    /// longer live moves nothing: a process gone takes the stored level when it opens again. Fails
    /// as [`ProviderSessions::change_level`] fails before its driver moves, as the driver's move
    /// fails, and with [`ProviderSessionError::LevelNotStored`] or
    /// [`ProviderSessionError::ModeNotStored`] when the store fails. A failed publication
    /// of Auto restores the prior mode and restricts the same process and its live runs.
    pub async fn follow_reported_level(
        &self,
        session_id: SessionId,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        self.refuse_ended(session_id).await?;
        let Some(OpenedProcess {
            state: SessionProcessState::Live,
            opened,
            driver,
        }) = self.process_state(session_id)?
        else {
            return Ok(());
        };
        let Some(reported) = driver.reported_level(&session_id) else {
            return Ok(());
        };
        let (stored, stored_mode) = self.read_controls(session_id).await?;
        let stored_level = stored.effective;
        let mut target = None;
        if reported.level == Some(PermissionLevel::Reviewed) {
            let (permitted, verified) = self
                .read_scoped_level(session_id, None, stored, PermissionLevel::Reviewed)
                .await?;
            let authorized = stored.requested == PermissionLevel::Reviewed
                && permitted == PermissionLevel::Reviewed;
            target = verified;
            if driver.reported_level(&session_id) != Some(reported) {
                return Ok(());
            }
            if !authorized {
                // A late auto report cannot promote an explicit Ask, even when the
                // process used to be allowed to review on another account.
                if stored_level == PermissionLevel::Reviewed {
                    return self
                        .apply_level(
                            session_id,
                            stored,
                            SessionPermission::at(Some(stored.requested), permitted),
                            stored_mode,
                            None,
                            None,
                        )
                        .await;
                }
                driver
                    .update_permission_level(UpdatePermissionLevelParams {
                        session_id,
                        execution_posture: opened.execution_posture,
                        check: Some(PermissionCheck::reported(None, reported)),
                        is_provider_reported: false,
                    })
                    .await?;
                return Ok(());
            }
        }
        let check = PermissionCheck::reported(
            target
                .as_ref()
                .map(|scope| scope.check(self, session_id, PermissionLevel::Reviewed)),
            reported,
        );
        let is_mode_moved = reported.session_mode != stored_mode;
        let changed_level = reported.level.filter(|level| *level != stored_level);
        if !is_mode_moved && changed_level.is_none() {
            return Ok(());
        }
        let applied = async {
            let moved_level = if let Some(level) = changed_level {
                let posture = compose_execution_posture(level, opened.git_folder);
                let resolved = resolve_posture(&posture)
                    .await
                    .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
                driver
                    .update_permission_level(UpdatePermissionLevelParams {
                        session_id,
                        execution_posture: posture.clone(),
                        is_provider_reported: true,
                        check: Some(check.clone()),
                    })
                    .await?;
                Some((level, posture, resolved))
            } else {
                None
            };
            // The driver takes a reported level and mode together, under one observation.
            if is_mode_moved && moved_level.is_none() {
                driver
                    .update_session_mode(UpdateSessionModeParams {
                        session_id,
                        mode: reported.session_mode,
                        is_provider_reported: true,
                        check: Some(check),
                    })
                    .await?;
            }
            if let Some((level, posture, resolved)) = moved_level {
                let moved = if is_mode_moved {
                    MovedControls::Both
                } else {
                    MovedControls::Level
                };
                self.record_move(
                    session_id,
                    SessionPermission::at(Some(stored.requested), level),
                    reported.session_mode,
                    moved,
                    target.as_ref(),
                    None,
                )
                .await
                .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause })?;
                self.set_posture(session_id, posture);
                self.deps
                    .execution_postures
                    .move_session(&session_id, resolved);
            } else {
                self.store_mode(
                    session_id,
                    stored,
                    reported.session_mode,
                    target.as_ref(),
                    None,
                )
                .await?;
            }
            Ok::<_, ProviderSessionError>(())
        }
        .await;
        if matches!(
            &applied,
            Err(ProviderSessionError::LevelNotStored { .. }
                | ProviderSessionError::ModeNotStored { .. })
        ) && reported.level == Some(PermissionLevel::Reviewed)
        {
            // An authorization lost during a combined follow must never leave
            // Auto active. Restrict the process even if the publication failed.
            let posture = if stored_level == PermissionLevel::Reviewed {
                self.level_posture(session_id, PermissionLevel::Ask).await?
            } else {
                opened.execution_posture
            };
            let resolved = resolve_posture(&posture)
                .await
                .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
            driver
                .update_permission_level(UpdatePermissionLevelParams {
                    session_id,
                    execution_posture: posture.clone(),
                    is_provider_reported: false,
                    check: Some(PermissionCheck::revert(reported, stored_mode)),
                })
                .await?;
            self.set_posture(session_id, posture);
            self.deps
                .execution_postures
                .move_session(&session_id, resolved);
            if stored_level == PermissionLevel::Reviewed {
                self.record_move(
                    session_id,
                    SessionPermission::at(Some(stored.requested), PermissionLevel::Ask),
                    stored_mode,
                    MovedControls::Level,
                    None,
                    None,
                )
                .await
                .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause })?;
            }
        }
        applied
    }

    // Under the transition lock, a draft cannot touch a process another window already
    // opened. Check even a no-op edit, then guard every resulting write again.
    async fn check_draft_edit(
        &self,
        session_id: SessionId,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<(), ProviderSessionError> {
        let Some(expected) = first_send else {
            return Ok(());
        };
        if self.lock_opened().contains_key(&session_id) {
            return Err(PermissionCheck::expired().into());
        }
        let guard = first_send_guard(&session_id, expected, FirstSendAction::Controls);
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                if run_statement(reader, &guard)?.row_count != 1 {
                    return Err(ProviderSessionError::from(PermissionCheck::expired()));
                }
                Ok(())
            })
            .await
    }

    // The level and the mode the session stands at, as stored.
    pub(super) async fn read_controls(
        &self,
        session_id: SessionId,
    ) -> Result<(SessionPermission, SessionMode), ProviderSessionError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>((
                    read_session_permission(reader, &session_id)?,
                    read_session_mode(reader, &session_id)?,
                ))
            })
            .await
    }

    // The level and the mode a session stands at before a move to `mode`, read under its held
    // transition lock once a closed session is refused; `None` when it stands in `mode` already.
    async fn controls_before_mode_move(
        &self,
        session_id: SessionId,
        mode: SessionMode,
    ) -> Result<Option<(SessionPermission, SessionMode)>, ProviderSessionError> {
        self.refuse_ended(session_id).await?;
        let (level, stored) = self.read_controls(session_id).await?;
        Ok((stored != mode).then_some((level, stored)))
    }

    // Stores the session in `mode` at `level` with the `LevelMoved` notice.
    async fn store_mode(
        &self,
        session_id: SessionId,
        level: SessionPermission,
        mode: SessionMode,
        target: Option<&PermissionTarget>,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<i64, ProviderSessionError> {
        self.record_move(
            session_id,
            level,
            mode,
            MovedControls::Mode,
            target,
            first_send,
        )
        .await
        .map_err(|cause| ProviderSessionError::ModeNotStored { session_id, cause })
    }

    // Writes the controls `moved` names, the session standing at `level` and `session_mode`, with
    // the `LevelMoved` notice, in one write kept only while the session has a directory row.
    async fn record_move(
        &self,
        session_id: SessionId,
        level: SessionPermission,
        session_mode: SessionMode,
        moved: MovedControls,
        target: Option<&PermissionTarget>,
        first_send: Option<&FirstSendDestination>,
    ) -> Result<i64, NoticeWriteError> {
        let mut changes = Vec::new();
        if let Some(expected) = first_send {
            changes.push(first_send_guard(
                &session_id,
                expected,
                FirstSendAction::Controls,
            ));
        }
        if let Some(target) = target {
            target.guard(self, session_id, &mut changes);
        }
        if matches!(moved, MovedControls::Level | MovedControls::Both) {
            changes.push(permission_level_change_statement(&session_id, level));
        }
        let mut occurred_at = None;
        if matches!(moved, MovedControls::Mode | MovedControls::Both) {
            let moved_at = WireInstant::now();
            changes.push(session_mode_change_statement(
                &session_id,
                session_mode,
                moved_at.as_str(),
            ));
            occurred_at = Some(moved_at);
        }
        let notice = SessionNotice::LevelMoved {
            session_id,
            level: level.effective,
            session_mode,
        };
        match self
            .append_notice(session_id, notice, changes, occurred_at)
            .await
        {
            // The session existence guard precedes the draft guard.
            Err(NoticeWriteError::Emit(error))
                if first_send.is_some() && error.refused_statement_index() == Some(1) =>
            {
                Err(PermissionCheck::expired().into())
            }
            result => result,
        }
    }

    /// Posts `notice` on the session with `changes`, the writes it tells of, in one write kept
    /// only while the session has a directory row, recorded at `occurred_at` or the clock's
    /// instant. Fails with [`NoticeWriteError::Refused`], `session.notFound`, for a session gone,
    /// or its history's own refusal, and with [`NoticeWriteError::Emit`] when the notice was not
    /// drafted or its write not kept.
    pub async fn append_notice(
        &self,
        session_id: SessionId,
        notice: SessionNotice,
        changes: Vec<WriteStatement>,
        occurred_at: Option<WireInstant>,
    ) -> Result<i64, NoticeWriteError> {
        // The existence check first, so its refusal reads as the session gone.
        let mut transactional_prelude = vec![session_exists_statement(&session_id)];
        transactional_prelude.extend(changes);
        let draft = SessionEventDraft::of_session(
            session_id,
            &SessionEvent::SessionNoticePosted(SessionNoticePostedPayload::Notice(notice)),
        )
        .map_err(SessionEventEmitError::from)?;
        let linkage = SessionEventLinkage {
            occurred_at,
            transactional_prelude,
            ..SessionEventLinkage::default()
        };
        match self.deps.appender.append(draft, linkage).await {
            Ok(receipt) => Ok(receipt.sequence.get()),
            Err(SessionEventAppendError::Append(EventAppendError::SessionWriteRefused(
                refusal,
            ))) => Err(DomainError::from(refusal).into()),
            Err(failure) if failure.refused_statement_index() == Some(0) => {
                Err(session_not_found(&session_id).into())
            }
            Err(failure) => Err(SessionEventEmitError::from(failure).into()),
        }
    }
}
impl From<DomainError> for NoticeWriteError {
    fn from(refusal: DomainError) -> Self {
        Self::Refused(Box::new(refusal))
    }
}

impl From<SessionEventEmitError> for NoticeWriteError {
    fn from(failure: SessionEventEmitError) -> Self {
        Self::Emit(Box::new(failure))
    }
}
