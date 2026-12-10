//! A Codex session's controls and the driver's reads: a level or mode move, a switch of its tool
//! servers, a side question, a compaction, a revoked rule, its command list and the names it knows;
//! the models, capabilities, sign-in, MCP servers and starting level read on a service; and the
//! terminal-reach row.

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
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
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::known_names::{KnownNamesParams, ProviderKnownNames};
use sidekicks_provider::driver::contract::params_and_results::{
    ApplyRowValueParams, CompactContextParams, GetCapabilitiesResult, ListModelsParams,
    ListProviderCommandsParams,
};
use sidekicks_provider::driver::mcp_server::read::{
    McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::session_switch::McpSessionSwitch;
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::driver::session_control::{
    AskSideQuestionParams, RevokeRuleParams, SessionToolServer, StartingLevel, StartingLevelParams,
    UpdatePermissionLevelParams, UpdateSessionModeParams,
};

use super::CodexDriver;
use crate::DESCRIPTOR;
use crate::capabilities::read_codex_service_model_catalog;
use crate::capability_probe::probe_codex_service_capabilities;
use crate::compaction::{CodexCompactionMark, CodexCompactionTarget, dispatch_codex_compaction};
use crate::mcp::read_codex_mcp_servers;
use crate::mcp::requirements::CodexRequirementsSources;
use crate::model_windows::join_codex_model_windows;
use crate::pricing::CODEX_REVIEWER_MODELS;
use crate::run::turn_end_waiters::CodexTurnWait;
use crate::service::home::CodexServiceKind;
use crate::service::registry::CodexHomeResolver;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::calls::wait_for_codex_turns;
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::{CodexLifecycleCall, call_codex_lifecycle};
use crate::session::recovery::build_move::CodexServiceRestart;
use crate::session::side_questions::wait_for_side_question_answer;
use crate::session::starting_level::read_codex_starting_level;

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
    /// `provider.unavailable` in Codex's words where it gave no answer otherwise; refused as the
    /// session's process unavailable with neither a live record nor a resume handle, and fails as
    /// the ask fails.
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

    /// Compacts the live conversation in a turn of Codex's own, which holds back every turn the
    /// daemon starts until it ends, settling on the completion of Codex's compaction item. Fails
    /// with `DriverError::SessionTurnInFlight`, nothing sent, while a turn of the session is in
    /// flight or a goal's run waits for the next turn Codex starts by itself.
    pub(crate) async fn compact_context(
        &self,
        params: CompactContextParams,
    ) -> Result<CompactionAnswer, DriverError> {
        let session_id = params.session_id;
        let inbound = self.slots.require_live(session_id)?;
        let Some((mark, reading)) = CodexCompactionMark::begin(&inbound).await? else {
            return Err(DriverError::SessionTurnInFlight { session_id });
        };
        let connection = reading.connection?;
        Ok(dispatch_codex_compaction(
            &connection,
            mark,
            &self.pending_compactions,
            CodexCompactionTarget {
                session_id,
                provider_account_id: &reading.provider_account_id,
                thread_id: &reading.thread_id,
                wait_key: &reading.wait_key,
            },
        )
        .await)
    }

    /// Answers once what refused the session's compaction for a turn changed: no goal's run claims
    /// its next turn, and then its record holds no turn in flight, or the record left. A session
    /// with no live record holds no turn to change, so it never answers.
    pub(crate) fn when_turn_changes(&self, session_id: SessionId) -> BoxFuture<'static, ()> {
        let Ok(inbound) = self.slots.require_live(session_id) else {
            return futures::future::pending().boxed();
        };
        let run_routes = Arc::clone(&self.run_routes);
        async move {
            run_routes.when_goal_turn_unclaimed(session_id).await;
            // A record that left or closed is a change too: the next ask reads what stands.
            if let Err(closed) = wait_for_codex_turns(&inbound, CodexTurnWait::Idle, None).await {
                tracing::debug!(
                    session_id = %session_id,
                    error = &closed as &(dyn Error + 'static),
                    "a held compaction's turn wait ended with its session"
                );
            }
        }
        .boxed()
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
    /// on the price list. They are read on the service the registry's read on an account's home
    /// takes, a session named or not, so a read alone leaves no Codex process running. A catalog
    /// read on a lasting service that asks for a restart starts a second service beside it on the
    /// build the program resolves to now and reads once more there. Refused
    /// `provider.account.notRegistered` with no account named and none to run on; fails as the
    /// service's start or the catalog read fails.
    pub(crate) async fn list_models(
        &self,
        params: ListModelsParams,
    ) -> Result<Vec<ProviderModel>, DriverError> {
        let provider_account_id = match params.provider_account_id {
            Some(provider_account_id) => provider_account_id,
            None => read_current_account(&self.provider_accounts, DESCRIPTOR.provider_id()).await?,
        };
        let account = &provider_account_id;
        // The catalog and its windows, everything the list reads on the service.
        let read = |mut service: Arc<CodexService>| async move {
            let models = match read_service_models(&service).await {
                // A transient service runs the build the program resolves to now.
                Err(DriverError::Internal(error))
                    if service.kind() != CodexServiceKind::Transient
                        && std::iter::successors(
                            Some(&*error as &(dyn std::error::Error + 'static)),
                            |&current| current.source(),
                        )
                        .find_map(|current| current.downcast_ref::<CodexError>())
                        .is_some_and(CodexError::asks_for_restart) =>
                {
                    self.parts()?
                        .recovery
                        .restart_and_wait(&service, CodexServiceRestart::Beside(None))
                        .await?;
                    // The home's service is now the one started beside the first.
                    service = self.registry.service_for(account).await?;
                    read_service_models(&service).await?
                }
                read => read?,
            };
            let windows = self.model_windows.refresh(&service, Some(&models)).await;
            Ok::<_, DriverError>((models, windows))
        };
        let (models, windows) = Box::pin(
            self.registry
                .read_on_account_home(account, |service| Box::pin(read(service))),
        )
        .await?;
        self.pricing.mark_in_use(&CODEX_REVIEWER_MODELS).await;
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

    /// The level and mode a new session starts at, as the person's own Codex settings for the
    /// folder set them, read on the person's own Codex folder since no account's home carries their
    /// config, on a service whose throwaway conversation unloads as its connection drops;
    /// Read-only with Codex's words as the warning where Codex refuses the read. Fails as
    /// `read_on_personal_folder` fails, a service that cannot be started or reached among them,
    /// and as `read_codex_starting_level` fails.
    pub(crate) async fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> Result<StartingLevel, DriverError> {
        let working_folder = params.working_folder;
        Ok(self
            .registry
            .read_on_personal_folder(PersonalFolderRead::Probe, |service| async move {
                read_codex_starting_level(&service, &working_folder).await
            })
            .await?)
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
    /// inside it, a service a stopped daemon left there joined first so it is retired too. Another
    /// row is none of Codex's. Fails with `provider.place.notOffered` for a place the computer does
    /// not have, and as the start, the join or the home's resolve fails.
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
            let joined = if self.registry.terminal_home_service().is_none() {
                self.registry.join_kept_terminal_service().await
            } else {
                Ok(())
            };
            // The retirement runs on the driver's tracked tasks once the folder is free; a join
            // that failed is taken off the folder too.
            drop(self.registry.stop_terminal_service());
            return joined;
        }
        if self.registry.is_terminal_service_on() {
            return Ok(());
        }
        self.registry.start_terminal_service().await
    }

    // Every entry of the session's command list, from the live session's list or a fresh read on
    // a service on its account's home over the folder its runs work in.
    async fn read_command_entries(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
    ) -> Result<Vec<ProviderCommandEntry>, DriverError> {
        let listed = self
            .read_with_command_source(session_id, provider_account_id, |source| async move {
                Ok::<_, DriverError>(
                    self.provider_commands
                        .compose_provider_command_list(&source)
                        .await?,
                )
            })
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
