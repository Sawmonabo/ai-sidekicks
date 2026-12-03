//! A Codex session's controls and the driver's reads: a level or mode move, a switch of its tool
//! servers, a side question, a compaction, its goal, a revoked rule, its command list, the names it
//! knows and its declared speed; the models, modes, capabilities, sign-in, MCP servers and starting
//! level read on a service; an MCP server's sign-in through Codex's own client; the terminal-reach
//! row; and the expiry of an account home's log rows.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::{ProviderRowValue, ProviderRowValues};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::declaration::{
    ProviderDeclarationId, ProviderDeclarationText, ProviderPlaceSwitch, ProviderPlaceSwitches,
    ProviderRow, ProviderSettingControl, ProviderValue,
};
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBindingGroup, ProviderCommandEntry,
};
use sidekicks_contracts::provider::driver::compaction::AgentRunContextCompactResponse;
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;

use super::CodexDriver;
use crate::driver::codex::DESCRIPTOR;
use crate::driver::codex::auth_status::{CODEX_AUTH_PROBE_TIMEOUT, read_codex_auth_status};
use crate::driver::codex::capabilities::read_codex_service_model_catalog;
use crate::driver::codex::capability_probe::probe_codex_service_capabilities;
use crate::driver::codex::compaction::{CodexCompactionTarget, dispatch_codex_compaction};
use crate::driver::codex::mcp::read_codex_mcp_servers;
use crate::driver::codex::mcp::requirements::CodexRequirementsSources;
use crate::driver::codex::mcp::sign_in::sign_in_with_codex_client;
use crate::driver::codex::model_windows::join_codex_model_windows;
use crate::driver::codex::pricing::CODEX_REVIEWER_MODELS;
use crate::driver::codex::service::registry::CodexHomeResolver;
use crate::driver::codex::service::supervisor::CodexService;
use crate::driver::codex::session::errors::CodexError;
use crate::driver::codex::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::driver::codex::session::recovery::build_move::CodexServiceRestart;
use crate::driver::codex::session::side_questions::wait_for_side_question_answer;
use crate::driver::codex::session::starting_level::read_codex_starting_level;
use crate::driver::contract::error::DriverError;
use crate::driver::contract::known_names::{KnownNamesParams, ProviderKnownNames};
use crate::driver::contract::params_and_results::{
    ApplyRowValueParams, CompactContextParams, GetCapabilitiesResult, ListModelsParams,
    ListProviderCommandsParams, ProviderCommandsSubscription,
};
use crate::driver::contract::sign_in::{ProviderSignInTakeover, ProviderSignInTakeoverRequest};
use crate::driver::mcp_server::read::{McpServersReadRequest, ProviderMcpServersReading};
use crate::driver::mcp_server::session_switch::McpSessionSwitch;
use crate::driver::read_current_account;
use crate::driver::session_control::auth_probe::{
    DriverAuthProbeResult, DriverAuthProbeStatus, build_auth_probe_result,
};
use crate::driver::session_control::{
    AskSideQuestionParams, ClearSessionGoalParams, DriverGoalResult, ProviderCommandsListener,
    RevokeRuleParams, SessionToolServer, SetSessionGoalParams, StartingLevel, StartingLevelParams,
    SubscribeProviderCommandsParams, UpdatePermissionLevelParams, UpdateSessionModeParams,
};

/// The id of the switch that runs a Codex service on the person's own folder.
const TERMINAL_REACH_ROW_ID: &str = "terminalReach";

/// Its label.
const TERMINAL_REACH_ROW_LABEL: &str = "Reach Codex sessions started in a terminal";

/// The line under it.
const TERMINAL_REACH_ROW_LINE: &str = "Runs one Codex service while it is on, so sidekicks can \
                                       message a Codex session you typed in a terminal.";

impl CodexDriver {
    /// Moves the live conversation to another level from its next turn, once a fork onto its
    /// changed config and a conversation coming back settled, holding off any re-establishment
    /// until the move is made. Fails with `CodexError::Transport` with no live record, and as the
    /// move fails.
    pub(crate) async fn update_permission_level(
        &self,
        params: UpdatePermissionLevelParams,
    ) -> Result<(), DriverError> {
        self.config_forks.join(params.session_id).await;
        let (inbound, _turn) = self.slots.require_live_settled(params.session_id).await?;
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::MoveLevel {
            params,
            reply,
        })
        .await??;
        Ok(())
    }

    /// Switches the session's tool servers to `tool_servers`: the set is written to run `run_id`'s
    /// stored leg first, then put on the live record, which owes a fork onto it. Answers
    /// `AtNextStart` with no live record or once the session closed before the fork, `Applied` once
    /// an idle session moved onto the fork, and `AtNextTurn` while a turn holds the fork back or
    /// once the fork failed: the set is kept and the fork still owed, its failure reported on its
    /// own, so the next turn forks first. Fails as the stored write fails, with nothing applied.
    pub(crate) async fn switch_session_mcp_servers(
        &self,
        session_id: SessionId,
        run_id: RunId,
        tool_servers: Vec<SessionToolServer>,
    ) -> Result<McpSessionSwitch, DriverError> {
        self.runtime_bindings
            .replace_tool_servers(run_id, tool_servers.clone())
            .await
            .map_err(DriverError::Internal)?;
        self.config_forks.join(session_id).await;
        // A session at rest has no conversation to move; its next start or resume reads the set.
        let Ok((inbound, turn)) = self.slots.require_live_settled(session_id).await else {
            return Ok(McpSessionSwitch::AtNextStart);
        };
        // A task that let its record go meanwhile left the session at rest.
        let Ok(switched) =
            call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::SwitchToolServers {
                tool_servers,
                reply,
            })
            .await
        else {
            return Ok(McpSessionSwitch::AtNextStart);
        };
        if switched != McpSessionSwitch::Applied {
            return Ok(switched);
        }
        // The idle session's fork is in flight and waits on the turn held here, so this joins it.
        let fork = self.config_forks.fork(session_id, &inbound);
        drop(turn);
        match fork.await {
            Ok(true) => Ok(McpSessionSwitch::Applied),
            Err(error) if matches!(*error, CodexError::SessionClosed { .. }) => {
                Ok(McpSessionSwitch::AtNextStart)
            }
            // A turn began before the fork ran, whose end runs it; or the fork failed, reported on
            // its own path, and stays owed to the next turn.
            Ok(false) | Err(_) => Ok(McpSessionSwitch::AtNextTurn),
        }
    }

    /// Moves the live conversation between Build and Plan from its next turn. Fails as the level's
    /// move does.
    pub(crate) async fn update_session_mode(
        &self,
        params: UpdateSessionModeParams,
    ) -> Result<(), DriverError> {
        self.config_forks.join(params.session_id).await;
        let (inbound, _turn) = self.slots.require_live_settled(params.session_id).await?;
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::MoveMode {
            mode: params.mode,
            reply,
        })
        .await??;
        Ok(())
    }

    /// Asks a side question on a read-only copy of the session's conversation: the live one, else
    /// the stored one `params.resume` names, forked on the account's service; answers the copy's
    /// answer once its turn ended with it delivered, or `None` once a close or the shutdown stopped
    /// it. Refused `session.sideQuestion.refused` where Codex's policy refused the turn, and
    /// `provider.unavailable` in Codex's words where it gave no answer otherwise; fails with
    /// `CodexError::Transport` with neither a live record nor a resume handle, and as the ask
    /// fails.
    pub(crate) async fn ask_side_question(
        &self,
        params: AskSideQuestionParams,
    ) -> Result<Option<FreeFormText<{ usize::MAX }>>, DriverError> {
        let answer = match (self.slots.require_live(params.session_id), &params.resume) {
            // Asked on the session's task, which reads the copy's frames; waited for off it.
            (Ok(inbound), _) => {
                call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::AskSideQuestion {
                    params: Box::new(params),
                    reply,
                })
                .await??
            }
            (Err(_no_live_record), Some(resume)) => {
                let parts = self.parts()?;
                parts
                    .side_questions
                    .ask_at_rest(
                        &parts.establishment,
                        resume,
                        &params,
                        Arc::clone(&parts.ports.usage),
                        Arc::clone(&parts.pricing),
                    )
                    .await?
            }
            (Err(refusal), None) => return Err(refusal.into()),
        };
        Ok(wait_for_side_question_answer(answer).await?)
    }

    /// Compacts the live conversation, settling on Codex's own compaction frame.
    pub(crate) async fn compact_context(
        &self,
        params: CompactContextParams,
    ) -> Result<AgentRunContextCompactResponse, DriverError> {
        let inbound = self.slots.require_live(params.session_id)?;
        let reading = call_codex_lifecycle(&inbound, |reply| {
            CodexLifecycleCall::ReadConversation { reply }
        })
        .await?;
        let connection = reading.connection?;
        Ok(dispatch_codex_compaction(
            &connection,
            &self.pending_compactions,
            CodexCompactionTarget {
                session_id: params.session_id,
                provider_account_id: &reading.provider_account_id,
                thread_id: &reading.thread_id,
                wait_key: &reading.wait_key,
            },
        )
        .await)
    }

    /// Sets the session's goal on its conversation.
    pub(crate) async fn set_session_goal(
        &self,
        params: SetSessionGoalParams,
    ) -> Result<DriverGoalResult, DriverError> {
        Ok(self.parts()?.goals.set(params).await?)
    }

    /// Clears the session's goal on its conversation.
    pub(crate) async fn clear_session_goal(
        &self,
        params: ClearSessionGoalParams,
    ) -> Result<DriverGoalResult, DriverError> {
        Ok(self.parts()?.goals.clear(params).await?)
    }

    /// Takes a revoked project rule out of the project's own rule file, read beside the rules of
    /// the account home the session runs on: its live conversation's, else its stored leg's. A
    /// rule the session made needs nothing here: the call checks read each revocation at the next
    /// call it covers. A session that never ran has no home to read. Fails as the stored leg or
    /// the home cannot be read, or the file cannot be edited.
    pub(crate) async fn revoke_rule(&self, params: RevokeRuleParams) -> Result<(), DriverError> {
        let Some(project_folder) = &params.project_folder else {
            return Ok(());
        };
        let codex_home = if let Some(conversation) = self.views.conversation(params.session_id) {
            conversation.service.home().codex_home.clone()
        } else {
            let Some(leg) = self.read_session_leg(params.session_id).await? else {
                return Ok(());
            };
            self.homes
                .codex_home_for(&leg.spawn_config.provider_account_id)
                .await?
                .codex_home
        };
        self.project_rules
            .revoke(&codex_home, project_folder, &params.rule)
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// The models of the account the params name, else of Codex's current account, each with its
    /// windows from the catalog dump; once they are read, the reviewer's models are marked in use
    /// on the price list. A catalog read that asks for a restart starts a second service beside it
    /// on the build the program resolves to now and reads once more there. Refused
    /// `provider.account.notRegistered` or `provider.account.current.notSet` with no account named
    /// and none to run on; fails as the service's start or the catalog read fails.
    pub(crate) async fn list_models(
        &self,
        params: ListModelsParams,
    ) -> Result<Vec<ProviderModel>, DriverError> {
        let provider_account_id = match params.provider_account_id {
            Some(provider_account_id) => provider_account_id,
            None => read_current_account(&self.provider_accounts, DESCRIPTOR.provider_id()).await?,
        };
        let mut service = self.registry.service_for(&provider_account_id).await?;
        let models = match read_service_models(&service).await {
            Err(DriverError::Internal(error))
                if error
                    .downcast_ref::<CodexError>()
                    .is_some_and(CodexError::asks_for_restart) =>
            {
                self.parts()?
                    .recovery
                    .restart_and_wait(&service, CodexServiceRestart::Beside(None))
                    .await?;
                // The home's service is now the one started beside the first.
                service = self.registry.service_for(&provider_account_id).await?;
                read_service_models(&service).await?
            }
            read => read?,
        };
        self.pricing.mark_in_use(&CODEX_REVIEWER_MODELS).await;
        let windows = self.model_windows.refresh(&service).await;
        Ok(join_codex_model_windows(models, &windows))
    }

    /// The capabilities, tools and version of the build Codex runs, read live on a scratch home
    /// the daemon owns, so no account and none of the person's own Codex settings are read; the
    /// scratch home's service is stopped and its folder removed after every read, failed or not.
    /// Fails as the read fails, and as the folder cannot be made or removed.
    pub(crate) async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, DriverError> {
        let _one_read = self.capability_read.lock().await;
        let service = self.registry.capability_read_service().await?;
        let read = probe_codex_service_capabilities(&service).await;
        service.stop().await;
        let removed = self.registry.remove_capability_read_home().await;
        match (read, removed) {
            (Ok(capabilities), removed) => removed.map(|()| capabilities),
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(removal)) => {
                // The read's own failure is the one the caller acts on.
                tracing::warn!(
                    error = &removal as &(dyn Error + 'static),
                    "the Codex capability read's scratch home was not removed"
                );
                Err(error)
            }
        }
    }

    /// Signs in to `request`'s MCP server through Codex's own client on a throwaway service in a
    /// folder of the daemon's own, deleted after; the server's entry is read from the person's
    /// config. Fails as `sign_in_with_codex_client` does.
    pub(crate) async fn sign_in_with_own_client(
        &self,
        request: ProviderSignInTakeoverRequest,
    ) -> Result<ProviderSignInTakeover, DriverError> {
        sign_in_with_codex_client(&self.registry, &self.project_rules.home_folder, request).await
    }

    /// Removes the folders of MCP sign-ins a stopped daemon left. Fails as the removal fails.
    pub(crate) async fn remove_left_sign_in_folders(&self) -> Result<(), DriverError> {
        sidekicks_std::file::remove_tree_awaited(&self.registry.mcp_sign_in_folder())
            .await
            .map_err(|error| DriverError::Internal(Box::new(error)))
    }

    /// How `provider_account_id`'s Codex is signed in, read on the account's own service without
    /// a refresh; a read that fails is indeterminate. Fails as the account's home cannot be
    /// resolved: `provider.account.notFound` or `provider.account.credentialHome.unavailable`.
    pub(crate) async fn probe_auth(
        &self,
        provider_account_id: ProviderAccountId,
    ) -> Result<DriverAuthProbeResult, DriverError> {
        let service = self.registry.service_for(&provider_account_id).await?;
        let read = async {
            service
                .ensure_started(service.dependencies().startup_timeout)
                .await?;
            let connection = service.connection()?;
            Ok::<_, DriverError>(
                read_codex_auth_status(&connection, CODEX_AUTH_PROBE_TIMEOUT).await?,
            )
        };
        Ok(match read.await {
            Ok(result) => result,
            Err(error) => {
                build_auth_probe_result(DriverAuthProbeStatus::Indeterminate, &error.to_string())
            }
        })
    }

    /// Codex's MCP servers for `request`, read on the service on the person's own Codex folder.
    /// Fails as the config read or the probe fails.
    pub(crate) async fn read_mcp_servers(
        &self,
        request: McpServersReadRequest,
    ) -> Result<ProviderMcpServersReading, DriverError> {
        let managed_settings_folder = DESCRIPTOR.managed_settings_folder();
        let requirements = CodexRequirementsSources {
            managed_settings_folder: managed_settings_folder.as_deref(),
            is_managed_preference_read: true,
        };
        Ok(read_codex_mcp_servers(
            &self.registry,
            &self.project_rules.home_folder,
            requirements,
            &request,
        )
        .await?)
    }

    /// The level and mode a new session starts at, as the account's own Codex settings for the
    /// folder set them. Fails as the account's home cannot be resolved and as the read fails.
    pub(crate) async fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> Result<StartingLevel, DriverError> {
        let service = self
            .registry
            .service_for(&params.provider_account_id)
            .await?;
        Ok(read_codex_starting_level(&service, &params.working_folder).await?)
    }

    /// The session's command list, as one group carrying the params' run and binding: the live
    /// session's list, or for a session with no live process a fresh read on its account's service
    /// over the folder its runs work in. Fails as the source cannot be resolved and as the read
    /// fails.
    pub(crate) async fn list_provider_commands(
        &self,
        params: ListProviderCommandsParams,
    ) -> Result<ProviderCommandBindingGroup, DriverError> {
        let entries = self
            .read_command_entries(
                params.session_id,
                params.binding.provider_account_id.clone(),
            )
            .await?;
        Ok(ProviderCommandBindingGroup {
            run_id: params.run_id,
            binding: params.binding,
            entries,
        })
    }

    /// Every name the session knows on Codex: the entries `list_provider_commands` lists, and no
    /// agents, since Codex's app server lists no agent roles and an agent has no written form on
    /// Codex. Fails as `list_provider_commands` fails.
    pub(crate) async fn list_known_names(
        &self,
        params: KnownNamesParams,
    ) -> Result<ProviderKnownNames, DriverError> {
        let entries = self
            .read_command_entries(params.session_id, params.binding.provider_account_id)
            .await?;
        Ok(ProviderKnownNames {
            entries,
            agents: Vec::new(),
        })
    }

    /// Follows the session's live command list until the subscription drops.
    pub(crate) fn subscribe_provider_commands(
        &self,
        params: &SubscribeProviderCommandsParams,
        listener: ProviderCommandsListener,
    ) -> ProviderCommandsSubscription {
        self.provider_commands
            .subscribe(params.session_id, listener)
    }

    /// The tier the session's live conversation last declared, as sent.
    pub(crate) fn observed_output_speed_for(
        &self,
        session_id: SessionId,
    ) -> Option<ProviderOutputSpeedState> {
        self.views.declared_output_speed(session_id)
    }

    /// The terminal-reach switch, one per place the computer has, each read from that place's
    /// terminal service: on while it is up or on its way back up. The computer has one place, the
    /// one a computer without a WSL 2 distribution names none for.
    pub(crate) fn read_rows(&self, _app_values: &ProviderRowValues) -> Vec<ProviderRow> {
        let switch = ProviderPlaceSwitch {
            place: None,
            enabled: self.registry.is_terminal_service_on(),
        };
        vec![ProviderRow::Setting {
            id: terminal_reach_row_id(),
            label: written_text(TERMINAL_REACH_ROW_LABEL),
            line: Some(written_text(TERMINAL_REACH_ROW_LINE)),
            control: ProviderSettingControl::Switch {
                places: ProviderPlaceSwitches::new(vec![switch])
                    .expect("one place is within the bounds"),
            },
        }]
    }

    /// Terminal reach on in the computer's own place, where the app stored no value.
    pub(crate) fn row_defaults() -> ProviderRowValues {
        let switches = ProviderPlaceSwitches::new(vec![ProviderPlaceSwitch {
            place: None,
            enabled: true,
        }])
        .expect("one place is within the bounds");
        Record::new(BTreeMap::from([(
            terminal_reach_row_id(),
            ProviderRowValue::Places(switches),
        )]))
        .expect("a row id is never the prototype key")
    }

    /// Turns terminal reach on or off in `params.place`: on starts the terminal service on the
    /// person's own folder unless it is on already, and the switch reads on only once it started;
    /// off answers once the service left the folder, which retires it once no terminal session is
    /// inside it. Another row is none of Codex's. Fails with `provider.place.notOffered` for a
    /// place the computer does not have, and as the start or the home's resolve fails.
    pub(crate) async fn apply_row_value(
        &self,
        params: ApplyRowValueParams,
    ) -> Result<(), DriverError> {
        if params.row_id != terminal_reach_row_id() {
            return Ok(());
        }
        if params.place.is_some() {
            return Err(DomainError::new(
                "Codex reaches terminals in no other place on this computer.".to_owned(),
                RefusalCode::ProviderPlaceNotOffered,
            )
            .into());
        }
        if !matches!(params.value, Some(ProviderValue::Switch(true))) {
            // The retirement runs on the driver's tracked tasks once the folder is free.
            drop(self.registry.stop_terminal_service());
            return Ok(());
        }
        if self.registry.is_terminal_service_on() {
            return Ok(());
        }
        self.registry.start_terminal_service().await
    }

    /// Deletes the account home's log rows from before `cutoff`, and, while no service holds the
    /// home, compacts the log database so no deleted row's text stays in its free space; a failed
    /// compaction is logged. Blocking. Fails as the delete fails.
    pub(crate) fn expire_account_home_diagnostics(
        &self,
        home: &Path,
        cutoff: SystemTime,
    ) -> Result<u64, Box<dyn Error + Send + Sync>> {
        self.log_expiry
            .expire(home, cutoff, || self.registry.is_home_quiet(home))
    }

    // Every entry of the session's command list, from the live session's list or a fresh read on
    // its account's service over the folder its runs work in.
    async fn read_command_entries(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> Result<Vec<ProviderCommandEntry>, DriverError> {
        let source = self
            .resolve_command_source(session_id, provider_account_id)
            .await?;
        let listed = self
            .provider_commands
            .compose_provider_command_list(&source)
            .await?;
        Ok(listed
            .bindings
            .into_vec()
            .into_iter()
            .flat_map(|group| group.entries)
            .collect())
    }
}

// The service's catalog, the service started first.
async fn read_service_models(service: &CodexService) -> Result<Vec<ProviderModel>, DriverError> {
    service
        .ensure_started(service.dependencies().startup_timeout)
        .await?;
    let connection = service.connection()?;
    read_codex_service_model_catalog(&connection).await
}

fn terminal_reach_row_id() -> ProviderDeclarationId {
    ProviderDeclarationId::new(TERMINAL_REACH_ROW_ID.to_owned()).expect("the row's id fits")
}

// The driver's own words, which fit a declaration's text.
fn written_text(text: &str) -> ProviderDeclarationText {
    ProviderDeclarationText::new(text.to_owned()).expect("the driver's own words fit")
}
