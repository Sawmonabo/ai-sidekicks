//! A conversation's resume on its service: the `thread/resume` request, what its reply and the
//! paged turn history read back, and the resume's result once the steps that can fail are done.

use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::session_control::{
    DriverResumeResult, RequestedEffort, ResumedRunAnswer,
};
use sidekicks_provider::port::agent_tree_lookup::AgentTreeLookup;
use sidekicks_provider::spawned_version::to_binding_version_carriers;
use tokio_util::sync::CancellationToken;

use super::CodexSessionEstablishment;
use super::adoption::registration::Reservation;
use super::mcp_read::{
    CallTable, CodexCall, CodexServerRead, compose_codex_call_table, send_with_stale_name_resend,
};
use crate::app_server_protocol::{THREAD_RESUME_METHOD, ThreadResumeParams, TurnItemsView};
use crate::capabilities::read_codex_service_model_catalog;
use crate::exec_relay::selection::{check_owner, select_environment};
use crate::exec_relay::session_environments::{SessionEnvironment, add_codex_session_environment};
use crate::goals::{ResumeGoals, check_goal_before_resume};
use crate::mcp::session_table::CodexLoadedServers;
use crate::output_speed::{
    compose_codex_service_tier, read_codex_declared_tier, resolve_codex_output_speed_level,
};
use crate::permission_level::{CodexProfileFolders, compose_codex_level_settings};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::service::trust::ThreadHooks;
use crate::session::controls::update_codex_turn_defaults;
use crate::session::errors::CodexError;
use crate::session::fork::CodexRecoveryFork;
use crate::session::history::{
    CodexListedTurn, compose_codex_newest_turn_page, read_codex_resumed_newest_turn,
    read_codex_turns,
};
use crate::session::level_fallback::{
    CodexProfileFallback, loaded_profile_fallback, read_codex_profile_fallback,
};
use crate::session::slots::unsubscribe_codex_thread;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::memories::compose_codex_memory_config;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::thread::settings::tool_servers::recovery::live_route;
use crate::thread::settings::{
    CodexServiceTierChange, CodexThreadSettings, MCP_SERVERS_KEY,
    compose_codex_bare_thread_resume_params, compose_codex_level_config,
    compose_codex_thread_resume_params, set_codex_project_config,
};
use crate::thread::view::{CodexThreadPaths, CodexThreadStatus, read_thread};
use crate::transport::connection::CodexAppServerConnection;

/// Whether Codex is applying a new configuration or returning a loaded conversation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeKind {
    /// Start from saved history and the requested settings.
    Cold,
    /// Keep an existing subscription.
    Held,
    /// Reopen this service's conversation after changing browser tools.
    Reopen,
    /// Check the live turn's items before accepting an adopted route.
    LoadedAdoption {
        /// The subscription was already ours.
        was_held: bool,
    },
}

/// Only the request Codex accepted establishes settings. A retry can load a different table.
pub(super) struct ResumeReply {
    /// V3 call model where the conversation's original settings are known.
    pub(super) realtime_model: Option<String>,
    /// The accepted response.
    pub(super) reply: Box<RawValue>,
    /// A different permission profile applied by the service.
    pub(super) fallback: Option<CodexProfileFallback>,
    /// Hooks from this attempt's server table.
    pub(super) hooks: ThreadHooks,
    needs_hook_fork: bool,
}

impl CodexSessionEstablishment {
    /// Resume with the saved settings, checking the returned profile and hooks.
    /// A failed check releases only a subscription created by this request.
    pub(super) async fn request_resume_with_settings(
        services: &CodexServiceRegistry,
        record: &CodexSessionRecord,
        settings: &CodexThreadSettings,
        service: &CodexService,
        connection: &CodexAppServerConnection,
        tool_servers: Option<&CodexDaemonToolServers>,
        kind: ResumeKind,
    ) -> Result<ResumeReply, CodexError> {
        let call = CodexCall::new(service, &record.provider_account_id, connection)?;
        // The level rebuilt from the record; one the model no longer lists resumes at standard.
        let output_speed = resolve_codex_output_speed_level(
            || read_codex_service_model_catalog(connection, Some((service, &record.thread_id))),
            &settings.model,
            record.output_speed_request.clone(),
        )
        .await
        .map_err(CodexError::Driver)?;
        let service_tier =
            compose_codex_service_tier(output_speed.as_deref()).map(CodexServiceTierChange);
        let thread_id = record.thread_id.as_str();
        let retained = tool_servers.is_some_and(CodexDaemonToolServers::has_installed_servers);
        let newly_claimed = matches!(
            kind,
            ResumeKind::Cold | ResumeKind::LoadedAdoption { was_held: false }
        );
        let (reply, hooks, environment, realtime_model, _payer) = send_with_stale_name_resend(
            connection,
            &settings.working_directory,
            CodexServerRead::Session,
            move |mut loaded| {
                let service_tier = service_tier.clone();
                async move {
                    let (table, hooks) = compose_codex_call_table(
                        services,
                        call,
                        settings,
                        tool_servers,
                        &mut loaded,
                        match kind {
                            ResumeKind::Cold | ResumeKind::Reopen => {
                                CallTable::NewThread { retained }
                            }
                            ResumeKind::Held | ResumeKind::LoadedAdoption { .. } => {
                                CallTable::Loaded {
                                    retained,
                                    previous: record.mcp_proxy().map(AsRef::as_ref),
                                    retain_search: matches!(kind, ResumeKind::Held),
                                }
                            }
                        },
                    )
                    .await?;
                    let mut resume = compose_codex_thread_resume_params(
                        settings,
                        table,
                        &loaded,
                        thread_id.to_owned(),
                    );
                    // On a cold resume a model override also disables restoration
                    // of persisted effort. The mode update below reasserts our
                    // model, using the reply's effort only on that same model.
                    if matches!(kind, ResumeKind::Cold) && settings.thread_effort().is_none() {
                        resume.model = None;
                    }
                    // The history is paged afterwards instead of arriving on one reply.
                    resume.exclude_turns = Some(true);
                    resume.initial_turns_page = Some(compose_codex_newest_turn_page(match kind {
                        ResumeKind::LoadedAdoption { .. } => TurnItemsView::Full,
                        ResumeKind::Cold | ResumeKind::Held | ResumeKind::Reopen => {
                            TurnItemsView::NotLoaded
                        }
                    }));
                    set_codex_project_config(
                        &mut resume.config,
                        &settings.working_directory,
                        true,
                        &loaded,
                        settings.level,
                    )
                    .await;
                    hooks.apply(&mut resume.config);
                    resume.service_tier = service_tier;
                    let payer = call.hold()?;
                    let environment = record
                        .prepare_reactivation(call, settings, &mut resume)
                        .await?;
                    let resumed =
                        request_thread_resume(connection, thread_id, &resume, &hooks.guards(&[]))
                            .await;
                    if newly_claimed && resumed.as_ref().is_err_and(is_subscription_uncertain) {
                        unsubscribe_codex_thread(connection, thread_id).await;
                    }
                    resumed.map(|reply| (reply, hooks, environment, loaded.realtime_model, payer))
                }
            },
        )
        .await?;
        let checked = async {
            call.check()?;
            select_environment(
                service,
                connection,
                &record.inbound,
                thread_id,
                settings,
                &environment,
            )
            .await?;
            let fallback = match kind {
                ResumeKind::Cold => {
                    read_codex_profile_fallback(connection, &reply, settings).await?
                }
                ResumeKind::Held | ResumeKind::Reopen | ResumeKind::LoadedAdoption { .. } => {
                    loaded_profile_fallback(&reply, settings)
                }
            };
            let needs_hook_fork = match kind {
                ResumeKind::LoadedAdoption { .. } => false,
                ResumeKind::Held => !hooks.check_loaded(connection, thread_id, &reply).await?,
                ResumeKind::Cold | ResumeKind::Reopen => {
                    hooks.confirm(connection, thread_id, &reply).await?;
                    false
                }
            };
            settings.hook_admission()?.verify(service)?;
            // A loaded conversation can retain its old settings. A fresh read proves
            // nothing about an adopted thread whose original model we never observed.
            let realtime_model = match kind {
                ResumeKind::Cold => realtime_model,
                ResumeKind::Held | ResumeKind::Reopen => {
                    realtime_model.filter(|model| record.realtime_model.as_ref() == Some(model))
                }
                ResumeKind::LoadedAdoption { .. } => None,
            };
            Ok(ResumeReply {
                realtime_model,
                reply,
                fallback,
                hooks,
                needs_hook_fork,
            })
        }
        .await;
        if checked.is_err() && newly_claimed {
            unsubscribe_codex_thread(connection, thread_id).await;
        }
        checked
    }
}

/// What a resume reads back: the conversation's turns, the newest of them, whether the session
/// held the conversation on the service before it, where the conversation stands, its declared
/// tier, its effort, the profile Codex runs it under in place of the one its level asked for, and
/// the instruction files and folder the reply names.
pub(super) struct CodexResumedThread {
    /// The conversation's saved setting with access checked on this service.
    pub(super) daybreak: crate::daybreak::Daybreak,
    /// The conversation's turns, oldest first, each with its items not loaded.
    pub(super) listed_turns: Vec<CodexListedTurn>,
    /// The newest turn the resume's reply named, the live one where a turn runs.
    pub(super) newest_turn_id: Option<String>,
    /// Whether the session held the conversation on the service before the resume.
    pub(super) was_held: bool,
    /// The held conversation still has an earlier personal hook selection.
    pub(super) needs_hook_fork: bool,
    /// Which hook route the accepted resume left available to helpers.
    pub(super) has_daemon_hook_rows: bool,
    /// V3 call model confirmed for this resume.
    pub(super) realtime_model: Option<String>,
    /// Where the conversation stands, as the reply reads it.
    pub(super) status: Option<CodexThreadStatus>,
    /// The tier the reply declares.
    pub(super) declared_output_speed: Option<ProviderOutputSpeedState>,
    /// The applied level to carry into the mode update or continuation fork.
    pub(super) reasoning_effort: Option<RequestedEffort>,
    /// The instruction files and folder the reply names.
    pub(super) thread_paths: CodexThreadPaths,
    /// The profile Codex fell back to, `None` where it runs the one the level asked for.
    pub(super) profile_fallback: Option<CodexProfileFallback>,
}

// Preserve the role on a helper reopen. Only the lead gets its conversation overrides back.
async fn compose_reopen_params(
    thread_id: &str,
    folders: &CodexProfileFolders,
    level: PermissionLevel,
    auto_memory: Option<bool>,
    loaded: &CodexLoadedServers,
    servers: Map<String, Value>,
) -> ThreadResumeParams {
    let posture = compose_codex_level_settings(level, folders);
    let mut config = compose_codex_level_config(level, folders);
    config.extend(compose_codex_memory_config(
        auto_memory,
        loaded.is_legacy_memories_key_set(),
    ));
    config.insert(MCP_SERVERS_KEY.to_owned(), servers.into());
    let mut params = compose_codex_bare_thread_resume_params(thread_id.to_owned());
    params.cwd = Some(folders.working_directory.to_string_lossy().into_owned());
    params.permissions = Some(posture.permissions);
    params.approval_policy = Some(posture.approval_policy.into());
    params.approvals_reviewer = Some(posture.approvals_reviewer.into());
    params.config = Some(config);
    set_codex_project_config(
        &mut params.config,
        &folders.working_directory,
        true,
        loaded,
        level,
    )
    .await;
    params
}

/// The authority under which this session reopens a conversation.
#[derive(Clone, Copy)]
pub(in crate::session) enum ReopenTarget<'a> {
    /// The lead or an already reserved helper on this session's route.
    Registered(Option<&'a str>),
    /// An attached helper from the saved or running tree.
    RestoreHelper(Option<&'a str>),
    /// A direct-input helper whose ancestry was checked on this dial.
    ApprovedHelper(Option<&'a dyn AgentTreeLookup>),
}

impl CodexSessionRecord {
    // Called under the payer hold on every attempt. A loaded listing is no proof
    // against a cold resume: Codex may replace an idle thread at request time.
    async fn prepare_reactivation(
        &self,
        call: CodexCall<'_>,
        settings: &CodexThreadSettings,
        params: &mut ThreadResumeParams,
    ) -> Result<String, CodexError> {
        let environment = add_codex_session_environment(
            call.service,
            call.connection,
            SessionEnvironment::conversation(self.session_id, settings.agent.as_deref()),
        )
        .await?;
        if let ResumeGoals::Disabled =
            check_goal_before_resume(call.service, call.connection, &params.thread_id).await?
        {
            params
                .config
                .get_or_insert_default()
                .insert("features.goals".to_owned(), Value::Bool(false));
        }
        call.check()?;
        check_owner(call.service, &self.inbound, &self.thread_id, settings)?;
        Ok(environment)
    }

    /// Reopens a helper or a conversation needed for an approval or a turn lookup. A helper's
    /// pending asks can follow the reply immediately, so its registration precedes the request.
    /// A failed reopen releases only the registration this call made.
    pub(in crate::session) async fn reopen_thread(
        &self,
        services: &CodexServiceRegistry,
        connection: &CodexAppServerConnection,
        thread_id: &str,
        items_view: TurnItemsView,
        target: ReopenTarget<'_>,
    ) -> Result<Box<RawValue>, CodexError> {
        let call = CodexCall::new(&self.service, &self.provider_account_id, connection)?;
        let settings = self.fresh_thread_settings(services, call, None).await?;
        let servers = self.daemon_tool_servers.as_ref();
        let page = compose_codex_newest_turn_page(items_view);
        let settings = &settings;
        send_with_stale_name_resend(
            connection,
            &settings.working_directory,
            CodexServerRead::Session,
            |mut loaded| {
                let page = page.clone();
                async move {
                    let (table, hooks) = compose_codex_call_table(
                        services,
                        call,
                        settings,
                        servers,
                        &mut loaded,
                        CallTable::Subscription,
                    )
                    .await?;
                    if thread_id != self.thread_id {
                        hooks.check_helper_scope()?;
                    }
                    let mut params = compose_reopen_params(
                        thread_id,
                        &settings.profile_folders,
                        settings.level,
                        settings.effective_auto_memory(),
                        &loaded,
                        table,
                    )
                    .await;
                    params.initial_turns_page = Some(page);
                    if thread_id == self.thread_id {
                        settings.apply_lead_access(params.config.get_or_insert_with(Map::new));
                        params.developer_instructions = settings.developer_instructions(&loaded);
                    }
                    hooks.apply(&mut params.config);
                    let _payer = call.hold()?;
                    // Only V2 thread-spawn children resume through their parent.
                    // A direct-input helper can cold-start like the lead.
                    let direct = thread_id == self.thread_id
                        || crate::session::helper_roles::search::prepare_helper_resume(
                            self.mcp_proxy().map(AsRef::as_ref),
                            connection,
                            thread_id,
                            self.session_id,
                            target,
                            &mut params.config,
                        )
                        .await?;
                    let environment = if direct {
                        Some(
                            self.prepare_reactivation(call, settings, &mut params)
                                .await?,
                        )
                    } else {
                        // Even an attach through the parent emits the idle
                        // event that can continue this child's own goal.
                        crate::goals::storage::check_inherited(
                            call.service,
                            call.connection,
                            thread_id,
                        )
                        .await?;
                        None
                    };
                    call.check()?;
                    let reservation = match target {
                        ReopenTarget::Registered(_) => {
                            check_owner(call.service, &self.inbound, thread_id, settings)?;
                            None
                        }
                        ReopenTarget::RestoreHelper(_) | ReopenTarget::ApprovedHelper(_) => {
                            Reservation::restore_helper(self, connection, thread_id)?
                        }
                    };
                    let reply =
                        request_thread_resume(connection, thread_id, &params, &hooks.guards(&[]))
                            .await;
                    let refused = reply
                        .as_ref()
                        .is_err_and(|error| !is_subscription_uncertain(error));
                    let resumed = async {
                        let reply = reply?;
                        if let Some(environment) = environment {
                            call.check()?;
                            select_environment(
                                &self.service,
                                connection,
                                &self.inbound,
                                thread_id,
                                settings,
                                &environment,
                            )
                            .await?;
                        }
                        hooks.confirm(connection, thread_id, &reply).await?;
                        if matches!(target, ReopenTarget::ApprovedHelper(_))
                            && (settings.level != self.effective_level()
                                || loaded_profile_fallback(&reply, settings).is_some())
                        {
                            return Err(CodexError::Transport {
                                detail: "Codex could not confirm the helper’s permissions."
                                    .to_owned(),
                                cause: None,
                            });
                        }
                        call.check()?;
                        Ok(reply)
                    }
                    .await;
                    if let Some(reservation) = reservation {
                        if resumed.is_ok() {
                            reservation.commit();
                        } else if refused {
                            reservation.refused();
                        } else {
                            reservation.rollback().await;
                        }
                    }
                    resumed
                }
            },
        )
        .await
    }
}

// A lost or malformed reply can leave a subscription even though the resume failed.
fn is_subscription_uncertain(error: &CodexError) -> bool {
    matches!(
        error,
        CodexError::Unanswered { .. } | CodexError::Transport { .. }
    )
}

/// `thread/resume` of `thread_id` with `params`, and the reply. Fails as the request does, and
/// when the reply names another conversation: Codex started a replacement.
pub(super) async fn request_thread_resume(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    params: &ThreadResumeParams,
    guards: &[&CancellationToken],
) -> Result<Box<RawValue>, CodexError> {
    let reply = connection
        .request_guarded_start(THREAD_RESUME_METHOD, params, guards)
        .await?;
    let thread = read_thread(&reply, THREAD_RESUME_METHOD)?;
    if thread.id != thread_id {
        return Err(CodexError::Transport {
            detail: format!(
                "Resume handle {thread_id} was answered by thread {}; the provider started a \
                 replacement conversation rather than resuming.",
                thread.id
            ),
            cause: None,
        });
    }
    Ok(reply)
}

/// What the resume `reply` of the record's conversation reads back, its turns read page by page
/// on `connection`, with the reply's newest turn, the live one where a turn runs, added where the
/// pages lack it, with `profile_fallback`, the profile a resume with the settings showed Codex fell
/// back to. Fails as the turns' read does.
pub(super) async fn read_resumed_thread(
    service: &CodexService,
    record: &CodexSessionRecord,
    connection: &CodexAppServerConnection,
    accepted: ResumeReply,
    was_held: bool,
) -> Result<CodexResumedThread, CodexError> {
    let reply = &*accepted.reply;
    let mut listed_turns = read_codex_turns(connection, &record.thread_id).await?;
    let newest_turn = read_codex_resumed_newest_turn(reply);
    let newest_turn_id = newest_turn.as_ref().map(|newest| newest.id.clone());
    if let Some(newest) = newest_turn
        && !listed_turns.iter().any(|listed| listed.id == newest.id)
    {
        listed_turns.push(newest);
    }
    let thread = read_thread(reply, THREAD_RESUME_METHOD)?;
    Ok(CodexResumedThread {
        daybreak: crate::daybreak::Daybreak::read(
            service,
            &record.provider_account_id,
            connection,
            &thread,
            &record.thread_settings.working_directory,
        )
        .await,
        listed_turns,
        newest_turn_id,
        was_held,
        has_daemon_hook_rows: accepted.hooks.has_daemon,
        realtime_model: accepted.realtime_model,
        needs_hook_fork: accepted.needs_hook_fork,
        status: thread.status,
        declared_output_speed: read_codex_declared_tier(record.session_id, reply),
        reasoning_effort: record.thread_settings.restored_effort(reply),
        thread_paths: service.personal_thread_paths(reply),
        profile_fallback: accepted.fallback,
    })
}

impl CodexResumedThread {
    /// A held conversation can need a checked fork before its first continuation.
    pub(super) fn needs_fork(&self, will_continue: bool, changed: bool) -> bool {
        will_continue
            && self.status == Some(CodexThreadStatus::Idle)
            && (changed || (self.was_held && self.profile_fallback.is_some()))
    }
}

/// The settings prepared for a resume and its optional continuation fork.
pub(super) struct ContinuationSettings<'a> {
    /// Tracks the checked fork with its source through the remaining waits.
    pub(super) reservation: Option<&'a mut Reservation>,
    /// Settings prepared for this resume.
    pub(super) settings: &'a CodexThreadSettings,
    /// The services used to compose the fork's tool table.
    pub(super) services: &'a CodexServiceRegistry,
}

/// Confirms the session's mode before binding it. If an idle thread ignored fresh settings, a
/// recovery turn starts on a checked fork whose handle goes into the relaunch write.
pub(super) async fn prepare_adoption(
    record: &CodexSessionRecord,
    servers: Option<&CodexDaemonToolServers>,
    call: CodexCall<'_>,
    resumed: &CodexResumedThread,
    binding_id: &RuntimeBindingId,
    runs: Vec<ResumedRunAnswer>,
    continuation: ContinuationSettings<'_>,
) -> Result<(DriverResumeResult, Option<CodexRecoveryFork>), CodexError> {
    call.check()?;
    let service = call.service;
    let Some(version) = service.version_reading() else {
        return Err(CodexError::Transport {
            detail: "The Codex service reported no version for the resumed session's binding."
                .to_owned(),
            cause: None,
        });
    };
    let connection = call.connection;
    let settings = continuation.settings;
    settings.hook_admission()?.verify(service)?;
    let fork = if let Some(reservation) = continuation.reservation {
        Some(
            CodexRecoveryFork::prepare(
                record,
                settings,
                continuation.services,
                servers,
                service,
                connection,
                reservation,
            )
            .await?,
        )
    } else {
        let _payer = call.hold()?;
        update_codex_turn_defaults(
            connection,
            &record.thread_id,
            Some(settings.collaboration_mode(record.session_mode, None)),
            Some(
                resumed
                    .profile_fallback
                    .as_ref()
                    .and_then(|fallback| fallback.level)
                    .unwrap_or(settings.level),
            ),
            None,
        )
        .await?;
        None
    };
    settings.hook_admission()?.verify(service)?;
    let thread_id = fork
        .as_ref()
        .map_or(record.thread_id.as_str(), CodexRecoveryFork::thread_id);
    // A moved listener offered fresh addresses to a thread whose old
    // configuration still applies. Only the new fork can have accepted them.
    let active = servers.filter(|_| fork.is_some() || !record.needs_hook_fork);
    let result = DriverResumeResult::Resumed {
        runs_settled: false,
        carried_continue: None,
        live_route: live_route(record, thread_id, active),
        binding_id: binding_id.clone(),
        resume_handle: NonEmptyText::new(thread_id.to_owned())
            .expect("a resumed conversation's id is never empty"),
        spawned_version: to_binding_version_carriers(&version),
        runs,
    };
    Ok((result, fork))
}

/// Transfer registrations after every provider check. The caller keeps the
/// original and any prepared fork reserved until the session takes ownership.
pub(super) fn accept_adoption(
    call: CodexCall<'_>,
    servers: Option<&mut CodexDaemonToolServers>,
    fork: Option<&CodexRecoveryFork>,
    unverified: bool,
) -> Result<(), CodexError> {
    let _payer = call.hold()?;
    if let Some(servers) = servers {
        servers.accept(unverified && fork.is_none())?;
    }
    Ok(())
}
