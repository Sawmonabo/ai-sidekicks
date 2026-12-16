//! The session controls that act on a session's provider process: its level and mode moves, the
//! follow of a level or mode its provider reported moving to. A move reads the driver under the
//! session's transition lock: a process that runs, or that the driver brings back itself, takes the
//! move first; a session with none takes it from the store when its next process opens. Each move
//! is stored with the `LevelMoved` notice every client reads the session's level and mode from.

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::settings::CompactPercent;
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
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_control::{
    UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::run::posture::{compose_execution_posture, resolve_posture};
use sidekicks_session::console_state::{read_session_mode, session_mode_change_statement};
use sidekicks_session::directory::lookups::session_exists_statement;
use sidekicks_session::permission_level::{
    permission_level_change_statement, read_session_permission_level,
};
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::WriteStatement;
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

impl ProviderSessions {
    /// Moves the session to `level` and stores it with the `LevelMoved` notice, unless it stands
    /// there already. The level's posture is resolved first, over the session's git folder where
    /// it names one, so a level whose folder is gone or not yet set is refused before anything
    /// moves. A process that runs, or that its driver brings back, is moved next, so the record
    /// never names a level the provider refused; a store that fails then moves it back and fails.
    /// Only a stored level moves the process's posture and its live runs, so no run holds a
    /// posture its session never stored. A session with no process stores the level, which its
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
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        self.refuse_ended(session_id).await?;
        let (stored, session_mode) = self.read_controls(session_id).await?;
        if stored == level {
            return Ok(());
        }
        let posture = self.level_posture(session_id, level).await?;
        let resolved = resolve_posture(&posture)
            .await
            .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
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
                self.record_move(session_id, level, session_mode, MovedControls::Level)
                    .await
                    .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause })?;
                // A process gone but kept opened brings its runs back at the stored level.
                if down.is_some() {
                    self.set_posture(session_id, posture);
                }
                // Its next process opens at the stored level, which its runs gate at.
                self.deps.execution_postures.note_level_stored(&session_id);
                return Ok(());
            }
        };
        let moved = UpdatePermissionLevelParams {
            session_id,
            execution_posture: posture.clone(),
            is_provider_reported: false,
        };
        driver.update_permission_level(moved).await?;
        let Err(stored_error) = self
            .record_move(session_id, level, session_mode, MovedControls::Level)
            .await
        else {
            self.set_posture(session_id, posture);
            self.deps
                .execution_postures
                .move_session(&session_id, resolved);
            return Ok(());
        };
        let back = UpdatePermissionLevelParams {
            session_id,
            execution_posture: opened.execution_posture,
            is_provider_reported: false,
        };
        match driver.update_permission_level(back).await {
            Ok(()) => Err(ProviderSessionError::LevelNotStored {
                session_id,
                cause: stored_error,
            }),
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
        let (reading, previous) = readings.read_for_change(session_id).await?;
        let reading = reading
            .filter(|reading| reading.usage.is_some())
            .ok_or_else(unavailable)?;
        let mut bound = reading.compaction.clone();
        let bottom = bound.bottom_stop_percent.ok_or_else(unavailable)?;
        let range = bottom.get()..=bound.top_stop_percent.get();
        if request
            .percent
            .is_some_and(|percent| !range.contains(&percent.get()))
        {
            return Err(DomainError::new(
                "Choose a bound within the current compaction range.".to_owned(),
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
        }) = self.process_state(session_id)?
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
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        let Some((level, stored)) = self.controls_before_mode_move(session_id, mode).await? else {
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
            | None => return self.store_mode(session_id, level, mode).await,
        };
        driver
            .update_session_mode(UpdateSessionModeParams {
                session_id,
                mode,
                is_provider_reported: false,
            })
            .await?;
        let Err(stored_error) = self
            .record_move(session_id, level, mode, MovedControls::Mode)
            .await
        else {
            return Ok(());
        };
        let back = UpdateSessionModeParams {
            session_id,
            mode: stored,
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

    /// Stores `mode` with the `LevelMoved` notice for a session whose provider has already moved
    /// to it, under the session's transition lock and with nothing sent to its driver; a session
    /// already stored in `mode`, as when the provider's own report of the move was followed first,
    /// takes no write. Fails as [`ProviderSessions::change_mode`] fails for a closed session, and
    /// with [`ProviderSessionError::ModeNotStored`] carrying `session.notFound` for one gone
    /// meanwhile.
    pub async fn record_mode(
        &self,
        session_id: SessionId,
        mode: SessionMode,
    ) -> Result<(), ProviderSessionError> {
        let _hold = self.deps.transition_lock.acquire(session_id).await;
        let Some((level, _stored)) = self.controls_before_mode_move(session_id, mode).await? else {
            return Ok(());
        };
        self.store_mode(session_id, level, mode).await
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
    /// [`ProviderSessionError::ModeNotStored`] when the store fails, the process left where the
    /// provider moved it and its posture and runs where the store stands.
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
        let (stored_level, stored_mode) = self.read_controls(session_id).await?;
        let is_mode_moved = reported.session_mode != stored_mode;
        let Some(level) = reported.level.filter(|level| *level != stored_level) else {
            if !is_mode_moved {
                return Ok(());
            }
            driver
                .update_session_mode(UpdateSessionModeParams {
                    session_id,
                    mode: reported.session_mode,
                    is_provider_reported: true,
                })
                .await?;
            return self
                .store_mode(session_id, stored_level, reported.session_mode)
                .await;
        };
        let posture = compose_execution_posture(level, opened.git_folder);
        let resolved = resolve_posture(&posture)
            .await
            .map_err(|cause| ProviderSessionError::PostureRefused { session_id, cause })?;
        driver
            .update_permission_level(UpdatePermissionLevelParams {
                session_id,
                execution_posture: posture.clone(),
                is_provider_reported: true,
            })
            .await?;
        // The report is followed whole, so the mode it names moves with the level.
        let moved = if is_mode_moved {
            driver
                .update_session_mode(UpdateSessionModeParams {
                    session_id,
                    mode: reported.session_mode,
                    is_provider_reported: true,
                })
                .await?;
            MovedControls::Both
        } else {
            MovedControls::Level
        };
        // Never moved back: the provider runs where it reported moving.
        self.record_move(session_id, level, reported.session_mode, moved)
            .await
            .map_err(|cause| ProviderSessionError::LevelNotStored { session_id, cause })?;
        self.set_posture(session_id, posture);
        self.deps
            .execution_postures
            .move_session(&session_id, resolved);
        Ok(())
    }

    // The level and the mode the session stands at, as stored.
    pub(super) async fn read_controls(
        &self,
        session_id: SessionId,
    ) -> Result<(PermissionLevel, SessionMode), ProviderSessionError> {
        self.deps
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, ProviderSessionError>((
                    read_session_permission_level(reader, &session_id)?,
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
    ) -> Result<Option<(PermissionLevel, SessionMode)>, ProviderSessionError> {
        self.refuse_ended(session_id).await?;
        let (level, stored) = self.read_controls(session_id).await?;
        Ok((stored != mode).then_some((level, stored)))
    }

    // Stores the session in `mode` at `level` with the `LevelMoved` notice.
    async fn store_mode(
        &self,
        session_id: SessionId,
        level: PermissionLevel,
        mode: SessionMode,
    ) -> Result<(), ProviderSessionError> {
        self.record_move(session_id, level, mode, MovedControls::Mode)
            .await
            .map_err(|cause| ProviderSessionError::ModeNotStored { session_id, cause })
    }

    // Writes the controls `moved` names, the session standing at `level` and `session_mode`, with
    // the `LevelMoved` notice, in one write kept only while the session has a directory row.
    async fn record_move(
        &self,
        session_id: SessionId,
        level: PermissionLevel,
        session_mode: SessionMode,
        moved: MovedControls,
    ) -> Result<(), NoticeWriteError> {
        let mut changes = Vec::new();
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
            level,
            session_mode,
        };
        self.append_notice(session_id, notice, changes, occurred_at)
            .await
    }

    /// Posts `notice` on the session with `changes`, the writes it tells of, in one write kept
    /// only while the session has a directory row, recorded at `occurred_at` or the clock's
    /// instant. Fails with [`NoticeWriteError::Refused`], `session.notFound`, for a session gone,
    /// or its history's own refusal, and with [`NoticeWriteError::Emit`] when the notice was not
    /// drafted or its write not kept.
    pub(super) async fn append_notice(
        &self,
        session_id: SessionId,
        notice: SessionNotice,
        changes: Vec<WriteStatement>,
        occurred_at: Option<WireInstant>,
    ) -> Result<(), NoticeWriteError> {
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
            Ok(_receipt) => Ok(()),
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
