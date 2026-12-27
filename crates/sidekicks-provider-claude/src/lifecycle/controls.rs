//! A session's controls and the reads of Claude Code itself: the starting level and a level move,
//! a revoked rule, the models, modes, capabilities and sign-in, the Settings rows and the session
//! options, the mode, the commands the daemon answers, a review, and the command list a screen
//! follows.

use std::sync::Arc;

use futures::future::join_all;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::ProviderRow;
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::command_sandbox::{SandboxReadiness, sandbox_not_offered};
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::ProviderCommandsSubscription;
use sidekicks_provider::driver::contract::params_and_results::{
    GetCapabilitiesResult, LeadReadParams, ListModelsParams, ListModesParams, ObservedBinding,
    ProviderReportedLevel,
};
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::driver::session_control::{
    AnswerSessionCommandParams, PermissionCheck, ProviderCommandsListener, RefreshRulesParams,
    RevokeRuleParams, StartingLevel, StartingLevelParams, SubscribeProviderCommandsParams,
    UpdatePermissionLevelParams, UpdateSessionModeParams, permission_level_not_offered,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::settle_all::settle_all;

use super::{ClaudeDriver, ClaudeSessionParts, internal};
use crate::DESCRIPTOR;
use crate::capabilities::{CLAUDE_DEFAULT_MODEL_POINTER, resolve_claude_model_catalog};
use crate::compaction::bound::change_claude_compaction_bound;
use crate::pricing::CLAUDE_CLASSIFIER_MODEL;
use crate::run::start::claude_session_unavailable;
use crate::session::errors::{
    ClaudeSessionError, ClaudeSessionUnavailableReason, record_unheard_claude_failure,
};
use crate::session::permission_level::{
    ClaudeOfferedLevels, list_claude_modes, move_claude_permission_level,
};
use crate::session::permissions::{
    hold_claude_permission_sends, read_claude_session_rules, resend_claude_permissions,
};
use crate::session::restart::ClaudeSessionStanding;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::readings::{ClaudeCatalogRead, ClaudeSessionFolderReadRequest};
use crate::session::ultracode::observe_claude_options;
use crate::settings_rows::{compose_claude_rows, compose_claude_sign_in_rows};
use crate::spawn::environment::ClaudeProcessHome;
use crate::spawn::settings::launch_held::ClaudeRulesChange;

mod lead;
mod mcp_sign_in;

/// The folder under the daemon's data folder the capability read runs on.
pub(crate) const CLAUDE_CAPABILITY_READ_FOLDER: &str = "claude-capability-read";

impl ClaudeDriver {
    /// Reads the same mode and available levels as the picker, in the folder where the
    /// session starts. Fails if Claude Code cannot report its settings there.
    pub(crate) async fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> Result<StartingLevel, DriverError> {
        let reading = self
            .read_lead(LeadReadParams {
                requested_level: None,
                place: sidekicks_provider::wsl::session_distribution(
                    &self.sources.spawner,
                    &self.sources.pool,
                    params.session_id,
                )
                .await?
                .map(Place::Wsl)
                .or_else(sidekicks_workspace::wsl::native_place),
                provider_account_id: params.provider_account_id,
                working_folder: Some(params.working_folder),
                model_id: Some(params.model),
                larger_window: None,
                auto_compact_percent: None,
            })
            .await?;
        if params.require_exact
            && params.requested_level == Some(PermissionLevel::Sandboxed)
            && let Some(reason) = &reading.response.sandbox_unavailable_reason
        {
            return Err(sandbox_not_offered(reason).into());
        }
        Ok(StartingLevel::from_lead(reading, params.requested_level))
    }

    /// Moves the session to another level from its next request, with its rules in force: a live
    /// process at once, and one the driver brings back from the settings it starts with. Refused
    /// `session.permissionLevel.notOffered` for a level the model or this system cannot run,
    /// unless Claude Code reported running it, and `NoLiveSession` when no process serves the
    /// session or comes back; fails as the move fails.
    pub(crate) async fn update_permission_level(
        &self,
        params: UpdatePermissionLevelParams,
    ) -> Result<(), DriverError> {
        let parts = self.parts()?;
        let level = params.execution_posture.permission_level();
        let params = &params;
        self.move_session_setting(
            params.session_id,
            |live| async move {
                let turn = hold_claude_permission_sends(params.session_id).await;
                let moved = async {
                    if !params.is_provider_reported && level == PermissionLevel::Sandboxed {
                        self.check_sandbox_move(&live).await?;
                    }
                    let session_rules = read_claude_session_rules(
                        &self.sources.ports.session_rules,
                        params.session_id,
                    )
                    .await
                    .map_err(DriverError::Internal)?;
                    move_claude_permission_level(
                        &turn,
                        &live,
                        params,
                        &session_rules,
                        live.spawn_bound_legs.path_rules(),
                    )
                    .await
                    .map_err(DriverError::from)
                }
                .await;
                if moved.is_err() {
                    if params.is_provider_reported
                        || live.permission_mode.has_unapproved_auto()
                        || params
                            .check
                            .as_ref()
                            .is_some_and(|check| check.reverts_report(live.process_identity))
                    {
                        // Only a relaunch can settle a provider mode the session does not show.
                        live.launch_held.require_relaunch_before_next_turn();
                    }
                    parts.restarts.start_owed_relaunch(&live);
                }
                moved?;
                drop(turn);
                parts.restarts.waiting_changes().report(&live).await;
                parts.restarts.start_owed_relaunch(&live);
                Ok(())
            },
            |ended| async move {
                if !params.is_provider_reported {
                    if level == PermissionLevel::Sandboxed {
                        self.check_sandbox_move(&ended).await?;
                    } else if level == PermissionLevel::Reviewed
                        && !ended
                            .offers_reviewed(&ended.admitted_provider_account_id())
                            .await
                    {
                        return Err(DriverError::from(permission_level_not_offered(level)));
                    }
                }
                ended.verify_permission(params.check.as_ref()).await?;
                Ok(parts.restarts.write_held_settings(&ended, |settings| {
                    if let Some(mode) = params
                        .check
                        .as_ref()
                        .and_then(|check| check.report_mode(params.is_provider_reported))
                    {
                        settings.session_mode = mode;
                    }
                    settings.execution_posture = Some(params.execution_posture.clone());
                }))
            },
        )
        .await
    }

    // Moves the session's level or mode wherever its process stands: `move_live` on a live
    // process, and again on the one a relaunch begun meanwhile brings up; `write_held` into the
    // settings a restart composes its start from, answering `false` once it composed; a bring-up
    // in flight is waited out first. Refuses `NoLiveSession` when no process serves the session or
    // comes back.
    async fn move_session_setting<MoveLive, WriteHeld>(
        &self,
        session_id: SessionId,
        move_live: impl Fn(Arc<LiveClaudeSession>) -> MoveLive,
        write_held: impl Fn(Arc<LiveClaudeSession>) -> WriteHeld,
    ) -> Result<(), DriverError>
    where
        MoveLive: Future<Output = Result<(), DriverError>>,
        WriteHeld: Future<Output = Result<bool, DriverError>>,
    {
        let parts = self.parts()?;
        let mut moved: Option<Arc<LiveClaudeSession>> = None;
        loop {
            match parts.restarts.standing(session_id) {
                ClaudeSessionStanding::Live(live) => {
                    if moved.as_ref().is_some_and(|done| Arc::ptr_eq(done, &live)) {
                        return Ok(());
                    }
                    move_live(Arc::clone(&live)).await?;
                    moved = Some(live);
                }
                ClaudeSessionStanding::Held { ended, .. } => {
                    if write_held(ended).await? {
                        return Ok(());
                    }
                }
                ClaudeSessionStanding::Settling(settled) => {
                    settled.wait().await;
                }
                // A process moved before it went down took the move with it.
                ClaudeSessionStanding::Down if moved.is_some() => return Ok(()),
                ClaudeSessionStanding::Down => {
                    return Err(claude_session_unavailable(
                        ClaudeSessionUnavailableReason::NoLiveSession,
                        session_id,
                        None,
                    )
                    .into());
                }
            }
        }
    }

    /// Edit the project file in the place where this session runs. Fails if the
    /// account home or settings cannot be read or the edit cannot be made.
    pub(crate) async fn revoke_rule(&self, params: RevokeRuleParams) -> Result<bool, DriverError> {
        let live = self
            .composed_parts()
            .and_then(|parts| parts.slots().live_session(params.session_id));
        let guest = if let Some(live) = live {
            live.spawn_bound_legs.guest.clone()
        } else {
            self.sources.session_files_guest(params.session_id).await?
        };
        let edit = crate::session::rules::project::Edit::Revoke {
            home_folder: guest
                .as_ref()
                .map_or(&self.sources.home_folder, |home| &home.user_home)
                .clone(),
            project_folder: params.project_folder,
            rule: params.rule,
            change: params.file_change,
        };
        if let Some(guest) = guest {
            return edit.send(&self.sources.spawner, &guest).await;
        }
        let repositories = self
            .sources
            .ports
            .repositories
            .require_port()
            .map_err(internal)?;
        edit.apply(&**repositories).await.map_err(internal)
    }

    /// Apply the committed rules once per live conversation, including agents with
    /// independent processes. Report failures only after every process has settled.
    pub(crate) async fn refresh_rules(
        &self,
        params: RefreshRulesParams,
    ) -> Result<(), DriverError> {
        let agents = {
            // First openings already using the old record publish before this read.
            // No other launch or permission send waits for any of the I/O below.
            let _published = self.agent_openings.write(params.session_id).await;
            self.agents.session_parts(params.session_id)
        };
        let sends = self
            .composed_parts()
            .into_iter()
            .chain(&agents)
            .map(|parts| self.refresh_process(parts, &params));
        settle_all(join_all(sends).await, "refreshing Claude Code permissions")
            .map(|_| ())
            .map_err(internal)
    }

    // Wait for slot transitions before taking the permission turn that adoption also
    // needs. A failed resend requires a fresh launch before another turn can start.
    async fn refresh_process(
        &self,
        parts: &ClaudeSessionParts,
        params: &RefreshRulesParams,
    ) -> Result<(), DriverError> {
        let session_id = params.session_id;
        let (live, turn) = loop {
            let Some(live) = parts.slots().live_after_transitions(session_id).await else {
                return Ok(());
            };
            let turn = hold_claude_permission_sends(session_id).await;
            if parts.run_start.is_live(&live) {
                break (live, turn);
            }
        };
        let result = async {
            let in_force = read_claude_session_rules(&self.sources.ports.session_rules, session_id)
                .await
                .map_err(DriverError::Internal)?;
            let change = match &params.revoked {
                Some(revoked) => ClaudeRulesChange::RuleRevoked {
                    rule: &revoked.rule,
                    category: revoked.category,
                },
                None => ClaudeRulesChange::RuleKept,
            };
            resend_claude_permissions(
                &turn,
                &live,
                &in_force,
                &change,
                live.spawn_bound_legs.path_rules(),
            )
            .await
            .map_err(DriverError::from)
        }
        .await;
        if let Err(error) = &result {
            live.launch_held.require_relaunch_before_next_turn();
            record_unheard_claude_failure(
                DriverDiagnosticKind::ProjectRuleResendFailed,
                session_id,
                "applying recorded permissions to the session",
                error,
            );
        }
        drop(turn);
        parts.restarts.waiting_changes().report(&live).await;
        parts.restarts.start_owed_relaunch(&live);
        result
    }

    /// The models Claude Code offers on the account the params name, else on the provider's
    /// current account, read from a process that keeps nothing in the session's own place and
    /// account home, or the account's home where no session is named. Fails as the account, its
    /// folders, the read or the catalog fails.
    pub(crate) async fn list_models(
        &self,
        params: ListModelsParams,
    ) -> Result<Vec<ProviderModel>, DriverError> {
        let provider_account_id = match params.provider_account_id {
            Some(provider_account_id) => provider_account_id,
            None => {
                read_current_account(
                    &self.sources.ports.provider_accounts,
                    DESCRIPTOR.provider_id(),
                )
                .await?
            }
        };
        let guest = self
            .sources
            .read_guest(params.session_id, Some(&provider_account_id))
            .await?;
        let environment = self
            .sources
            .account_read_environment(&provider_account_id, guest.as_deref())
            .await?;
        let reading = self
            .starts
            .read_model_catalog(
                guest.clone(),
                environment.clone(),
                provider_account_id.clone(),
                ClaudeCatalogRead::Models,
            )
            .await?;
        self.exports
            .pricing()
            .mark_in_use(&[CLAUDE_CLASSIFIER_MODEL])
            .await;
        let figures = self.figures.for_build(guest.as_deref(), None);
        resolve_claude_model_catalog(reading, &figures, &environment, provider_account_id)
    }

    /// The levels Claude Code runs for a session's level control, as modes: with a model named, the
    /// levels that model runs on the named account and this system, in the session's own place
    /// where a session is named; with none, the levels this system runs. With no account named, a
    /// live session's levels are read on the account its process runs on now, and any other list on
    /// the current account. A catalog read is shared by account and build. A failed read offers
    /// no Reviewed or Sandboxed and is recorded. Fails if the current account, the session's
    /// place or the account's environment cannot be read.
    pub(crate) async fn list_modes(
        &self,
        params: ListModesParams,
    ) -> Result<Vec<ProviderMode>, DriverError> {
        let live = params.session_id.and_then(|session_id| {
            self.composed_parts()
                .and_then(|parts| parts.slots().live_session(session_id))
        });
        // The account the levels are read on: the one named, else the live session's own.
        let listed_account = params.provider_account_id.or_else(|| {
            live.as_ref()
                .map(|live| live.admitted_provider_account_id())
        });
        // A live process read only the catalog of the account it launched on, which an in-place
        // switch has since left.
        let live = live.filter(|live| {
            listed_account
                .as_ref()
                .is_some_and(|account| live.account.is_launched_on(account))
        });
        let offered = if let Some(live) = live {
            let legs = &live.spawn_bound_legs;
            let mut offered = self
                .figures
                .for_build(legs.guest.as_deref(), None)
                .held_levels(&live.admitted_provider_account_id())
                .unwrap_or_else(|| ClaudeOfferedLevels::unread(legs.guest.is_some()));
            if live.launch_held.holds_sandbox() {
                offered.sandbox = SandboxReadiness::Ready;
            }
            offered
                .auto_mode_models
                .clone_from(&live.initialize.auto_mode_models);
            if !live
                .permission_mode
                .current_login(&live.admitted_provider_account_id())
                .await
                || live.launch_held.requires_relaunch_before_next_turn()
                || live.account.read().as_ref() != listed_account.as_ref()
            {
                offered.auto_mode_models.clear();
            }
            offered
        } else {
            let provider_account_id = match listed_account {
                Some(provider_account_id) => provider_account_id,
                None => {
                    read_current_account(
                        &self.sources.ports.provider_accounts,
                        DESCRIPTOR.provider_id(),
                    )
                    .await?
                }
            };
            let guest = self
                .sources
                .read_guest(params.session_id, Some(&provider_account_id))
                .await?;
            let environment = self
                .sources
                .account_read_environment(&provider_account_id, guest.as_deref())
                .await?;
            if let Some(id) = params.session_id {
                // A cold session may be returning to the same account after a sign-in or
                // policy change. Only a new reading can authorize restoration.
                let reading = self
                    .starts
                    .read_model_catalog(
                        guest,
                        environment,
                        provider_account_id,
                        ClaudeCatalogRead::Draft {
                            folder: Some(
                                sidekicks_provider::driver::ports::require_run_folder(
                                    &self.sources.ports.spawn_contexts,
                                    id,
                                )
                                .await?,
                            ),
                            model: params.model.clone(),
                        },
                    )
                    .await?;
                ClaudeOfferedLevels::from_catalog(&reading)
            } else {
                self.figures
                    .read_offered_levels(&environment, guest, provider_account_id)
                    .await
            }
        };
        Ok(list_claude_modes(
            &offered,
            params
                .model
                .as_ref()
                .map(sidekicks_contracts::wire::text::FreeFormText::as_str),
        ))
    }

    // Only a move needs a missing reading. A process that switched sign-ins cannot use
    // its original home to populate the current account's cache.
    async fn check_sandbox_move(&self, live: &LiveClaudeSession) -> Result<(), DriverError> {
        if live.launch_held.holds_sandbox() {
            return Ok(());
        }
        let (account, current) = live
            .account
            .admission()
            .ok_or_else(PermissionCheck::expired)?;
        let levels = if live.account.is_launched_on(&account) {
            let legs = &live.spawn_bound_legs;
            self.figures
                .read_offered_levels(&legs.spawn_environment, legs.guest.clone(), account)
                .await
        } else {
            let guest = self
                .sources
                .read_guest(Some(live.session_id), Some(&account))
                .await?;
            let environment = self
                .sources
                .account_read_environment(&account, guest.as_deref())
                .await?;
            self.figures
                .read_offered_levels(&environment, guest, account)
                .await
        };
        if current.upgrade().is_none() {
            return Err(PermissionCheck::expired().into());
        }
        levels.sandbox.check().map_err(DriverError::from)
    }

    /// The installed build's capabilities, version and tools, read live on a configuration folder
    /// the daemon makes empty for the read and removes after it, whether the read succeeded or
    /// not, so the read runs on no account and with no one's settings; the figures held for an
    /// older build are dropped once another is read. One read runs at a time. Fails as the folder
    /// cannot be made, the environment cannot be composed, or the read fails.
    pub(crate) async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, DriverError> {
        let _only_read = self.capability_read.lock().await;
        let guest = self.sources.passive_guest(None).await?;
        let folder = sidekicks_provider::account::read_folder::ReadFolder::create(
            &self.sources.data_folder,
            guest.as_deref().map(|home| (home, &self.sources.spawner)),
            &[CLAUDE_CAPABILITY_READ_FOLDER],
        )
        .await?;
        let environment = self.sources.read_environment(
            guest.as_deref(),
            ClaudeProcessHome::Throwaway {
                folder: folder.path(),
            },
        )?;
        let read = self
            .starts
            .read_capabilities(guest.clone(), environment, folder.selection())
            .await;
        let verified = folder.verify().await;
        folder.remove().await;
        let result = read?;
        verified?;
        self.figures
            .for_build(guest.as_deref(), Some(&result.cli_version));
        Ok(result)
    }

    /// The app's picks or Claude Code's own merged values for `Output style` and `Advisor`.
    /// Choices and values are read together on the current account and held by folder and build.
    /// A missing account leaves the rows visible with the reason. Other account errors fail.
    pub(crate) async fn read_command_rows(
        &self,
        app_values: ProviderRowValues,
        places: &[ProviderPlaceReading],
    ) -> Result<Vec<ProviderRow>, DriverError> {
        let place = async {
            let provider_account_id = read_current_account(
                &self.sources.ports.provider_accounts,
                DESCRIPTOR.provider_id(),
            )
            .await?;
            let guest = self
                .sources
                .passive_guest(Some((places, &provider_account_id)))
                .await?;
            Ok(ClaudeSessionFolderReadRequest {
                spawn_environment: self
                    .sources
                    .account_read_environment(&provider_account_id, guest.as_deref())
                    .await?,
                working_directory: guest.as_ref().map_or_else(
                    || self.sources.home_folder.clone(),
                    |guest| guest.user_home.clone(),
                ),
                guest,
                model: CLAUDE_DEFAULT_MODEL_POINTER.to_owned(),
                provider_account_id,
            })
        }
        .await;
        let place = match place {
            Ok(place) => place,
            Err(DriverError::Refused(refusal))
                if refusal.code == RefusalCode::ProviderAccountNotRegistered =>
            {
                return Ok(compose_claude_sign_in_rows());
            }
            Err(DriverError::Refused(refusal))
                if matches!(
                    refusal.code,
                    RefusalCode::ProviderAccountNotFound
                        | RefusalCode::ProviderAccountCredentialHomeUnavailable
                ) =>
            {
                return Ok(compose_claude_rows(Err(refusal.message), &app_values));
            }
            Err(DriverError::Internal(error)) if error.is::<std::io::Error>() => {
                return Ok(compose_claude_rows(Err(error.to_string()), &app_values));
            }
            Err(error) => return Err(error),
        };
        let offers = self
            .figures
            .read_command_choices(&place)
            .await
            .map_err(|error| error.to_string());
        Ok(compose_claude_rows(offers, &app_values))
    }

    /// Reads the settings and speed declared by the same live process.
    pub(crate) fn observed_binding_for(
        &self,
        session_id: SessionId,
        model: &str,
    ) -> Option<ObservedBinding> {
        let parts = self.composed_parts()?;
        let live = parts.slots().live_session(session_id)?;
        let output_speed = parts
            .run_start
            .handshakes
            .observed_output_speed_for(session_id, &live.provider_session_id);
        let settings = lock(&live.settings);
        Some(ObservedBinding {
            effort: settings
                .applied_effort
                .as_ref()
                .filter(|_| settings.runs_model(&live.initialize, model))
                .cloned()
                .and_then(|level| ProviderToken::new(level).ok()),
            output_speed,
            options: settings.ultracode.map(observe_claude_options),
        })
    }

    /// The level and session mode Claude Code itself moved the live process to, from its newest
    /// report; `None` with no live process or while the report is the daemon's own.
    pub(crate) fn reported_level(&self, session_id: SessionId) -> Option<ProviderReportedLevel> {
        let live = self.composed_parts()?.slots().live_session(session_id)?;
        let (level, session_mode) = live.permission_mode.reported_level()?;
        Some(ProviderReportedLevel {
            process: live.process_identity,
            level,
            session_mode,
        })
    }

    /// Changes the live window cap or the setting a process coming back will start with.
    pub(crate) async fn update_auto_compact(
        &self,
        session_id: SessionId,
        setting: Option<CompactionSetting>,
    ) -> Result<(), DriverError> {
        let parts = self.parts()?;
        self.move_session_setting(
            session_id,
            |live| async move {
                change_claude_compaction_bound(&self.figures, &live, setting)
                    .await
                    .map_err(|error| match error.downcast::<ClaudeSessionError>() {
                        Ok(error) => match error.into_refusal_as(
                            RefusalCode::SessionChangeRefused,
                            "Claude Code refused the compaction bound",
                        ) {
                            Ok(refusal) => DriverError::from(refusal),
                            Err(error) => DriverError::from(error),
                        },
                        Err(error) => DriverError::Internal(error),
                    })?;
                parts
                    .establishment
                    .task_services
                    .context_readings
                    .request_read(&live, None);
                Ok(())
            },
            |ended| async move {
                Ok(parts.restarts.write_held_settings(&ended, |settings| {
                    settings.compaction.setting = setting;
                }))
            },
        )
        .await
    }

    /// Moves the session between Build and Plan from its next turn: a live process at once, and
    /// one the driver brings back from the settings it starts with. Refused
    /// `session.mode.notOffered` when Claude Code refuses the mode, and `NoLiveSession` when no
    /// process serves the session or comes back.
    pub(crate) async fn update_session_mode(
        &self,
        params: UpdateSessionModeParams,
    ) -> Result<(), DriverError> {
        let parts = self.parts()?;
        let mode = params.mode;
        let params = &params;
        self.move_session_setting(
            params.session_id,
            |live| async move { live.update_session_mode(params).await },
            |ended| async move {
                ended.verify_permission(params.check.as_ref()).await?;
                Ok(parts.restarts.write_held_settings(&ended, |settings| {
                    settings.session_mode = mode;
                }))
            },
        )
        .await
    }

    /// Answers `/output-style`, `/advisor` and an owned `/config` for this session alone.
    pub(crate) async fn answer_session_command(
        &self,
        params: AnswerSessionCommandParams,
    ) -> Result<SessionCommandAnswer, DriverError> {
        let parts = self.parts()?;
        let live = parts.run_start.live_session(params.session_id)?;
        Ok(parts
            .session_controls
            .answer_session_command(&live, &params.text)
            .await?)
    }

    /// Follows the session's command list, idle or busy: the live process's list, else the list
    /// read at rest on the params' account, or the current one with none. While the session pieces
    /// cannot be composed no session is live and no read can start, so the failure is recorded
    /// and the follow, which gets nothing, ends.
    pub(crate) fn subscribe_provider_commands(
        &self,
        params: SubscribeProviderCommandsParams,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription {
        let SubscribeProviderCommandsParams {
            session_id,
            provider_account_id,
        } = params;
        match self.parts() {
            Ok(parts) => parts.session_controls.subscribe_provider_commands(
                session_id,
                provider_account_id,
                listener,
            ),
            Err(error) => {
                record_unheard_claude_failure(
                    DriverDiagnosticKind::ProcessReportFailed,
                    session_id,
                    "following the command list",
                    &error,
                );
                ProviderCommandsSubscription::new(|| {})
            }
        }
    }
}
