//! The provider copy a new session keeps at rest until its first resume.

use serde_json::{Map, Value};
use sidekicks_provider::driver::session_control::{
    ForkSessionParams, ForkedSession, ProviderSessionHandle,
};
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::spawned_version::to_binding_version_carriers;
use std::path::Path;
use tokio::time::Instant;

use super::CodexSessionEstablishment;
use super::mcp_read::CodexCall;
use crate::app_server_protocol::{
    AskForApproval, SandboxMode, THREAD_FORK_METHOD, THREAD_NAME_SET_METHOD, ThreadForkParams,
    ThreadSetNameParams,
};
use crate::config_read::{
    FeatureRequirements, read_codex_config, read_codex_requirements, unreadable_config_reply,
};
use crate::lifecycle::naming::quiet_thread_config_from_read;
use crate::service::home::CodexConversationHome;
use crate::session::errors::CodexError;
use crate::session::history::{CodexSoughtMessage, CodexTurnListing, find_codex_turn};
use crate::session::memory::{CodexMemorySwitchConfig, MemoryPolicy, other_home_restriction};
use crate::session::slots::{CODEX_LET_GO_TIMEOUT, request_unsubscribe};
use crate::thread::settings::apply_thread_effort;
use crate::thread::settings::memories::CODEX_GENERATE_MEMORIES_KEY;
use crate::thread::view::read_thread;

impl CodexSessionEstablishment {
    /// Copies the source through the selected turn. The new session starts its tools and binds
    /// its own permissions on first resume. Fails if the copy cannot be made or unloaded.
    pub(crate) async fn fork_session(
        &self,
        params: ForkSessionParams,
    ) -> Result<ForkedSession, CodexError> {
        let source = params.source;
        let home =
            CodexConversationHome::checked(&source.runtime_metadata).map_err(CodexError::Driver)?;
        let guest = self
            .resolve_spawn_context(source.session_id, &source.provider_account_id)
            .await?
            .guest;
        let service = self
            .start_service(&source.provider_account_id, home, guest.clone())
            .await?;
        let connection = service.connection()?;
        let call = CodexCall::new(&service, &source.provider_account_id, &connection)?;
        let _payer = call.hold()?;
        let version = service
            .version_reading()
            .ok_or_else(|| CodexError::Transport {
                detail: "Codex reported no version for the fork.".to_owned(),
                cause: None,
            })?;
        let turn_id = if let Some(turn) = params.target_turn_id {
            turn.as_str().to_owned()
        } else {
            let sought = CodexSoughtMessage {
                message_id: &params.target_message_id,
                opener_id: None,
                turn_id: None,
            };
            let listing = find_codex_turn(&connection, &source.resume_handle, sought).await?;
            let CodexTurnListing::Listed { turn_id } = listing else {
                return Err(CodexError::Transport {
                    detail: "Codex could not find the selected message.".to_owned(),
                    cause: None,
                });
            };
            turn_id
        };
        let cwd = sidekicks_platforms::wsl::process_path(&params.working_folder);
        let folder = Path::new(&cwd);
        let read =
            read_codex_config::<Map<String, Value>>(&connection, Some(folder), false).await?;
        let mut config = quiet_thread_config_from_read(&read);
        // Codex persists the generation key on creation. Resume cannot undo a forced
        // disabled mode. Keep startup processing, memory use, tools and hooks quiet.
        if params.auto_memory != Some(false) {
            let memory: CodexMemorySwitchConfig =
                serde_json::from_value(Value::Object(read.config))
                    .map_err(|_| unreadable_config_reply())?;
            let requirements = read_codex_requirements::<FeatureRequirements>(&connection)
                .await?
                .unwrap_or_default();
            if !MemoryPolicy::read(&memory, &read.origins, &requirements).blocked()
                && other_home_restriction(
                    &self.dependencies.services,
                    &service,
                    &source.provider_account_id,
                    guest.as_ref(),
                    folder,
                )
                .await?
                .is_none()
            {
                if params.auto_memory == Some(true) {
                    config.insert(CODEX_GENERATE_MEMORIES_KEY.to_owned(), Value::Bool(true));
                } else {
                    config.remove(CODEX_GENERATE_MEMORIES_KEY);
                }
            }
        }
        apply_thread_effort(&mut config, source.effort.as_ref());
        let claim = service.begin_thread_claim();
        call.check()?;
        let reply = connection
            .request(
                THREAD_FORK_METHOD,
                &ThreadForkParams {
                    thread_id: source.resume_handle.clone(),
                    last_turn_id: Some(turn_id),
                    cwd: Some(cwd),
                    model: Some(source.model.as_str().to_owned()),
                    config: Some(config),
                    approval_policy: Some(AskForApproval::Never),
                    sandbox: Some(SandboxMode::ReadOnly),
                    runtime_workspace_roots: Some(Vec::new()),
                    exclude_turns: Some(true),
                    ephemeral: Some(false),
                    attach_to_source: Some(false),
                    before_turn_id: None,
                    approvals_reviewer: None,
                    base_instructions: None,
                    defer_goal_continuation: None,
                    developer_instructions: None,
                    experimental_disable_prediction_mcp: None,
                    experimental_prediction_mode: None,
                    model_provider: None,
                    path: None,
                    permissions: None,
                    service_tier: None,
                    thread_source: None,
                    use_search_mcp: None,
                },
            )
            .await?;
        let thread = read_thread(&reply, THREAD_FORK_METHOD)?;
        if thread.id == source.resume_handle {
            return Err(CodexError::Transport {
                detail: "The Codex fork did not start a new conversation.".to_owned(),
                cause: None,
            });
        }
        let reservation = service.reserve_dormant(&connection, &thread.id, None)?;
        claim.mark_own(thread.id.clone());
        let prepared = async {
            call.check()?;
            if let Some(name) = params.name {
                connection
                    .request(
                        THREAD_NAME_SET_METHOD,
                        &ThreadSetNameParams {
                            name,
                            thread_id: thread.id.clone(),
                        },
                    )
                    .await?;
            }
            request_unsubscribe(&connection, &thread.id).await?;
            if !service
                .await_unloaded(&thread.id, Instant::now() + CODEX_LET_GO_TIMEOUT)
                .await
            {
                return Err(CodexError::Transport {
                    detail: "Codex did not unload the new conversation.".to_owned(),
                    cause: None,
                });
            }
            call.check()
        }
        .await;
        if let Err(error) = prepared {
            if let Err(cleanup) = reservation.delete().await {
                return Err(CodexError::Transport {
                    detail: format!(
                        "{error}. The unused conversation could not be deleted: {cleanup}"
                    ),
                    cause: Some(Box::new(error)),
                });
            }
            return Err(error);
        }
        reservation.keep();
        let mut runtime_metadata = source.runtime_metadata;
        LiveRoutePatch::default().apply(&mut runtime_metadata);
        Ok(ForkedSession::independent(ProviderSessionHandle {
            resolved_model: None,
            provider_session_id: thread.session_id,
            resume_handle: thread.id,
            spawned_version: to_binding_version_carriers(&version),
            runtime_metadata,
        }))
    }
}
