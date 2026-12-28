//! A session's name on Claude Code: one asked of Claude Code from the session's first exchange,
//! through `generate_session_title` on its live process, else in a one-turn process that keeps
//! nothing, whose spend is recorded and priced as the session's own, counted toward no run; and the
//! name the session goes by, told with `rename_session` to its live process or, at rest, to a short
//! process that resumes its conversation.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use sidekicks_contracts::agent::definition::ToolName;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::run::failure_cause::RunFailureCause;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::agent_run::AgentSettings;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::generation::{
    GenerationLimits, GenerationReply, GenerationRequest, GenerationTarget, PassAdmission,
};
use sidekicks_provider::driver::contract::hook_command::{HookModelRequest, hook_decision_schema};
use sidekicks_provider::driver::ports::DriverPorts;
use sidekicks_provider::driver::session_control::{
    NameSessionParams, NamingFirstMessage, RequestedEffort, SessionToolServer, SubagentPolicy,
    run_naming_pass_until,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::port::agent_hook::HookDispatch;
use sidekicks_provider::port::usage_sink::MeteredUsageOwner;
use sidekicks_provider::run::posture::compose_folderless_posture;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::ClaudeDriver;
use crate::pricing::ClaudeOneTurnCharge;
use crate::session::context_reading::read_claude_draft_context;
use crate::session::conversation_file::conversation_file_of;
use crate::session::conversation_file::title::read_claude_title;
use crate::session::establishment::context::resolve_claude_spawn_context;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::restart::ended_process::ClaudeEndedConversation;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::control::{
    ClaudeControlRequest, ClaudePermissionMode, ClaudeSessionTitleReply, ClaudeTitleSource,
};
use crate::session::transport::readings::ClaudeCatalogRead;
use crate::session::transport::spawn_legs::ClaudeSpawnBoundLegs;
use crate::spawn::arguments::ClaudeConversationStart;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::bring_up::{ClaudeRunVisibility, ClaudeSessionSpawn};
use crate::spawn::launch::installed_build::ClaudeProcessStarts;
use crate::spawn::launch::one_turn::{ClaudeOneTurnOutcome, ClaudeOneTurnRequest};
use crate::spawn::legs::{
    ClaudeSpawnLegServices, ClaudeSpawnLegsRequest, build_claude_spawn_bound_legs,
};
use crate::spawn::settings::ClaudePreApprovals;

/// The model a process on a session with no live process runs on, a naming pass's among them: the
/// small model Claude Code's own title pass runs on.
const CLAUDE_RESTING_PROCESS_MODEL: &str = "haiku";

/// How long a whole naming pass may run, its title verb and its one-turn pass together: as long
/// as one request to the process may wait.
const CLAUDE_NAMING_DEADLINE: Duration = CLAUDE_REQUEST_DEADLINE;

struct TitleSource {
    live: Option<Arc<LiveClaudeSession>>,
    account: ProviderAccountId,
}

enum StructuredPass<'a> {
    Generate {
        admission: PassAdmission,
        cancel: &'a CancellationToken,
        deadline: Instant,
    },
    Hook {
        dispatch: &'a HookDispatch,
        offers_tools: bool,
    },
}

impl ClaudeDriver {
    /// A non-default model may still need its own context reading.
    pub(crate) async fn read_generation_limits(
        &self,
        target: GenerationTarget,
    ) -> Result<GenerationLimits, DriverError> {
        let window = if let Some(window) = target.model.context_window {
            window
        } else {
            let guest = self
                .sources
                .read_guest(Some(target.session_id), Some(&target.account))
                .await?;
            let environment = self
                .sources
                .account_read_environment(&target.account, guest.as_deref())
                .await?;
            let model = target.model.id;
            let catalog = self
                .starts
                .read_model_catalog(
                    guest,
                    environment,
                    target.account,
                    ClaudeCatalogRead::Window(model),
                )
                .await?;
            read_claude_draft_context(catalog.context_usage.as_deref(), None)
                .and_then(|context| context.window)
                .ok_or_else(|| {
                    DriverError::Internal(
                        "Claude Code did not report the selected context window.".into(),
                    )
                })?
        };
        Ok(GenerationLimits {
            window,
            message_characters: None,
        })
    }

    /// Starts the pass in the same empty folder as a catalog read, with no project or memory.
    pub(crate) async fn run_generation(
        &self,
        request: GenerationRequest,
    ) -> Result<GenerationReply, DriverError> {
        let target = request.target;
        let effort = target
            .lowest_effort()
            .cloned()
            .map(RequestedEffort::from_token);
        let guest = self.sources.session_files_guest(target.session_id).await?;
        let mut legs = compose_resting_legs(
            &self.sources,
            target.session_id,
            target.account.clone(),
            Some(self.launcher.control_folder_for(guest.as_deref()).await?),
            None,
            Some(Vec::new()),
            compose_folderless_posture(PermissionLevel::Readonly),
        )
        .await?;
        legs.model = target.model.id.as_str().to_owned();
        legs.effort = effort;
        legs.auto_memory = Some(false);
        legs.spawn_environment
            .retain(|(key, _)| key != "MAX_THINKING_TOKENS");
        legs.spawn_environment
            .push(("MAX_THINKING_TOKENS".to_owned(), "0".to_owned()));
        legs.output_schema = Some(request.output_schema);
        let charge = ClaudeOneTurnCharge {
            session_id: target.session_id,
            binding_id: target.binding_id,
            owner: MeteredUsageOwner::Session,
            provider_account_id: target.account,
        };
        let deadline = Instant::now() + CLAUDE_REQUEST_DEADLINE;
        let reply = self
            .run_structured_turn(
                legs,
                charge,
                request.prompt,
                StructuredPass::Generate {
                    admission: request.admission,
                    cancel: &request.cancel,
                    deadline,
                },
            )
            .await?;
        if let Some(RunFailureCause::Refused {
            sentence,
            explanation,
            ..
        }) = reply.refusal
        {
            return Ok(GenerationReply::Refused(
                explanation
                    .or(sentence)
                    .map_or(reply.text, |words| words.as_str().to_owned()),
            ));
        }
        Ok(GenerationReply::Answer(reply.text))
    }

    fn structured_error(error: ClaudeLaunchError) -> DriverError {
        match error {
            ClaudeLaunchError::TurnStopped | ClaudeLaunchError::Unanswered { .. } => {
                DomainError::new(
                    "Claude Code did not answer in time.",
                    RefusalCode::ProviderTimeout,
                )
                .into()
            }
            ClaudeLaunchError::TurnErrored {
                text,
                account_error: Some(code),
            } => {
                let words = sidekicks_provider::driver::contract::error::read_provider_words(&text);
                DomainError::new("Claude Code could not use this account.", code)
                    .with_detail(serde_json::json!({"providerFailureDetail":words}))
                    .into()
            }
            ClaudeLaunchError::TurnErrored {
                text,
                account_error: None,
            } => DriverError::Internal(text.into()),
            error => error.into(),
        }
    }

    /// Runs a hook check without resuming the working conversation or loading its hooks.
    /// Only an agent check can inspect files.
    pub(crate) async fn run_hook_model(
        &self,
        request: HookModelRequest,
    ) -> Result<String, DriverError> {
        request
            .dispatch
            .check()
            .map_err(|reason| DriverError::Internal(reason.into()))?;
        let mut legs = compose_resting_legs(
            &self.sources,
            request.session_id,
            request.dispatch.account.clone(),
            Some(request.working_folder),
            None,
            Some(Vec::new()),
            compose_folderless_posture(PermissionLevel::Readonly),
        )
        .await?;
        legs.model = request.model;
        legs.output_schema = Some(hook_decision_schema());
        let charge = ClaudeOneTurnCharge {
            session_id: request.session_id,
            binding_id: request.binding_id,
            owner: MeteredUsageOwner::Session,
            provider_account_id: request.dispatch.account.clone(),
        };
        let reply = self
            .run_structured_turn(
                legs,
                charge,
                request.prompt,
                StructuredPass::Hook {
                    dispatch: &request.dispatch,
                    offers_tools: request.is_agent,
                },
            )
            .await?;
        Ok(reply.text)
    }

    async fn run_structured_turn(
        &self,
        mut legs: ClaudeSpawnBoundLegs,
        charge: ClaudeOneTurnCharge,
        prompt: String,
        pass: StructuredPass<'_>,
    ) -> Result<crate::spawn::launch::one_turn::ClaudeOneTurnReply, DriverError> {
        let parts = self.parts()?;
        let (offers_tools, cancel, deadline, hook, admission) = match pass {
            StructuredPass::Generate {
                cancel,
                deadline,
                admission,
            } => (false, cancel, deadline, None, Some(admission)),
            StructuredPass::Hook {
                dispatch,
                offers_tools,
            } => (
                offers_tools,
                &dispatch.cancel,
                dispatch.deadline,
                Some(dispatch.clone()),
                None,
            ),
        };
        let tools = if offers_tools {
            ["Read", "Grep", "Glob"]
                .into_iter()
                .map(|name| ToolName::new(name.to_owned()).expect("a built-in tool"))
                .collect()
        } else {
            Vec::new()
        };
        legs.agent_settings = Some(AgentSettings {
            native_access: None,
            native_role: None,
            tool_allowlist: Some(tools),
            hooks: None,
            memory: None,
            instructions: String::new(),
            turn_cap: None,
        });
        let text = OutboundText {
            text: prompt,
            origin: OutboundTextOrigin::DriverCommand,
        };
        let starts = Arc::clone(&self.starts);
        run_naming_pass_until(cancel, deadline, |stop| {
            let turn = async move {
                run_hidden_turn(&*starts, &legs, text, &stop, offers_tools, hook, admission).await
            };
            parts.session_controls.run_recorded_turn(turn, charge)
        })
        .await
        .map_err(Self::structured_error)
    }

    /// Ask the live process first. An isolated fallback takes its own payer at dispatch.
    /// Fails if the session cannot be read or the one-turn pass fails.
    pub(crate) async fn name_session(
        &self,
        params: NameSessionParams,
    ) -> Result<Option<String>, DriverError> {
        let cancel = params.cancel.clone();
        let deadline = Instant::now() + CLAUDE_NAMING_DEADLINE;
        run_naming_pass_until(&cancel, deadline, |stop| async move {
            let description =
                compose_naming_description(&params.first_message, &params.first_reply);
            let session = params.session_id;
            loop {
                let Some(source) = stop.run_until_cancelled(self.title_source(&params)).await
                else {
                    return Ok(None);
                };
                let Some(source) = source? else {
                    return Ok(None);
                };
                let Some(live) = source.live else {
                    break;
                };
                // A title may queue behind other writes. Only a guard refusal before
                // the first byte can send the live request to a replacement process.
                let unsent = CancellationToken::new();
                let withdrawn = unsent.clone();
                let pending = Arc::clone(&params.pending_move);
                let slots = self.parts()?.slots().clone();
                let original = Arc::downgrade(&live);
                let asked = live.channel.send_control_request_if(
                    ClaudeControlRequest::GenerateSessionTitle {
                        description: description.clone(),
                        persist: false,
                    },
                    Some(Arc::new(move || {
                        if pending().is_none()
                            && slots
                                .live_session(session)
                                .is_some_and(|current| original.ptr_eq(&Arc::downgrade(&current)))
                        {
                            return true;
                        }
                        withdrawn.cancel();
                        false
                    })),
                    Some(deadline),
                );
                let Some(answer) = stop.run_until_cancelled(asked).await else {
                    return Ok(None);
                };
                if unsent.is_cancelled() {
                    continue;
                }
                let title = answer
                    .ok()
                    .and_then(|answer| answer.response)
                    .and_then(|reply| {
                        serde_json::from_str::<ClaudeSessionTitleReply>(reply.get()).ok()
                    })
                    .and_then(|reply| reply.title);
                if let Some(title) = title.as_deref().and_then(clean_title) {
                    return Ok(Some(title));
                }
                break;
            }
            self.draw_title(&params, &description, &stop).await
        })
        .await
    }

    // A move can be parked behind an active turn while the old process still looks live.
    // No slot or transition is held here. A replacement closes the previous receiver too.
    async fn title_source(
        &self,
        params: &NameSessionParams,
    ) -> Result<Option<TitleSource>, DriverError> {
        loop {
            while let Some(pending) = (params.pending_move)() {
                if !pending.await {
                    return Ok(None);
                }
            }
            let source = self.read_title_source(params.session_id).await;
            if (params.pending_move)().is_none() {
                return source;
            }
        }
    }

    async fn read_title_source(
        &self,
        session: SessionId,
    ) -> Result<Option<TitleSource>, DriverError> {
        let slots = self.parts()?.slots();
        while let Some(live) = slots.live_after_transitions(session).await {
            live.wait_for_relaunch().await;
            if slots
                .live_session(session)
                .is_some_and(|current| Arc::ptr_eq(&current, &live))
            {
                return Ok(Some(TitleSource {
                    account: live.admitted_provider_account_id(),
                    live: Some(live),
                }));
            }
        }
        Ok(self
            .read_session_leg(session)
            .await?
            .map(|leg| TitleSource {
                live: None,
                account: leg.spawn_config.provider_account_id,
            }))
    }

    async fn draw_title(
        &self,
        params: &NameSessionParams,
        description: &str,
        stop: &CancellationToken,
    ) -> Result<Option<String>, DriverError> {
        let session = params.session_id;
        let controls = &self.parts()?.session_controls;
        loop {
            let Some(source) = stop.run_until_cancelled(self.title_source(params)).await else {
                return Ok(None);
            };
            let Some(TitleSource { live, account }) = source? else {
                return Ok(None);
            };
            let check = async {
                // Tear down the unsent pass before waiting for a new login.
                if (params.pending_move)().is_some() {
                    return Ok(false);
                }
                let Some(source) = stop
                    .run_until_cancelled(self.read_title_source(session))
                    .await
                else {
                    return Ok(false);
                };
                Ok::<_, DriverError>(
                    (params.pending_move)().is_none()
                        && source?.is_some_and(|current| current.account == account),
                )
            };
            let prepare = |admission| async {
                let legs = if let Some(live) = &live {
                    let auto_memory = self
                        .sources
                        .resolve_live_spawn_context(live)
                        .await
                        .map_err(|error| DriverError::Internal(Box::new(error)))?
                        .auto_memory;
                    ClaudeSpawnBoundLegs {
                        effort: None,
                        ..super::controls::one_turn_legs(live, None, None, auto_memory)
                    }
                } else {
                    compose_resting_legs(
                        &self.sources,
                        session,
                        account.clone(),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await?
                };
                let charge = ClaudeOneTurnCharge {
                    session_id: session,
                    binding_id: params.binding_id.clone(),
                    owner: MeteredUsageOwner::Session,
                    provider_account_id: legs.payer.id.clone(),
                };
                let text = OutboundText {
                    text: compose_naming_prompt(description),
                    origin: OutboundTextOrigin::DriverCommand,
                };
                let (starts, stop) = (Arc::clone(&self.starts), stop.clone());
                let turn = async move {
                    run_hidden_turn(&*starts, &legs, text, &stop, false, None, Some(admission))
                        .await
                };
                match controls.run_recorded_turn(turn, charge).await {
                    Ok(reply) => Ok(clean_title(&reply.text)),
                    Err(ClaudeLaunchError::TurnStopped) => Ok(None),
                    Err(error) => Err(DriverError::from(error)),
                }
            };
            if let Some(result) = PassAdmission::run(check, prepare).await? {
                return result;
            }
        }
    }
}

/// The name this process holds, including any provider spelling of the last name we sent.
#[derive(Default)]
pub(crate) struct ClaudeSessionTitles {
    current: Option<String>,
    startup: StartupTitle,
}

#[derive(Default, PartialEq, Eq)]
enum StartupTitle {
    #[default]
    None,
    Resume(String),
    Copy,
}

impl ClaudeSessionTitles {
    /// A copy's first title belongs to its provider record, even if it arrives after init.
    pub(crate) fn for_start(start: &ClaudeConversationStart, saved: Option<String>) -> Self {
        let startup = match start {
            ClaudeConversationStart::Resume { is_copy: true, .. } => StartupTitle::Copy,
            ClaudeConversationStart::Resume { is_copy: false, .. } => {
                saved.map_or(StartupTitle::None, StartupTitle::Resume)
            }
            ClaudeConversationStart::New { .. }
            | ClaudeConversationStart::Unkept { .. }
            | ClaudeConversationStart::Fork { .. } => StartupTitle::None,
        };
        Self {
            startup,
            ..Self::default()
        }
    }

    fn observe(&mut self, title: &str) -> Option<bool> {
        if self.current.as_deref() == Some(title) {
            return None;
        }
        self.current = Some(title.to_owned());
        match std::mem::take(&mut self.startup) {
            StartupTitle::Copy => None,
            StartupTitle::Resume(saved) => Some(saved == title),
            StartupTitle::None => Some(false),
        }
    }
}

/// Records genuine changes on the session task, in frame order. A build that omits the
/// notification holds up neither the naming pass nor the host's rename.
pub(crate) async fn observe_claude_title(
    live: &LiveClaudeSession,
    ports: &DriverPorts,
    frame_kind: &str,
    text: &str,
) {
    if frame_kind != "system/session_title_changed" {
        return;
    }
    let Ok(ClaudeSessionTitleReply {
        session_id,
        title: Some(title),
    }) = serde_json::from_str(text)
    else {
        return;
    };
    if session_id.as_ref() != Some(&live.provider_session_id) || title.trim().is_empty() {
        return;
    }
    let Some(is_replayed) = live.titles.lock().await.observe(&title) else {
        return;
    };
    if let Some(listener) = ports.session_titles.port().and_then(Weak::upgrade)
        && let Err(error) = listener
            .session_title_changed(live.session_id, title, is_replayed)
            .await
    {
        tracing::warn!(
            error = &*error as &(dyn std::error::Error + 'static),
            session_id = %live.session_id,
            "the session's provider name was not recorded"
        );
    }
}

/// Checks the latest name in Claude Code's own file before an automatic rename, including
/// changes a terminal made that the live process has not read yet. Fails on a read error.
pub(crate) async fn has_claude_title(
    environment: &[(String, String)],
    guest: Option<&sidekicks_provider::wsl::GuestHome>,
    conversation_id: &str,
) -> Result<bool, DriverError> {
    Ok(recorded_claude_title(environment, guest, conversation_id)
        .await?
        .is_some())
}

async fn recorded_claude_title(
    environment: &[(String, String)],
    guest: Option<&sidekicks_provider::wsl::GuestHome>,
    conversation_id: &str,
) -> Result<Option<String>, DriverError> {
    let Some(file) = conversation_file_of(environment, guest, conversation_id)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
    else {
        return Ok(None);
    };
    Ok(read_claude_title(&file, None)
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .filter(|title| !title.trim().is_empty()))
}

/// Tells Claude Code the host's name, yielding to an existing name for automatic choices.
/// Fails on a read error, a refused rename or an unanswered request.
pub(crate) async fn tell_live_claude_session_name(
    live: &LiveClaudeSession,
    name: String,
    is_automatic: bool,
) -> Result<(), DriverError> {
    // Control replies settle independently of title frames. Wait to compare queued frames
    // until we have the spelling Claude Code saved, even when it sends no echo at all.
    let mut titles = live.titles.lock().await;
    let environment = &live.spawn_bound_legs.spawn_environment;
    let guest = live.spawn_bound_legs.guest.as_deref();
    let conversation_id = &live.provider_session_id;
    if titles.current.as_ref() == Some(&name)
        || is_automatic
            && (titles.current.is_some()
                || titles.startup == StartupTitle::Copy
                || has_claude_title(environment, guest, conversation_id).await?)
    {
        return Ok(());
    }
    live.channel
        .send_control_request(ClaudeControlRequest::RenameSession {
            title: name.clone(),
            source: ClaudeTitleSource::Host,
            session_id: conversation_id.clone(),
        })
        .await?;
    titles.startup = StartupTitle::None;
    titles.current = Some(name);
    if let Some(saved) = recorded_claude_title(environment, guest, conversation_id).await? {
        titles.current = Some(saved);
    }
    Ok(())
}

/// The conversation `provider_session_id` a session's stored leg names, at rest on
/// `provider_account_id`'s account, where its file is found: the environment that account's
/// process runs in, in `conversation_home` where the leg names the home a switch left the
/// conversation in, and the session's folder. Fails as the session's folder or stored settings
/// cannot be read.
pub(crate) async fn stored_claude_conversation(
    sources: &ClaudeSpawnSources,
    session_id: SessionId,
    provider_account_id: ProviderAccountId,
    provider_session_id: String,
    conversation_home: Option<&Path>,
) -> Result<ClaudeEndedConversation, DriverError> {
    let legs = compose_resting_legs(
        sources,
        session_id,
        provider_account_id,
        None,
        conversation_home,
        None,
        None,
    )
    .await?;
    Ok(ClaudeEndedConversation {
        payer: legs.payer,
        guest: legs.guest,
        provider_session_id,
        spawn_environment: legs.spawn_environment,
        working_directory: legs.working_directory,
    })
}

/// The legs of a process on a session with no live process: its folder and the home of
/// `provider_account_id`'s account, or `conversation_home` where one is given, the small model and
/// no helper, since no turn the person asked for runs on it, with `tool_servers` and
/// `execution_posture` where the process reaches the session's servers. Fails as the session's
/// folder, its stored settings or the legs cannot be composed.
pub(crate) async fn compose_resting_legs(
    sources: &ClaudeSpawnSources,
    session_id: SessionId,
    provider_account_id: ProviderAccountId,
    working_folder: Option<PathBuf>,
    conversation_home: Option<&Path>,
    tool_servers: Option<Vec<SessionToolServer>>,
    execution_posture: Option<ExecutionPosture>,
) -> Result<ClaudeSpawnBoundLegs, DriverError> {
    let no_rows: ProviderRowValues = Record::default();
    let context = resolve_claude_spawn_context(
        sources,
        working_folder,
        session_id,
        provider_account_id,
        &no_rows,
    )
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))?
    .in_conversation_home(sources, conversation_home)
    .await?;
    build_claude_spawn_bound_legs(
        ClaudeSpawnLegsRequest {
            session_id,
            model: CLAUDE_RESTING_PROCESS_MODEL.to_owned(),
            effort: None,
            execution_posture,
            subagent_policy: Some(SubagentPolicy::Disabled {}),
            auto_compact_percent: None,
            tool_servers,
            output_schema: None,
            on_mcp_server_status: None,
            command_channel: None,
            context,
            continues_interrupted_turn: false,
            resume_prompt: None,
        },
        &ClaudeSpawnLegServices::of(sources),
    )
    .await
    .map_err(|error| DriverError::Internal(Box::new(error)))
}

// A short hidden pass starts in an empty conversation and records its own usage.
async fn run_hidden_turn(
    starts: &dyn ClaudeProcessStarts,
    legs: &ClaudeSpawnBoundLegs,
    text: OutboundText,
    stop: &CancellationToken,
    offers_tools: bool,
    hook: Option<HookDispatch>,
    admission: Option<PassAdmission>,
) -> ClaudeOneTurnOutcome {
    // A pass stopped while its legs were composed starts no process, so spends nothing.
    if stop.is_cancelled()
        || hook
            .as_ref()
            .is_some_and(|dispatch| dispatch.check().is_err())
    {
        return ClaudeOneTurnOutcome {
            reply: Err(ClaudeLaunchError::TurnStopped),
            spend: None,
        };
    }
    starts
        .run_one_turn(ClaudeOneTurnRequest {
            staged: None,
            admission,
            hook,
            spawn: ClaudeSessionSpawn {
                legs,
                session_rules: &[],
                step_bound: None,
                in_process_servers: None,
                path_rules: legs.path_rules(),
                // A hidden turn has no tool server.
                config_sources: None,
            },
            provider_account_id: legs.payer.id.clone(),
            resume_handle: None,
            // No one watches a hidden turn, so it refuses anything that would ask.
            permission_mode: Some(ClaudePermissionMode::DontAsk),
            pre_approvals: ClaudePreApprovals::Kept,
            visibility: ClaudeRunVisibility::Hidden { offers_tools },
            text,
            stop: stop.clone(),
            // Its helper tool is withheld.
            message_checks: None,
        })
        .await
}

// What the session is about, as its first exchange shows it; a message of files alone is said to
// be files, so its stand-in words are not read as the person's.
fn compose_naming_description(first_message: &NamingFirstMessage, first_reply: &str) -> String {
    let opening = match first_message {
        NamingFirstMessage::Words(words) => format!("The person wrote:\n{words}"),
        NamingFirstMessage::FilesAlone(carried) => {
            format!("The person sent files with no words: {carried}.")
        }
    };
    format!("{opening}\n\nThe reply began:\n{first_reply}")
}

// The one-turn pass's message.
fn compose_naming_prompt(description: &str) -> String {
    format!(
        "Write a title of a few words for the conversation that began with this exchange. \
         Answer with the title alone, with no quotes and no other words.\n\n{description}"
    )
}

// The title's first non-blank line, its surrounding quotes and spaces taken off; `None` when
// nothing is left.
fn clean_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let title = line
        .trim_matches(|character: char| matches!(character, '"' | '\'' | '`' | '“' | '”'))
        .trim();
    (!title.is_empty()).then(|| title.to_owned())
}
