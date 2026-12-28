//! A Codex session's controls and the driver's reads: a level or mode move, a switch of its tool
//! servers, a side question, a compaction, a revoked rule, its command list and the names it knows;
//! the models, capabilities, sign-in, MCP servers and starting level read on a service; and the
//! terminal-reach row.

use std::collections::BTreeMap;
use std::error::Error;
use std::ops::ControlFlow;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::machine::settings::{ProviderRowValue, ProviderRowValues};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::{
    ProviderDeclarationId, ProviderDeclarationText, ProviderPlaceSwitch, ProviderPlaceSwitches,
    ProviderRow, ProviderSettingControl, ProviderValue,
};
use sidekicks_contracts::provider::driver::capabilities::{ProviderMode, ProviderModel};
use sidekicks_contracts::provider::driver::commands::ProviderCommandBindingGroup;
use sidekicks_contracts::provider::driver::compaction::CompactionAnswer;
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionCommandAnswer};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::command_sandbox::SandboxReadiness;
use sidekicks_provider::driver::context_window::CompactionSetting;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::known_names::{
    KnownNamesParams, ProviderAgent, ProviderKnownNames,
};
use sidekicks_provider::driver::contract::params_and_results::{
    ApplyRowValueParams, CompactContextParams, GetCapabilitiesResult, ListModelsParams,
    ListModesParams, ListProviderCommandsParams,
};
use sidekicks_provider::driver::contract::settings::{ProviderSettings, auto_memory_row};
use sidekicks_provider::driver::mcp_server::read::{
    McpServersReadRequest, ProviderMcpServersReading,
};
use sidekicks_provider::driver::mcp_server::status::McpServerStatusSink;
use sidekicks_provider::driver::ports::require_run_folder;
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::driver::session_control::{
    AnswerSessionCommandParams, AskSideQuestionParams, RevokeRuleParams, SideQuestionPurpose,
    StartingLevel, StartingLevelParams, UpdatePermissionLevelParams, UpdateSessionModeParams,
};
use sidekicks_provider::driver::session_inspector::{AppliedAutoMemory, UpdateAutoMemoryParams};
use sidekicks_provider::installation::same_place;
use sidekicks_provider::port::server_prompts::PromptRegistration;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use super::CodexDriver;
use crate::DESCRIPTOR;
use crate::capabilities::read_codex_model_choices;
use crate::capability_probe::probe_codex_service_capabilities;
use crate::commands::request_skills;
use crate::compaction::{CodexCompactionMark, CodexCompactionTarget, dispatch_codex_compaction};
use crate::mcp::read_codex_mcp_servers;
use crate::model_windows::join_codex_model_windows;
use crate::permission_level::list_codex_modes;
use crate::pricing::CODEX_REVIEWER_MODELS;
use crate::rules::read_codex_rule_folders;
use crate::run::turn_end_waiters::{CodexTurnEndDeadline, CodexTurnWait};
use crate::service::command::catalog::CatalogLogin;
use crate::service::home::CodexServiceKind;
use crate::service::registry::personal_folder::TerminalCommand;
use crate::service::supervisor::CodexService;
use crate::session::calls::wait_for_codex_turns;
use crate::session::errors::CodexError;
use crate::session::lifecycle_call::{
    CodexChangeAdmission, CodexLifecycleCall, call_codex_lifecycle,
};
use crate::session::recovery::build_move::CodexServiceRestart;
use crate::session::side_questions::{CodexSideQuestionStart, wait_for_side_question_answer};
use crate::session::starting_level::{read_allowed_levels, read_codex_starting_level};

/// The id of the switch that runs a Codex service on the person's own folder.
const TERMINAL_REACH_ROW_ID: &str = "terminalReach";

/// Its label.
const TERMINAL_REACH_ROW_LABEL: &str = "Reach Codex sessions started in a terminal";

/// The line under it.
const TERMINAL_REACH_ROW_LINE: &str = "Runs one Codex service while it is on, so sidekicks can \
                                       message a Codex session you typed in a terminal.";

impl CodexDriver {
    // A retained terminal may request a planned restart during its very first handshake,
    // before any hosted session asks for the driver pieces.
    async fn set_terminal_reach(
        &self,
        place: Option<Place>,
        command: TerminalCommand,
        enabled: bool,
    ) -> Result<(), DriverError> {
        if enabled {
            self.parts()?;
        }
        self.registry
            .set_terminal_reach(place, command, enabled)
            .await
    }

    /// Handles an exact command on this session’s own task, serializing changes with its turns.
    pub(crate) async fn answer_session_command(
        &self,
        params: AnswerSessionCommandParams,
    ) -> Result<SessionCommandAnswer, DriverError> {
        let mut words = params.text.split_whitespace();
        if words.next() != Some("/daybreak") {
            return Ok(SessionCommandAnswer::NotAnswered {});
        }
        if words.next().is_some() {
            return Err(crate::daybreak::refused("Use /daybreak without arguments.").into());
        }
        let session_id = params.session_id;
        self.sessions.config_forks.join(session_id).await;
        let (inbound, _turn) = self.sessions.slots.require_live_settled(session_id).await?;
        let answer = call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::ToggleDaybreak {
            reply,
        })
        .await?;
        answer.map_err(DriverError::from)
    }

    /// Moves the live conversation to another level from its next turn, once a fork onto its
    /// changed config and a conversation coming back settled, holding off any re-establishment
    /// until the move is made. Fails with `CodexError::Transport` with no live record, and as the
    /// move fails.
    pub(crate) async fn update_permission_level(
        &self,
        params: UpdatePermissionLevelParams,
    ) -> Result<(), DriverError> {
        self.parts()?
            .change_before_turn(params.session_id, |admission, reply| {
                CodexLifecycleCall::MoveLevel {
                    admission,
                    params: params.clone(),
                    reply,
                }
            })
            .await
    }
}

impl super::CodexDriverParts {
    /// Serialize a settings move or an independent agent's next opening with turn starts.
    /// Wait outside the slot for an interrupted turn to release a required fork.
    /// Fails if the session closes, the wait expires or the change fails.
    pub(crate) async fn change_before_turn<Answer>(
        &self,
        session_id: SessionId,
        change: impl Fn(
            CodexChangeAdmission,
            oneshot::Sender<Result<Answer, CodexError>>,
        ) -> CodexLifecycleCall,
    ) -> Result<Answer, DriverError> {
        let until = CodexTurnEndDeadline::for_request().at();
        let busy = || CodexError::SessionTurnInFlight { session_id };
        loop {
            if Instant::now() >= until {
                return Err(busy().into());
            }
            let (accepted, mut receipt) = oneshot::channel();
            let admission = CodexChangeAdmission { until, accepted };
            let attempt = async {
                self.config_forks.join(session_id).await;
                // Take the send hold before the slot as a fork does.
                self.run_start
                    .send_apart_from_turn_starts(session_id, async {
                        let (inbound, _turn) = self.slots.require_live_settled(session_id).await?;
                        let moved =
                            call_codex_lifecycle(&inbound, |reply| change(admission, reply))
                                .await?;
                        Ok::<_, CodexError>((inbound, moved))
                    })
                    .await
            };
            tokio::pin!(attempt);
            let (inbound, moved) = match timeout_at(until, &mut attempt).await {
                Ok(result) => result?,
                Err(_) => {
                    // Close before checking. An acceptance racing the timeout either
                    // left its receipt here or failed before touching the record.
                    receipt.close();
                    if receipt.try_recv().is_err() {
                        return Err(busy().into());
                    }
                    attempt.await?
                }
            };
            if !matches!(moved, Err(CodexError::SessionTurnInFlight { .. }))
                || Instant::now() >= until
                || !timeout_at(
                    until,
                    wait_for_codex_turns(&inbound, CodexTurnWait::Idle, None),
                )
                .await
                .unwrap_or(Ok(false))?
            {
                return moved.map_err(DriverError::from);
            }
        }
    }
}

impl CodexDriver {
    /// Moves the live conversation between Build and Plan from its next turn. Fails as the level's
    /// move does.
    pub(crate) async fn update_session_mode(
        &self,
        params: UpdateSessionModeParams,
    ) -> Result<(), DriverError> {
        self.sessions.config_forks.join(params.session_id).await;
        let (inbound, _turn) = self
            .sessions
            .slots
            .require_live_settled(params.session_id)
            .await?;
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::MoveMode {
            params,
            reply,
        })
        .await??;
        Ok(())
    }

    /// Require the updated config before the next turn. Refuse a stale range if
    /// the live project can set a limit the service hasn't confirmed.
    pub(crate) async fn update_auto_compact(
        &self,
        session_id: SessionId,
        setting: Option<CompactionSetting>,
    ) -> Result<(), DriverError> {
        self.sessions.config_forks.join(session_id).await;
        let (inbound, _turn) = self.sessions.slots.require_live_settled(session_id).await?;
        call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::MoveCompaction {
            setting,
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
        let stop = CancellationToken::new();
        let _canceled =
            (params.purpose == SideQuestionPurpose::SessionAsk).then(|| stop.clone().drop_guard());
        let answer = match (
            self.sessions.slots.require_live(params.session_id),
            &params.resume,
        ) {
            // Asked on the session's task, which reads the copy's frames; waited for off it.
            (Ok(inbound), _) => loop {
                let opening =
                    call_codex_lifecycle(&inbound, |reply| CodexLifecycleCall::AskSideQuestion {
                        params: Box::new(params.clone()),
                        stop: stop.clone(),
                        reply,
                    })
                    .await??;
                match opening {
                    CodexSideQuestionStart::Started(answer) => break answer,
                    CodexSideQuestionStart::WaitForLogin(mut held) => {
                        // Resume on the session's current service, even if the old one retired.
                        tokio::select! {
                            () = inbound.closed() => return Ok(None),
                            _ = held.wait_for(|count| *count == 0) => {}
                        }
                    }
                }
            },
            (Err(_no_live_record), Some(_)) => {
                // A canceled call may already have sent turn/start. Finish reading its id so
                // dropping the answer can interrupt that turn on its own connection.
                let parts = Arc::clone(self.parts()?);
                self.tasks
                    .spawn(async move {
                        Box::pin(parts.side_questions.ask_at_rest(
                            &parts.establishment,
                            &params,
                            stop,
                            Arc::clone(&parts.ports.usage),
                            Arc::clone(&parts.pricing),
                        ))
                        .await
                    })
                    .await
                    .map_err(super::internal)??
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
        let inbound = self.sessions.slots.require_live(session_id)?;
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
        let Ok(inbound) = self.sessions.slots.require_live(session_id) else {
            return futures::future::pending().boxed();
        };
        let run_routes = Arc::clone(&self.sessions.run_routes);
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

    /// Edit the project's files using the grant's original account, even if the
    /// session switched providers or no lead remains. Fails if the account or
    /// its configuration cannot be resolved, or the file cannot be edited.
    pub(crate) async fn revoke_rule(&self, params: RevokeRuleParams) -> Result<(), DriverError> {
        let project_folder = &params.project_folder;
        let rule = &params.rule;
        let read = |service: Arc<CodexService>| async move {
            let connection = service.connection()?;
            let (rule_folders, _payer) =
                read_codex_rule_folders(&service, &connection, Some(project_folder.as_path()))
                    .await?;
            if let Some(guest) = &service.dependencies().guest {
                return crate::rules::settings::ProjectEdit::Revoke {
                    rule_folders,
                    project_folder: project_folder.clone(),
                    rule: rule.clone(),
                }
                .send(&service, guest)
                .await;
            }
            self.project_rules
                .revoke(
                    &rule_folders,
                    &service.home().codex_home,
                    project_folder,
                    rule,
                )
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))
        };
        let account = params.provider_account_id.as_ref().ok_or_else(|| {
            DriverError::Internal("the project rule has no original account".into())
        })?;
        let guest = self
            .registry
            .session_guest(params.session_id, account)
            .await?;
        Box::pin(
            self.registry
                .read_on_account_home(account, guest.as_ref(), read),
        )
        .await
    }

    /// The models of the account the params name, else of Codex's current account, each with its
    /// windows from the catalog dump; once they are read, the reviewer's models are marked in use
    /// on the price list. A live conversation uses its own service, settings and model provider.
    /// Without one, read on the account home. A home catalog read on a lasting service
    /// that asks for a restart starts a second service beside it on the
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
        // Keep the actual parts alive across the read. An independent conversation can
        // be replaced on the same service, even with the same thread id.
        let conversation = || {
            let Some(agent) = params.independent_agent else {
                let view = params
                    .session_id
                    .and_then(|session| self.sessions.views.conversation(session))
                    .filter(|view| view.provider_account_id == *account);
                return Ok((None, view));
            };
            let Some((session, parts)) = self.agents.live(agent) else {
                return Ok((None, None));
            };
            if Some(session) != params.session_id || parts.independent_agent != Some(agent) {
                return Err(crate::service::command::changed_command_home());
            }
            let view = parts.views.conversation(session);
            if view
                .as_ref()
                .is_some_and(|view| view.provider_account_id != *account)
            {
                return Err(crate::service::command::changed_command_home());
            }
            Ok((Some(parts), view))
        };
        let (owner, current) = conversation()?;
        let live = current.as_ref();
        let read = |service: Arc<CodexService>| async move {
            service
                .ensure_started(service.dependencies().startup_timeout)
                .await?;
            let connection = service.connection()?;
            let (login, models) =
                CatalogLogin::read(&service, &connection, account, async |requests| {
                    let thread = live.map(|view| view.thread_id.clone());
                    read_codex_model_choices(
                        requests,
                        &service,
                        account,
                        thread,
                        live.map(|view| view.working_directory.as_path()),
                    )
                    .await
                })
                .await?;
            let selection = login.selection(&service, &connection);
            let windows = self
                .model_windows
                .read(&service, selection.as_ref(), Some(&models))
                .await;
            login.verify(&service)?;
            Ok::<_, DriverError>((models, windows, login))
        };
        let first = |service: Arc<CodexService>| async move {
            match read(Arc::clone(&service)).await {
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
                    Ok(ControlFlow::Break(service))
                }
                result => result.map(ControlFlow::Continue),
            }
        };
        let outcome = if let Some(view) = live {
            ControlFlow::Continue(read(Arc::clone(&view.service)).await?)
        } else {
            let guest = match params.session_id {
                Some(session) => self.registry.session_guest(session, account).await?,
                None => self.registry.preferred_guest(Some(account)).await?,
            };
            Box::pin(
                self.registry
                    .read_on_account_home(account, guest.as_ref(), |service| {
                        Box::pin(first(service))
                    }),
            )
            .await?
        };
        let (models, windows, login) = match outcome {
            ControlFlow::Continue(catalog) => catalog,
            ControlFlow::Break(service) => {
                // Replacement needs the first read's enrollment released before it can finish.
                let recovery = &self.parts()?.recovery;
                let held = Box::pin(self.registry.hold_after_restart(&service, || {
                    recovery.restart_and_wait(&service, CodexServiceRestart::Beside(None))
                }))
                .await?;
                Box::pin(held.access(read)).await?
            }
        };
        self.pricing.mark_in_use(&CODEX_REVIEWER_MODELS).await;
        login.verify_credential()?;
        let (after_owner, after) = conversation()?;
        match (&owner, &after_owner) {
            (None, None) => {}
            (Some(before), Some(after)) if Arc::ptr_eq(before, after) => {}
            _ => return Err(crate::service::command::changed_command_home().into()),
        }
        match (live, after) {
            (None, None) => {}
            (Some(before), Some(after))
                if Arc::ptr_eq(&before.service, &after.service)
                    && before.thread_id == after.thread_id
                    && before.model == after.model => {}
            _ => return Err(crate::service::command::changed_command_home().into()),
        }
        let mut models = join_codex_model_windows(models, &windows);
        if params.independent_agent.is_none()
            && let Some(view) = live
            && view.model == crate::capabilities::RESERVE_MODEL
            && view
                .service
                .thread_model_provider(&view.thread_id)
                .as_deref()
                == Some(crate::config_read::OPENAI_PROVIDER_ID)
        {
            crate::capabilities::reserve_choices(&view.service, &mut models)?;
        }
        Ok(models)
    }

    /// The capabilities, tools and version of the build Codex runs, read live on a scratch home
    /// the daemon owns, so no account and none of the person's own Codex settings are read; the
    /// scratch home's service is stopped and its folder removed after every read, failed or not.
    /// Fails as the read fails, and as the folder cannot be made or removed.
    pub(crate) async fn get_capabilities(&self) -> Result<GetCapabilitiesResult, DriverError> {
        let _one_read = self.capability_read.lock().await;
        let held = self.registry.capability_read_service().await?;
        let read = held
            .access(|service| async move { probe_codex_service_capabilities(&service).await })
            .await;
        let released = held.release().await;
        // Retirement logs its own failure even if the probe's failure takes precedence.
        let capabilities = read?;
        released?;
        Ok(capabilities)
    }

    /// Codex's MCP servers for `request`, read on the service on the person's own Codex folder.
    /// Fails as the config read or the probe fails.
    pub(crate) async fn read_mcp_servers(
        &self,
        request: McpServersReadRequest,
    ) -> Result<ProviderMcpServersReading, DriverError> {
        Ok(
            read_codex_mcp_servers(&self.registry, &self.project_rules.home_folder, &request)
                .await?,
        )
    }

    /// Resolve allowed profiles on the account and installation the session uses. Only
    /// a provider-wide list without a session or account describes the full vocabulary.
    /// Fails if the selection changes or either policy read fails.
    pub(crate) async fn list_modes(
        &self,
        params: ListModesParams,
    ) -> Result<Vec<ProviderMode>, DriverError> {
        if params.session_id.is_none() && params.provider_account_id.is_none() {
            return Ok(list_codex_modes(|_| true, &SandboxReadiness::Unread));
        }
        let account = match params.provider_account_id {
            Some(account) => account,
            None => read_current_account(&self.provider_accounts, DESCRIPTOR.provider_id()).await?,
        };
        let account = &account;
        let read = |service: Arc<CodexService>,
                    folder: Option<std::path::PathBuf>,
                    thread: Option<String>| async move {
            let connection = service.connection()?;
            let _hold = service.hold_payer(account, &connection)?;
            let allowed = read_allowed_levels(
                &connection,
                folder.as_deref(),
                params.model.as_ref().map(|id| id.as_str()),
                thread.as_deref(),
            )
            .await?;
            let sandbox = if allowed.contains(&PermissionLevel::Sandboxed) {
                service.sandbox_readiness(account).await
            } else {
                SandboxReadiness::Unread
            };
            Ok::<_, DriverError>(list_codex_modes(|level| allowed.contains(&level), &sandbox))
        };
        if let Some(view) = params
            .session_id
            .and_then(|id| self.sessions.views.conversation(id))
            .filter(|view| &view.provider_account_id == account)
        {
            let modes = read(
                view.service,
                Some(view.working_directory),
                Some(view.thread_id),
            )
            .await?;
            if !matches!(view.registration.has_changed(), Ok(false)) {
                return Err(crate::service::command::changed_command_home().into());
            }
            return Ok(modes);
        }
        let (guest, folder) = match params.session_id {
            Some(id) => (
                self.registry.session_guest(id, account).await?,
                Some(require_run_folder(&self.spawn_contexts, id).await?),
            ),
            None => (self.registry.preferred_guest(Some(account)).await?, None),
        };
        self.registry
            .read_on_account_home(account, guest.as_ref(), |service| {
                read(service, folder, None)
            })
            .await
    }

    /// The person's requested level, limited by the account's permissions. Fails if either
    /// home cannot be reached or its replies cannot be read.
    pub(crate) async fn read_starting_level(
        &self,
        params: StartingLevelParams,
    ) -> Result<StartingLevel, DriverError> {
        Ok(read_codex_starting_level(&self.registry, params).await?)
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
            .read_with_command_source(
                params.session_id,
                params.binding.provider_account_id.clone(),
                params.independent_agent.map(|agent| (agent, &params.binding_id)),
                |source, cache, live| async move {
                    Ok(cache.command_entries(&source, live).await?)
                },
            )
            .await?;
        Ok(ProviderCommandBindingGroup {
            run_id: params.run_id,
            binding: params.binding,
            entries,
        })
    }

    /// Collects reported commands and observed tool spellings from the writer's live thread.
    /// At rest the account's roles and native definitions remain. Propagates read failures.
    pub(crate) async fn list_known_names(
        &self,
        params: KnownNamesParams,
    ) -> Result<ProviderKnownNames, DriverError> {
        let mut known = ProviderKnownNames::from_definitions(params.subagent_definitions);
        if params.binding.provider_name != DESCRIPTOR.provider_id() {
            return Ok(known);
        }
        let account = &params.binding.provider_account_id;
        let mut roles = self
            .conversation_roles(
                params.session_id,
                account,
                &params.writer_binding,
                self.home_folder.clone(),
            )
            .await?;
        // Thread overrides from the pack take precedence over the account's user layer.
        for agent in &known.agents {
            roles.remove(&agent.name);
        }
        known
            .agents
            .extend(roles.into_iter().map(|(name, description)| ProviderAgent {
                name,
                description: Some(description),
            }));
        let current_parts = || match params.independent_agent {
            Some(agent) => {
                self.agents
                    .command_writer(params.session_id, agent, &params.writer_binding)
            }
            None => self.parts.get().cloned(),
        };
        let Some(parts) = current_parts() else {
            return Ok(known);
        };
        let Some(writer) = parts
            .views
            .writer(params.session_id)
            .filter(|writer| writer.source.provider_account_id == *account)
        else {
            return Ok(known);
        };
        let service = &writer.source.service;
        let Some(connection) = writer.source.current_connection() else {
            return Ok(known);
        };
        let Some(payment) = service.current_payment(account, &connection) else {
            return Ok(known);
        };
        let Ok(_payer) = service.hold_payer(account, &connection) else {
            return Ok(known);
        };
        let proxy = writer
            .source
            .proxy
            .as_ref()
            .and_then(|proxy| proxy.upgrade());
        let registration = proxy.as_ref().and_then(|proxy| proxy.binding_id());
        let current = || {
            current_parts().is_some_and(|now| Arc::ptr_eq(&parts, &now))
                && parts.views.still_writing(&writer)
                && !payment.is_cancelled()
                && service.serves_account_on(account, &connection)
                && (writer.source.proxy.is_none()
                    || proxy.as_ref().is_some_and(|proxy| {
                        proxy.is_live()
                            && proxy.origin().is_some_and(|(payer, _)| payer == account)
                            && proxy.binding_id() == registration
                    }))
        };
        if !current() {
            return Ok(known);
        }
        // The picker may load a new pack. This read uses only the writer's applied pack
        // and the connection held above, even if the service reconnects mid-read.
        let reply =
            request_skills(&connection, writer.source.working_directory.clone(), false).await;
        if !current() {
            return Ok(known);
        }
        let mut entries = parts
            .provider_commands
            .read_reply(
                params.session_id,
                &reply?,
                account.clone(),
                &writer.skill_pack,
            )?
            .entries;
        if let (Some(proxy), Some(id), Some(port)) = (
            proxy.as_ref(),
            registration.clone(),
            parts.ports.server_prompts.port(),
        ) {
            let writer = PromptRegistration {
                id,
                producer: proxy.clone(),
            };
            entries.extend(
                port.read_prompts(params.session_id, params.binding.clone(), writer)
                    .await,
            );
        }
        if current() {
            known.entries = entries;
            known.tools = proxy
                .as_ref()
                .map_or_default(|proxy| proxy.delivered_tools());
        }
        Ok(known)
    }
}

impl ProviderSettings for CodexDriver {
    fn read_rows<'a>(
        &'a self,
        app_values: ProviderRowValues,
        places: &'a [ProviderPlaceReading],
    ) -> BoxFuture<'a, Result<Vec<ProviderRow>, DriverError>> {
        async move {
            let switches = places
                .iter()
                .map(|reading| {
                    let distribution = match &reading.place {
                        Some(Place::Wsl(place)) => Some(place),
                        _ => None,
                    };
                    ProviderPlaceSwitch {
                        place: reading.place.clone(),
                        enabled: self.registry.terminal_reach_service(distribution).is_some(),
                    }
                })
                .collect();
            Ok(vec![
                auto_memory_row(&app_values),
                crate::daybreak::setting(&app_values),
                ProviderRow::Setting {
                    id: terminal_reach_row_id(),
                    label: written_text(TERMINAL_REACH_ROW_LABEL),
                    line: Some(written_text(TERMINAL_REACH_ROW_LINE)),
                    control: ProviderSettingControl::Switch {
                        places: ProviderPlaceSwitches::new(switches)
                            .expect("the command readings name at least one distinct place"),
                    },
                },
            ])
        }
        .boxed()
    }

    /// Terminal reach on in the computer's own place, where the app stored no value.
    fn row_defaults(&self) -> ProviderRowValues {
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

    fn update_auto_memory(
        &self,
        params: UpdateAutoMemoryParams,
    ) -> BoxFuture<'_, Result<AppliedAutoMemory<'_>, DriverError>> {
        async move { self.update_auto_memory(&params).await }.boxed()
    }

    fn refresh_place_settings(
        &self,
        place: Option<Place>,
        command: Option<String>,
        app_values: ProviderRowValues,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            let enabled = match app_values.as_map().get(&terminal_reach_row_id()) {
                Some(ProviderRowValue::Places(switches)) => switches
                    .as_slice()
                    .iter()
                    .find(|switch| same_place(switch.place.as_ref(), place.as_ref()))
                    .is_none_or(|switch| switch.enabled),
                _ => true,
            };
            self.set_terminal_reach(place, TerminalCommand::Checked(command), enabled)
                .await
        }
        .boxed()
    }

    fn apply_row_value(
        &self,
        params: ApplyRowValueParams,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        async move {
            if params.row_id != terminal_reach_row_id() {
                return Ok(());
            }
            let enabled = matches!(params.value, Some(ProviderValue::Switch(true)));
            self.set_terminal_reach(params.place, TerminalCommand::Stored, enabled)
                .await
        }
        .boxed()
    }
}

fn terminal_reach_row_id() -> ProviderDeclarationId {
    ProviderDeclarationId::new(TERMINAL_REACH_ROW_ID.to_owned()).expect("the row's id fits")
}

// The driver's own words, which fit a declaration's text.
fn written_text(text: &str) -> ProviderDeclarationText {
    ProviderDeclarationText::new(text.to_owned()).expect("the driver's own words fit")
}
