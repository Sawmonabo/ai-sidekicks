//! Questions on non-persistent terminal forks, and terminal turn waits that reopen by
//! transcript id. A wait subscribes to idle notices only while its turn is still running.

use std::path::PathBuf;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde::Deserialize;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::StandaloneTerminalActivity;
use sidekicks_provider::driver::session_messages::{SessionWaitEnd, TerminalSessionQueries};
use sidekicks_provider::run::posture::CURATED_CREDENTIAL_POLICY_REF;

use super::registry_environment;
use crate::inbox::deliver::{ClaudeInboxDeliveryError, request_idle_notice};
use crate::lifecycle::ClaudeDriver;
use crate::live_sessions::{
    ClaudeRegistryHome, config_folders, read_driver_registry_homes, read_live_sessions,
};
use crate::session::conversation_file::find_claude_conversation_file;
use crate::session::conversation_file::peer_replies::read_terminal_turn;
use crate::session::process::CLAUDE_OUTPUT_LINE_MAX_BYTES;
use crate::session::rules::deny_list::read_claude_deny_list;
use crate::spawn::arguments::{
    CLAUDE_NO_MCP_SERVERS, ClaudeConversationStart, conversation_arguments,
};
use crate::spawn::launch::installed_build::resolve_claude_build;
use crate::spawn::one_shot_command::{ClaudeCommandInput, run_claude_one_shot};
use crate::spawn::settings::{
    ClaudePermissionsRequest, ClaudePreApprovals, compose_claude_start_permissions,
};

impl TerminalSessionQueries for ClaudeDriver {
    fn ask_terminal_session(
        &self,
        session_id: String,
        question: String,
    ) -> BoxFuture<'_, Result<Option<FreeFormText<{ usize::MAX }>>, DriverError>> {
        async move {
            let folder = self
                .list_standalone_terminal_sessions()
                .await?
                .into_iter()
                .find(|session| session.id == session_id)
                .and_then(|session| session.folder)
                .ok_or_else(|| internal(ClaudeInboxDeliveryError::Gone))?;
            let (home, _) = find_terminal_file(self, &session_id).await?;
            let sources = &self.sources;
            let (environment, account_home) = registry_environment(sources, &home).await?;
            let settings = sources
                .read_settings_sources(home.config_folder().to_owned(), &folder, None)
                .await?;
            let denies = read_claude_deny_list(&settings.sources())
                .await
                .map_err(internal)?;
            let policy = sources
                .execution_postures
                .resolve_credential_policy(CURATED_CREDENTIAL_POLICY_REF)
                .await
                .map_err(internal)?;
            let rules = compose_claude_start_permissions(
                &ClaudePermissionsRequest {
                    credential_deny_paths: &policy.deny_paths,
                    memory_folders: &[],
                    working_folders: std::slice::from_ref(&folder),
                    session_rules: &[],
                    path_rules: PathRules::NATIVE,
                    background_work: &sources.background_work,
                    added_folders: &[],
                },
                None,
                None,
                ClaudePreApprovals::DenyRulesOnly(&denies),
                None,
            )
            .map_err(internal)?;
            let executable =
                resolve_claude_build(&sources.command_search, &sources.home_folder, environment)
                    .await?;
            let copy = ClaudeConversationStart::Unkept {
                resume_handle: Some(session_id),
            };
            let mut arguments = conversation_arguments(&copy);
            arguments.extend([
                "--print",
                "--output-format",
                "json",
                "--permission-mode",
                "dontAsk",
                "--setting-sources",
                "",
                CLAUDE_NO_MCP_SERVERS,
                "--disable-slash-commands",
            ]);
            let mut bytes = Vec::new();
            let ended = run_claude_one_shot(
                &sources.spawner,
                &executable,
                &arguments,
                account_home,
                &folder,
                Some(&mut |chunk: &[u8]| {
                    let remaining = (CLAUDE_OUTPUT_LINE_MAX_BYTES + 1).saturating_sub(bytes.len());
                    bytes.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                }),
                ClaudeCommandInput::Question {
                    text: &question,
                    permissions: rules.permissions.expect("a copy always has deny rules"),
                },
            )
            .await
            .map_err(internal)?;
            #[derive(Deserialize)]
            struct Answer {
                result: Option<String>,
                is_error: bool,
            }
            let reply: Answer = serde_json::from_slice(&bytes).map_err(internal)?;
            if reply.is_error || !ended.is_success() {
                return Err(internal(std::io::Error::other(scrub_credentials(
                    reply
                        .result
                        .as_deref()
                        .unwrap_or("Claude Code could not answer."),
                ))));
            }
            Ok(reply
                .result
                .and_then(|answer| FreeFormText::new(answer).ok()))
        }
        .boxed()
    }

    fn wait_for_terminal_turn(
        &self,
        session_id: String,
        turn_record: Option<String>,
    ) -> BoxFuture<'_, Result<Option<SessionWaitEnd>, DriverError>> {
        async move {
            let (home, file) = find_terminal_file(self, &session_id).await?;
            let (end, advanced) = read_terminal_turn(&file, turn_record.as_deref())
                .await
                .map_err(internal)?;
            if advanced {
                return Ok(Some(end));
            }
            let state = self
                .list_standalone_terminal_sessions()
                .await?
                .into_iter()
                .find(|session| session.id == session_id)
                .map(|session| session.activity);
            match state {
                Some(StandaloneTerminalActivity::WaitingOnPerson { waiting_for }) => {
                    return Ok(Some(SessionWaitEnd::NeedsPerson {
                        what: waiting_for.unwrap_or_default(),
                    }));
                }
                Some(StandaloneTerminalActivity::Idle) | None => return Ok(Some(end)),
                Some(
                    StandaloneTerminalActivity::Working
                    | StandaloneTerminalActivity::Reported { .. },
                ) => {}
            }
            let inboxes = &self.parts()?.establishment.task_services.inboxes;
            let daemon_inbox = inboxes.bind_daemon_inbox().await.map_err(internal)?;
            let socket = read_live_sessions(&config_folders(&[home]))
                .await
                .into_iter()
                .find(|session| session.session_id.as_deref() == Some(session_id.as_str()))
                .and_then(|session| session.socket)
                .ok_or_else(|| internal(ClaudeInboxDeliveryError::Gone))?;
            let notice = mint_uuid_v7().to_string();
            let (_guard, idle) = inboxes.peer_replies().listen_for_idle(notice.clone());
            request_idle_notice(
                &socket,
                daemon_inbox.as_str(),
                &notice,
                PermissionLevel::Ask,
            )
            .await
            .map_err(internal)?;
            if idle.await.is_err() {
                return Ok(None);
            }
            let (end, _) = read_terminal_turn(&file, turn_record.as_deref())
                .await
                .map_err(internal)?;
            Ok(Some(end))
        }
        .boxed()
    }
}

async fn find_terminal_file(
    driver: &ClaudeDriver,
    session_id: &str,
) -> Result<(ClaudeRegistryHome, PathBuf), DriverError> {
    for home in read_driver_registry_homes(&driver.sources).await? {
        if let Some(file) = find_claude_conversation_file(home.config_folder(), session_id)
            .await
            .map_err(internal)?
        {
            return Ok((home, file));
        }
    }
    Err(internal(ClaudeInboxDeliveryError::Gone))
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> DriverError {
    DriverError::Internal(Box::new(error))
}
