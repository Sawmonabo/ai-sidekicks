//! Questions run on an ephemeral fork. Waits can resume against the recorded turn even
//! when the terminal has since moved to another one.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::terminal::TurnPosition;
use sidekicks_provider::driver::session_messages::{
    SessionMessageReceipt, SessionWaitEnd, TerminalSessionQueries, TerminalTurn,
};
use sidekicks_provider::run::posture::CURATED_CREDENTIAL_POLICY_REF;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;

use tokio_util::sync::CancellationToken;

use super::exchanges::{terminal_turn_params, withdrawn};
use super::{
    CodexTerminalExchangeError, CodexTerminalTurnEnd, TurnEndReread, await_turn_end_again,
    require_terminal_session,
};
use crate::app_server_protocol::{
    AskForApproval, THREAD_FORK_METHOD, TURN_START_METHOD, ThreadForkParams,
};
use crate::attachments::compose_codex_text_input;
use crate::lifecycle::CodexDriver;
use crate::lifecycle::naming::lockdown::compose_lockdown_overrides;
use crate::permission_level::terminal_copy_permissions;
use crate::service::command_line::compose_own_thread_unload;
use crate::service::home::CodexConversationHome;
use crate::service::registry::switching_home;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::routing::read_codex_frame_thread_id;
use crate::session::detached_conversation::{
    CodexDetachedFrames, CodexDetachedReceiver, stop_detached_turn,
};
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::{CodexServerRead, send_with_stale_name_resend};
use crate::session::establishment::settings::read_terminal_denies;
use crate::session::history::read_codex_newest_turn;
use crate::session::side_questions::copy_turn::{
    CopyFrameReading, CopyTurn, CopyTurnFailure, CopyTurnMeter,
};
use crate::session::side_questions::read_copy_thread_id;
use crate::thread::settings::{MCP_SERVERS_KEY, set_codex_project_config};
use crate::thread::view::{assert_active_permission_profile, read_turn_id, request_thread_reading};
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

impl TerminalSessionQueries for CodexDriver {
    fn conversation_home(&self, binding: &RuntimeBinding) -> Option<PathBuf> {
        let root = self.registry.data_folder();
        Some(
            match CodexConversationHome::checked(&binding.runtime_metadata).ok()? {
                CodexConversationHome::Account => {
                    home_path(root, &binding.spawn_config.provider_account_id)
                }
                CodexConversationHome::Switching => switching_home(root),
            },
        )
    }

    fn ask_terminal_session(
        &self,
        session_id: String,
        question: String,
    ) -> BoxFuture<'_, Result<Option<FreeFormText<{ usize::MAX }>>, DriverError>> {
        async move {
            let (service, session_id) = terminal_service(self, &session_id, None).await?;
            let (primary, admission) = service.terminal_dispatch()?;
            require_terminal_session(&service, &session_id)
                .await
                .map_err(|error| match error {
                    CodexTerminalExchangeError::Codex(error) => DriverError::from(error),
                    other => DriverError::Internal(Box::new(other)),
                })?;
            let disconnected = primary.disconnected();
            let (events, frames) = CodexDetachedFrames::new();
            let connection = service.open_detached_connection(events).await?;
            let claim = service.begin_thread_claim();
            let thread_id =
                fork_terminal(self, &service, &connection, &session_id, &admission).await?;
            claim.mark_own(thread_id.clone());
            let stop = CancellationToken::new();
            let _cancel = stop.clone().drop_guard();
            let lease = tokio::select! {
                biased;
                () = admission.cancelled() => return Err(withdrawn().into()),
                lease = service.dependencies().switching.lease_copy_turn(&service) => lease?,
            };
            if !Arc::ptr_eq(&primary, &service.connection()?) || primary.is_closed() {
                return Err(DriverError::from(CodexError::Transport {
                    detail: "The Codex terminal service disconnected.".to_owned(),
                    cause: None,
                }));
            }
            self.parts()?
                .tasks
                .spawn(async move {
                    let _lease = lease;
                    ask_copy(
                        connection,
                        frames,
                        thread_id,
                        question,
                        stop,
                        disconnected,
                        admission,
                    )
                    .await
                })
                .await
                .map_err(|error| DriverError::Internal(Box::new(error)))?
                .map_err(DriverError::from)
        }
        .boxed()
    }

    fn terminal_message_receipt(
        &self,
        reference: SessionId,
        message: QueueItemId,
        prompt: bool,
        recorded: Option<TerminalTurn>,
    ) -> BoxFuture<'_, Result<SessionMessageReceipt, DriverError>> {
        async move {
            if recorded
                .as_ref()
                .is_some_and(|turn| !turn.belongs_to(reference, &crate::DESCRIPTOR.provider_id()))
            {
                return Ok(SessionMessageReceipt::Unconfirmed);
            }
            let selected = self
                .registry
                .terminal_service_for_thread(
                    reference.text().as_str(),
                    recorded.as_ref().map(|turn| turn.conversation.as_str()),
                )
                .await?;
            let registry = Arc::clone(&self.registry);
            let readings = Arc::clone(&self.ports.session_message_readings);
            let receipt = move |service, thread, observed| super::receipts::TerminalReceipt {
                registry,
                service,
                thread,
                message: message.to_string(),
                prompt,
                known: None,
                observed,
                readings,
            };
            if let Some((service, thread)) = selected {
                return Ok(receipt(service, thread, recorded.map(|turn| turn.turn))
                    .read()
                    .await);
            }
            if let Some(turn) = recorded {
                // A missing service cannot block recovery of the remaining sends.
                let registry = Arc::clone(&self.registry);
                self.parts()?.tasks.spawn(async move {
                    if let Some(service) = registry
                        .await_terminal_owner(reference, &turn.conversation)
                        .await
                    {
                        let pending = receipt(service, turn.conversation, Some(turn.turn));
                        let first = pending.read().await;
                        pending.publish(first, None, &pending.service.dependencies().tasks);
                    }
                });
            }
            Ok(SessionMessageReceipt::Unconfirmed)
        }
        .boxed()
    }

    fn terminal_wait_turn(
        &self,
        reference: SessionId,
        position: TurnPosition,
    ) -> BoxFuture<'_, Result<Option<TerminalTurn>, DriverError>> {
        async move {
            let (service, thread) = terminal_service(self, &reference.to_string(), None).await?;
            let connection = service.connection()?;
            let selected = if matches!(position, TurnPosition::Latest(1)) {
                read_codex_newest_turn(&connection, &thread).await?
            } else {
                crate::session::history::find_listed_turn(&connection, &thread, |id, ordinal| {
                    position.matches(id, ordinal)
                })
                .await?
            };
            Ok(selected.map(|selected| TerminalTurn {
                reference,
                provider: crate::DESCRIPTOR.provider_id(),
                conversation: thread,
                turn: selected.id,
            }))
        }
        .boxed()
    }

    fn wait_for_terminal_turn(
        &self,
        reference: SessionId,
        turn: TerminalTurn,
    ) -> BoxFuture<'_, Result<Option<SessionWaitEnd>, DriverError>> {
        async move {
            if !turn.belongs_to(reference, &crate::DESCRIPTOR.provider_id()) {
                return Err(gone(&reference.to_string()));
            }
            let (service, session_id) =
                terminal_service(self, &reference.to_string(), Some(&turn.conversation)).await?;
            Ok(
                match await_turn_end_again(&self.registry, service, &session_id, &turn.turn).await {
                    TurnEndReread::Ended(CodexTerminalTurnEnd::Answered { reply }) => {
                        Some(SessionWaitEnd::Finished {
                            answer: reply.unwrap_or_default(),
                        })
                    }
                    TurnEndReread::Ended(CodexTerminalTurnEnd::Failed { notice }) => {
                        Some(SessionWaitEnd::Failed { notice })
                    }
                    TurnEndReread::DownForGood => Some(SessionWaitEnd::Failed {
                        notice: CodexTerminalExchangeError::GivenUp {
                            thread_id: session_id,
                        }
                        .to_string(),
                    }),
                    TurnEndReread::ShutDown => None,
                },
            )
        }
        .boxed()
    }
}

// Keep the connection until an in-flight start yields the id needed to interrupt the copy.
async fn ask_copy(
    connection: CodexAppServerConnection,
    mut frames: CodexDetachedReceiver,
    thread_id: String,
    question: String,
    stop: CancellationToken,
    disconnected: CancellationToken,
    admission: CancellationToken,
) -> Result<Option<FreeFormText<{ usize::MAX }>>, CodexError> {
    if stop.is_cancelled() {
        return Ok(None);
    }
    let start = terminal_turn_params(&thread_id, compose_codex_text_input(question), None);
    let overflow = frames.overflow();
    let started = async {
        let reply = connection
            .request_guarded_start(TURN_START_METHOD, &start, &[&stop, &admission, &overflow])
            .await?;
        read_turn_id(&reply, TURN_START_METHOD)
    };
    // Retirement withdraws starts only. A queued copy still needs its answer.
    let stopped = async {
        tokio::select! {
            () = stop.cancelled() => {}
            () = disconnected.cancelled() => {}
        }
    };
    tokio::pin!(stopped);
    let Some(turn_id) = frames
        .await_start(&connection, &thread_id, started, &mut stopped)
        .await?
    else {
        return Ok(None);
    };
    let mut meter = CopyTurnMeter::new(thread_id.clone(), None, None);
    let mut reply = None;
    while let Some((method, params)) = tokio::select! {
        frame = frames.recv() => frame,
        () = &mut stopped => {
            stop_detached_turn(&connection, &thread_id, async { Ok(turn_id) }).await;
            return Ok(None);
        }
    } {
        if read_codex_frame_thread_id(&method, &params).as_deref() != Some(thread_id.as_str()) {
            continue;
        }
        match meter.read_frame(&method, &params) {
            CopyFrameReading::Reply(text) => reply = FreeFormText::new(text).ok(),
            CopyFrameReading::Ended(turn) => {
                if CopyTurn::is_completed(turn.as_ref()) {
                    return Ok(reply);
                }
                let failure =
                    CopyTurnFailure::of(turn.as_ref().and_then(|turn| turn.error.as_ref()));
                return Err(CodexError::Transport {
                    detail: failure.to_string(),
                    cause: Some(Box::new(failure)),
                });
            }
            CopyFrameReading::Usage(_) | CopyFrameReading::Other => {}
        }
    }
    if let Err(error) = frames.check() {
        stop_detached_turn(&connection, &thread_id, async { Ok(turn_id) }).await;
        return Err(error);
    }
    Err(CodexError::Transport {
        detail: "Codex disconnected before answering the question.".to_owned(),
        cause: None,
    })
}

async fn terminal_service(
    driver: &CodexDriver,
    thread_id: &str,
    recorded: Option<&str>,
) -> Result<(Arc<CodexService>, String), DriverError> {
    driver
        .registry
        .terminal_service_for_thread(thread_id, recorded)
        .await?
        .ok_or_else(|| gone(thread_id))
}

fn gone(id: &str) -> DriverError {
    DriverError::Internal(Box::new(CodexTerminalExchangeError::GivenUp {
        thread_id: id.to_owned(),
    }))
}

async fn fork_terminal(
    driver: &CodexDriver,
    service: &Arc<CodexService>,
    connection: &CodexAppServerConnection,
    thread_id: &str,
    admission: &CancellationToken,
) -> Result<String, CodexError> {
    let thread = request_thread_reading(connection, thread_id, CODEX_REQUEST_TIMEOUT)
        .await?
        .filter(|thread| thread.is_typed_in_terminal && thread.folder.is_some())
        .ok_or_else(|| CodexError::Transport {
            detail: "Codex did not name the terminal session’s folder.".to_owned(),
            cause: None,
        })?;
    let worktree = Path::new(thread.folder.as_deref().expect("the folder was read"));
    let policy = driver
        .execution_postures
        .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
        .await
        .map_err(|error| CodexError::Transport {
            detail: "Could not resolve the credential denies.".to_owned(),
            cause: Some(Box::new(error)),
        })?;
    let denies = policy
        .deny_paths
        .into_iter()
        .map(|entry| entry.path)
        .collect::<Vec<_>>();
    let personal_denies = read_terminal_denies(Arc::clone(service), worktree).await?;
    let permissions = terminal_copy_permissions(&denies, &personal_denies)?;
    let profile_id = &permissions.default_permissions;
    let profiles = &permissions.permissions;
    let model = &thread.model;
    let excluded = policy.deny_env_vars;
    let reply = send_with_stale_name_resend(
        connection,
        worktree,
        CodexServerRead::UntrustedCopy {
            has_override: false,
        },
        move |loaded| async move {
            let mut overrides = compose_lockdown_overrides(&[]);
            overrides.retain(|(key, _)| {
                key != crate::thread::settings::SHELL_TOOL_FEATURE_KEY
                    && key != "features.unified_exec"
            });
            overrides.push(compose_own_thread_unload());
            overrides.push(("permissions".to_owned(), json!(profiles)));
            overrides.push((
                crate::config_read::permission_profiles::DEFAULT_PERMISSIONS_KEY.to_owned(),
                json!(profile_id),
            ));
            overrides.push((
                "shell_environment_policy.exclude".to_owned(),
                json!(excluded),
            ));
            let mut config = Some(overrides.into_iter().collect());
            set_codex_project_config(
                &mut config,
                worktree,
                false,
                &loaded,
                PermissionLevel::Readonly,
            )
            .await;
            config.get_or_insert_default().insert(
                MCP_SERVERS_KEY.to_owned(),
                Value::Object(loaded.disabled_servers()),
            );
            let fork = ThreadForkParams {
                thread_id: thread_id.to_owned(),
                cwd: Some(worktree.to_string_lossy().into_owned()),
                approval_policy: Some(AskForApproval::Never),
                permissions: Some(profile_id.clone()),
                config,
                ephemeral: Some(true),
                exclude_turns: Some(true),
                attach_to_source: None,
                before_turn_id: None,
                defer_goal_continuation: None,
                experimental_disable_prediction_mcp: None,
                experimental_prediction_mode: None,
                last_turn_id: None,
                model_provider: None,
                path: None,
                runtime_workspace_roots: None,
                sandbox: None,
                service_tier: None,
                thread_source: None,
                use_search_mcp: None,
                base_instructions: None,
                developer_instructions: None,
                approvals_reviewer: None,
                model: model.clone(),
            };
            connection
                .request_guarded_start(THREAD_FORK_METHOD, &fork, &[admission])
                .await
        },
    )
    .await?;
    assert_active_permission_profile(&reply, profile_id, THREAD_FORK_METHOD)?;
    read_copy_thread_id(service, thread_id, &reply)
}
