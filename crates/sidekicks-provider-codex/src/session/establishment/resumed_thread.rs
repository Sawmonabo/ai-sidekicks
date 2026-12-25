//! A conversation's resume on its service: the `thread/resume` request, what its reply and the
//! paged turn history read back, and the resume's result once the steps that can fail are done.

use serde_json::value::RawValue;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::output_speed::ProviderOutputSpeedState;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ResumedRunAnswer};
use sidekicks_provider::spawned_version::to_binding_version_carriers;

use super::mcp_read::{CodexServerRead, compose_codex_call_table, send_with_stale_name_resend};
use crate::app_server_protocol::{THREAD_RESUME_METHOD, ThreadResumeParams, TurnItemsView};
use crate::mcp::session_table::CodexLoadedServers;
use crate::output_speed::read_codex_declared_tier;
use crate::permission_level::{CodexProfileFolders, compose_codex_level_settings};
use crate::service::registry::CodexServiceRegistry;
use crate::service::supervisor::CodexService;
use crate::session::controls::update_codex_session_mode;
use crate::session::errors::CodexError;
use crate::session::fork::CodexRecoveryFork;
use crate::session::history::{
    CodexListedTurn, compose_codex_newest_turn_page, read_codex_resumed_newest_turn,
    read_codex_turns,
};
use crate::session::level_fallback::CodexProfileFallback;
use crate::session::state::CodexSessionRecord;
use crate::thread::settings::memories::compose_codex_memory_config;
use crate::thread::settings::tool_servers::CodexDaemonToolServers;
use crate::thread::settings::{
    CodexThreadSettings, MCP_SERVERS_KEY, choose_codex_mode_effort,
    compose_codex_bare_thread_resume_params, compose_codex_level_config, set_codex_project_config,
};
use crate::thread::view::{
    CodexThreadPaths, CodexThreadStatus, read_thread, read_thread_paths,
    read_thread_reasoning_effort,
};
use crate::transport::connection::CodexAppServerConnection;

/// What a resume reads back: the conversation's turns, the newest of them, whether the session
/// held the conversation on the service before it, where the conversation stands, its declared
/// tier, its effort, the profile Codex runs it under in place of the one its level asked for, and
/// the instruction files and folder the reply names.
pub(super) struct CodexResumedThread {
    /// The conversation’s own setting survives a change of account defaults.
    pub(super) daybreak_enabled: bool,
    /// The conversation's turns, oldest first, each with its items not loaded.
    pub(super) listed_turns: Vec<CodexListedTurn>,
    /// The newest turn the resume's reply named, the live one where a turn runs.
    pub(super) newest_turn_id: Option<String>,
    /// Whether the session held the conversation on the service before the resume.
    pub(super) was_held: bool,
    /// Which hook route the accepted resume left available to helpers.
    pub(super) has_daemon_hook_rows: bool,
    /// Where the conversation stands, as the reply reads it.
    pub(super) status: Option<CodexThreadStatus>,
    /// The tier the reply declares.
    pub(super) declared_output_speed: Option<ProviderOutputSpeedState>,
    /// The effort the reply names.
    pub(super) reasoning_effort: Option<String>,
    /// The instruction files and folder the reply names.
    pub(super) thread_paths: CodexThreadPaths,
    /// The profile Codex fell back to, `None` where it runs the one the level asked for.
    pub(super) profile_fallback: Option<CodexProfileFallback>,
}

/// Resumes an existing conversation without changing its model, role or instructions.
/// A reconnect that only observes old commands passes read-only with every server disabled.
pub(crate) async fn compose_reopen_params(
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

impl CodexSessionRecord {
    /// Reopens a helper or a conversation needed for an approval or a turn lookup. A helper's
    /// pending asks can follow the reply immediately, so its registration precedes the request.
    /// A failed reopen releases only the registration this call made.
    pub(crate) async fn reopen_thread(
        &self,
        services: &CodexServiceRegistry,
        connection: &CodexAppServerConnection,
        thread_id: &str,
        items_view: TurnItemsView,
        register_helper: bool,
    ) -> Result<Box<RawValue>, CodexError> {
        let settings = self.fresh_thread_settings(services).await?;
        let servers = self.daemon_tool_servers.as_ref();
        let service = &*self.service;
        let page = compose_codex_newest_turn_page(items_view);
        let settings = &settings;
        let registers = register_helper
            && !service
                .threads_of(&self.session_id)
                .iter()
                .any(|held| held == thread_id);
        if registers {
            service.register_thread(thread_id.to_owned(), self.session_id);
        }
        let resumed = send_with_stale_name_resend(
            connection,
            &settings.working_directory,
            CodexServerRead::Session,
            |mut loaded| {
                let page = page.clone();
                async move {
                    let (table, hooks) = compose_codex_call_table(
                        services,
                        service,
                        settings,
                        &self.provider_account_id,
                        servers,
                        &mut loaded,
                        true,
                    )
                    .await?;
                    if thread_id != self.thread_id {
                        hooks.check_helper_scope()?;
                    }
                    let mut params = compose_reopen_params(
                        thread_id,
                        &settings.profile_folders,
                        settings.level,
                        settings.auto_memory,
                        &loaded,
                        table,
                    )
                    .await;
                    params.initial_turns_page = Some(page);
                    if thread_id == self.thread_id {
                        settings.apply_lead_access(params.config.get_or_insert_with(Map::new));
                    }
                    hooks.apply(&mut params.config);
                    let reply = request_thread_resume(connection, thread_id, &params).await?;
                    if let Err(error) = hooks.confirm(connection, thread_id, &reply).await {
                        if registers {
                            crate::session::slots::unsubscribe_codex_thread(connection, thread_id)
                                .await;
                        }
                        return Err(error);
                    }
                    Ok(reply)
                }
            },
        )
        .await;
        if resumed.is_err() && registers {
            service.release_thread(thread_id);
        }
        resumed
    }
}

/// `thread/resume` of `thread_id` with `params`, and the reply. Fails as the request does, and
/// when the reply names another conversation: Codex started a replacement.
pub(crate) async fn request_thread_resume(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    params: &ThreadResumeParams,
) -> Result<Box<RawValue>, CodexError> {
    let reply = connection.request(THREAD_RESUME_METHOD, params).await?;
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
    record: &CodexSessionRecord,
    connection: &CodexAppServerConnection,
    accepted: super::ResumeReply,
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
        daybreak_enabled: thread.daybreak_enabled,
        listed_turns,
        newest_turn_id,
        was_held,
        has_daemon_hook_rows: accepted.hooks.has_daemon,
        status: thread.status,
        declared_output_speed: read_codex_declared_tier(record.session_id, reply),
        reasoning_effort: read_thread_reasoning_effort(reply),
        thread_paths: read_thread_paths(reply),
        profile_fallback: accepted.fallback,
    })
}

/// The resume's settings for a continuation that may need a fork before its turn can start.
pub(super) struct ContinuationSettings<'a> {
    /// Settings prepared for this resume.
    pub(super) settings: &'a CodexThreadSettings,
    /// The services used to compose the fork's tool table.
    pub(super) services: &'a CodexServiceRegistry,
    /// The daemon servers already open for the binding being resumed.
    pub(super) tool_servers: Option<&'a CodexDaemonToolServers>,
}

/// Confirms the session's mode before binding it. If an idle thread ignored fresh settings, a
/// recovery turn starts on a checked fork whose handle goes into the relaunch write.
pub(super) async fn prepare_adoption(
    record: &CodexSessionRecord,
    service: &CodexService,
    resumed: &CodexResumedThread,
    binding_id: &RuntimeBindingId,
    runs: Vec<ResumedRunAnswer>,
    continuation: Option<ContinuationSettings<'_>>,
) -> Result<(DriverResumeResult, Option<CodexRecoveryFork>), CodexError> {
    let Some(version) = service.version_reading() else {
        return Err(CodexError::Transport {
            detail: "The Codex service reported no version for the resumed session's binding."
                .to_owned(),
            cause: None,
        });
    };
    let connection = service.connection()?;
    let fork = if let Some(continuation) = continuation
        && resumed.status == Some(CodexThreadStatus::Idle)
        && (record.is_config_fork_owed || resumed.profile_fallback.is_some())
    {
        Some(
            CodexRecoveryFork::prepare(
                record,
                continuation.settings,
                continuation.services,
                continuation.tool_servers,
                service,
                &connection,
            )
            .await?,
        )
    } else {
        update_codex_session_mode(
            &connection,
            &record.thread_id,
            record.session_mode,
            &record.thread_settings.model,
            choose_codex_mode_effort(
                record.thread_settings.effort.as_ref(),
                resumed.reasoning_effort.as_deref(),
            ),
        )
        .await?;
        None
    };
    let thread_id = fork
        .as_ref()
        .map_or(record.thread_id.as_str(), CodexRecoveryFork::thread_id);
    let result = DriverResumeResult::Resumed {
        binding_id: binding_id.clone(),
        resume_handle: NonEmptyText::new(thread_id.to_owned())
            .expect("a resumed conversation's id is never empty"),
        spawned_version: to_binding_version_carriers(&version),
        runs,
    };
    Ok((result, fork))
}
