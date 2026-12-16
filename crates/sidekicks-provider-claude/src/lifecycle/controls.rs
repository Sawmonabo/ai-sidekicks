//! A session's controls and the reads of Claude Code itself: the starting level and a level move,
//! a revoked rule, the models, modes, capabilities and sign-in, the Settings rows and the session
//! options, the mode, the commands the daemon answers, a review, and the command list a screen
//! follows.

use std::path::PathBuf;
use std::sync::Arc;

use crate::compaction::bound::change_claude_compaction_bound;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::declaration::ProviderRow;
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::PathRules;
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
    AnswerSessionCommandParams, ProviderCommandsListener, RevokeRuleParams, StartingLevel,
    StartingLevelParams, SubscribeProviderCommandsParams, UpdatePermissionLevelParams,
    UpdateSessionModeParams, permission_level_not_offered,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeDriver, internal};
use crate::DESCRIPTOR;
use crate::capabilities::{CLAUDE_DEFAULT_MODEL_POINTER, resolve_claude_model_catalog};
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
use crate::session::transport::readings::ClaudeSessionFolderReadRequest;
use crate::session::ultracode::observe_claude_options;
use crate::settings_rows::compose_claude_rows;
use crate::spawn::environment::ClaudeProcessHome;
use crate::spawn::settings::launch_held::ClaudeRulesChange;

mod lead;
mod mcp_sign_in;

/// The folder under the daemon's data folder the capability read runs on.
const CLAUDE_CAPABILITY_READ_FOLDER: &str = "claude-capability-read";

impl ClaudeDriver {
    /// Reads the same mode and available levels as the picker, in the folder where the
    /// session starts. Fails if Claude Code cannot report its settings there.
    pub(crate) async fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> Result<StartingLevel, DriverError> {
        let lead = self
            .read_lead(LeadReadParams {
                provider_account_id: params.provider_account_id,
                working_folder: Some(params.working_folder),
                model_id: Some(params.model),
                larger_window: None,
                auto_compact_percent: None,
            })
            .await?;
        let level = params
            .requested_level
            .map_or(lead.permission_level, |requested| {
                StartingLevel::nearest_available(
                    requested,
                    &lead.modes,
                    lead.sandbox_unavailable_reason.is_none(),
                )
            });
        Ok(StartingLevel {
            level,
            session_mode: lead.session_mode,
            provider_warning: lead.provider_warning,
        })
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
                if !params.is_provider_reported && level == PermissionLevel::Sandboxed {
                    self.live_levels(&live).await.check_sandbox()?;
                }
                let session_rules =
                    read_claude_session_rules(&self.sources.ports.session_rules, params.session_id)
                        .await
                        .map_err(DriverError::Internal)?;
                let moved = move_claude_permission_level(
                    &turn,
                    &live,
                    params,
                    &session_rules,
                    PathRules::NATIVE,
                )
                .await;
                if moved.is_err() {
                    if params.is_provider_reported {
                        // Only a relaunch can settle a provider mode the session does not show.
                        live.launch_held.record_unsettled_level();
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
                // The process reported running the level, so a later process starts in it.
                if !params.is_provider_reported {
                    if level == PermissionLevel::Sandboxed {
                        self.live_levels(&ended).await.check_sandbox()?;
                    } else if level == PermissionLevel::Reviewed
                        && !ended
                            .initialize
                            .auto_mode_models
                            .contains(&lock(&ended.settings).running_model)
                    {
                        return Err(DriverError::from(permission_level_not_offered(level)));
                    }
                }
                Ok(parts.restarts.write_held_settings(&ended, |settings| {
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

    /// Takes a revoked rule out of force: with a project folder, a project rule out of that
    /// folder's settings files, asked of the session that made it before the revoke is recorded;
    /// without one, the rule out of the live process's permissions, resent from the rules in force
    /// on the session, asked once the revoke is recorded of every session it reached, each of the
    /// project's for a project rule. A session at rest reads its rules again when it opens, and a
    /// relaunch is owed where the process holds the rule from its launch. Fails as the removal, the
    /// rules' read or the resend fails.
    pub(crate) async fn revoke_rule(&self, params: RevokeRuleParams) -> Result<(), DriverError> {
        let parts = self.composed_parts();
        let live = parts.and_then(|parts| parts.slots().live_session(params.session_id));
        if let Some(project_folder) = &params.project_folder {
            let guest = if let Some(live) = &live {
                live.spawn_bound_legs.guest.clone()
            } else if let Some(leg) = self.read_session_leg(params.session_id).await? {
                self.sources
                    .ports
                    .spawn_contexts
                    .require_port()
                    .map_err(internal)?
                    .resolve_spawn_context(params.session_id, leg.spawn_config.provider_account_id)
                    .await
                    .map_err(DriverError::Internal)?
                    .guest
            } else {
                None
            };
            let edit = crate::session::rules::project::Edit::Revoke {
                home_folder: guest
                    .as_ref()
                    .map_or(&self.sources.home_folder, |home| &home.user_home)
                    .clone(),
                project_folder: project_folder.clone(),
                rule: params.rule,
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
            edit.apply(&**repositories).await.map_err(internal)?;
            return Ok(());
        }
        let Some(live) = live else {
            return Ok(());
        };
        let turn = hold_claude_permission_sends(params.session_id).await;
        let in_force: Vec<_> =
            read_claude_session_rules(&self.sources.ports.session_rules, params.session_id)
                .await
                .map_err(DriverError::Internal)?
                .into_iter()
                .filter(|rule| *rule != params.rule)
                .collect();
        let revoked = ClaudeRulesChange::RuleRevoked {
            rule: &params.rule,
            category: params.category,
        };
        let rules = if live.spawn_bound_legs.guest.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        resend_claude_permissions(&turn, &live, &in_force, &revoked, rules).await?;
        drop(turn);
        if let Some(parts) = parts {
            parts.restarts.waiting_changes().report(&live).await;
            parts.restarts.start_owed_relaunch(&live);
        }
        Ok(())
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
        let environment = match params.session_id {
            Some(session_id) => {
                let context = self
                    .sources
                    .ports
                    .spawn_contexts
                    .require_port()
                    .map_err(internal)?
                    .resolve_spawn_context(session_id, provider_account_id.clone())
                    .await
                    .map_err(DriverError::Internal)?;
                self.sources
                    .account_process_environment(&context.account_folders, &[], &[])?
            }
            None => {
                self.sources
                    .account_environment(&provider_account_id)
                    .await?
            }
        };
        let reading = self
            .starts
            .read_model_catalog(environment.clone(), provider_account_id.clone(), None)
            .await?;
        self.exports
            .pricing()
            .mark_in_use(&[CLAUDE_CLASSIFIER_MODEL])
            .await;
        let figures = self.figures.current();
        figures.record_levels(
            provider_account_id,
            ClaudeOfferedLevels::from_catalog(&reading),
        );
        resolve_claude_model_catalog(reading, &figures, &environment)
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
            self.live_levels(&live).await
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
            if let Some(session_id) = params.session_id {
                let context = self
                    .sources
                    .ports
                    .spawn_contexts
                    .require_port()
                    .map_err(internal)?
                    .resolve_spawn_context(session_id, provider_account_id.clone())
                    .await
                    .map_err(DriverError::Internal)?;
                let environment =
                    self.sources
                        .account_process_environment(&context.account_folders, &[], &[])?;
                self.figures
                    .read_offered_levels(&environment, provider_account_id)
                    .await
            } else {
                let environment = self
                    .sources
                    .account_environment(&provider_account_id)
                    .await?;
                self.figures
                    .read_offered_levels(&environment, provider_account_id)
                    .await
            }
        };
        Ok(list_claude_modes(|level| {
            offered.offers(
                level,
                params
                    .model
                    .as_ref()
                    .map(sidekicks_contracts::wire::text::FreeFormText::as_str),
            )
        }))
    }

    // A fresh session gets the sandbox after initialize. For a process that held it at launch,
    // its own answer takes priority over the account's earlier reading.
    async fn live_levels(&self, live: &LiveClaudeSession) -> ClaudeOfferedLevels {
        let mut offered = self
            .figures
            .read_offered_levels(
                &live.spawn_bound_legs.spawn_environment,
                live.admitted_provider_account_id(),
            )
            .await;
        if live.launch_held.holds_sandbox() {
            offered.sandbox_enabled = live.initialize.sandbox_enabled == Some(true);
        }
        offered
            .auto_mode_models
            .clone_from(&live.initialize.auto_mode_models);
        offered
    }

    /// The installed build's capabilities, version and tools, read live on a configuration folder
    /// the daemon makes empty for the read and removes after it, whether the read succeeded or
    /// not, so the read runs on no account and with no one's settings; the figures held for an
    /// older build are dropped once another is read. One read runs at a time. Fails as the folder
    /// cannot be made, the environment cannot be composed, or the read fails.
    pub(crate) async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, DriverError> {
        let _only_read = self.capability_read.lock().await;
        let folder = self.capability_read_folder();
        // A read the daemon's stop cut short left its folder behind.
        tokio::fs::remove_dir_all(&folder)
            .await
            .none_if_missing()
            .map_err(internal)?;
        tokio::fs::create_dir_all(&folder).await.map_err(internal)?;
        let read = async {
            let environment = self.sources.process_environment(
                ClaudeProcessHome::Throwaway { folder: &folder },
                &[],
                &[],
            )?;
            self.starts.read_capabilities(environment).await
        }
        .await;
        // The next read removes a folder this removal leaves, so the read's answer stands.
        if let Err(error) = tokio::fs::remove_dir_all(&folder).await.none_if_missing() {
            record_unheard_claude_failure(
                DriverDiagnosticKind::ControlOnlyReadFailed,
                None,
                "removing the capability read's configuration folder",
                &error,
            );
        }
        let result = read?;
        self.figures.note_build(&result.cli_version.raw_version);
        Ok(result)
    }

    /// The app's picks or Claude Code's own merged values for `Output style` and `Advisor`.
    /// Choices and values are read together on the current account and held by folder and build.
    /// A missing account leaves the rows visible with the reason. Other account errors fail.
    pub(crate) async fn read_rows(
        &self,
        app_values: ProviderRowValues,
    ) -> Result<Vec<ProviderRow>, DriverError> {
        let place = async {
            let provider_account_id = read_current_account(
                &self.sources.ports.provider_accounts,
                DESCRIPTOR.provider_id(),
            )
            .await?;
            Ok(ClaudeSessionFolderReadRequest {
                guest: None,
                spawn_environment: self
                    .sources
                    .account_environment(&provider_account_id)
                    .await?,
                working_directory: self.sources.home_folder.clone(),
                model: CLAUDE_DEFAULT_MODEL_POINTER.to_owned(),
                provider_account_id,
            })
        }
        .await;
        let place = match place {
            Ok(place) => place,
            Err(DriverError::Refused(refusal))
                if matches!(
                    refusal.code,
                    RefusalCode::ProviderAccountNotRegistered
                        | RefusalCode::ProviderAccountNotFound
                        | RefusalCode::ProviderAccountCredentialHomeUnavailable
                ) =>
            {
                return Ok(compose_claude_rows(Err(refusal.message), &app_values));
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
    pub(crate) fn observed_binding_for(&self, session_id: SessionId) -> Option<ObservedBinding> {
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
                .clone()
                .and_then(|level| ProviderToken::new(level).ok()),
            output_speed,
            options: settings.ultracode.map(observe_claude_options),
        })
    }

    /// The level and session mode Claude Code itself moved the live process to, from its newest
    /// report; `None` with no live process or while the report is the daemon's own.
    pub(crate) fn reported_level(&self, session_id: SessionId) -> Option<ProviderReportedLevel> {
        self.composed_parts()?
            .slots()
            .live_session(session_id)?
            .permission_mode
            .reported_level()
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
            |live| async move {
                parts
                    .session_controls
                    .update_session_mode(&live, params)
                    .await
            },
            |ended| async move {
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

impl ClaudeDriver {
    // The folder the capability read makes and removes, under the daemon's data folder.
    fn capability_read_folder(&self) -> PathBuf {
        self.sources.data_folder.join(CLAUDE_CAPABILITY_READ_FOLDER)
    }
}
