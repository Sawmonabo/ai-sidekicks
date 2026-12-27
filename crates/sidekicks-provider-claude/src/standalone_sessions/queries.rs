//! Questions on non-persistent terminal forks, and terminal turn waits that reopen by
//! transcript id. A wait subscribes to idle notices only while its turn is still running.

use std::path::PathBuf;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    StandaloneTerminalActivity, StandaloneTerminalSession,
};
use sidekicks_provider::driver::session_messages::{
    SessionWaitEnd, TerminalSessionQueries, TerminalTurn, conversation_reference,
};
use sidekicks_provider::outbound_text::{OutboundText, OutboundTextOrigin};
use sidekicks_provider::run::posture::CURATED_CREDENTIAL_POLICY_REF;
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use tokio_util::sync::CancellationToken;

use super::registry_environment;
use crate::inbox::deliver::{ClaudeInboxDeliveryError, request_idle_notice};
use crate::lifecycle::ClaudeDriver;
use crate::live_sessions::{ClaudeRegistryHome, read_driver_registry_homes, terminal_session};
use crate::session::conversation_file::find_claude_conversation_file;
use crate::session::conversation_file::peer_replies::read_terminal_turn;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::rules::deny_list::read_claude_deny_list;
use crate::spawn::launch::ClaudeLaunchError;
use crate::spawn::launch::installed_build::resolve_claude_build;
use crate::spawn::launch::questions::{QuestionSource, run_question};
use crate::spawn::settings::{
    ClaudePermissionsRequest, ClaudePreApprovals, compose_claude_start_permissions,
};

impl TerminalSessionQueries for ClaudeDriver {
    fn conversation_home(&self, binding: &RuntimeBinding) -> Option<PathBuf> {
        match read_claude_conversation_home(&binding.runtime_metadata).ok()? {
            Some(home) => Some(home),
            None => self
                .sources
                .bound_home(&binding.spawn_config.provider_account_id, None)
                .ok(),
        }
    }

    fn ask_terminal_session(
        &self,
        session_id: String,
        question: String,
    ) -> BoxFuture<'_, Result<Option<FreeFormText<{ usize::MAX }>>, DriverError>> {
        async move {
            let listed = self
                .terminal_entry(&session_id)
                .await?
                .ok_or_else(|| internal(ClaudeInboxDeliveryError::Gone))?;
            let folder = listed
                .folder
                .ok_or_else(|| internal(ClaudeInboxDeliveryError::Gone))?;
            let (home, _) = find_terminal_file(self, &session_id, &listed.id).await?;
            let sources = &self.sources;
            let (environment, _) = registry_environment(sources, &home).await?;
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
                &[],
                ClaudePreApprovals::DenyRulesOnly(&denies),
                None,
            )
            .map_err(internal)?;
            let executable =
                resolve_claude_build(&sources.command_search, &sources.home_folder, environment)
                    .await?;
            let outcome = run_question(
                &self.launcher,
                &executable,
                QuestionSource::Terminal(&folder),
                Some(listed.id),
                rules,
                &OutboundText {
                    text: question,
                    origin: OutboundTextOrigin::DriverCommand,
                },
                &CancellationToken::new(),
            )
            .await;
            let reply = outcome.reply.map_err(|error| match error {
                ClaudeLaunchError::TurnErrored { text, .. } => {
                    internal(std::io::Error::other(scrub_credentials(&text)))
                }
                error => error.into(),
            })?;
            if reply.refusal.is_some() {
                return Err(internal(std::io::Error::other(
                    "Claude Code could not answer.",
                )));
            }
            Ok(FreeFormText::new(reply.text).ok())
        }
        .boxed()
    }

    fn wait_for_terminal_turn(
        &self,
        session_id: String,
        turn_record: Option<String>,
    ) -> BoxFuture<'_, Result<Option<SessionWaitEnd>, DriverError>> {
        async move {
            let recorded = turn_record
                .as_deref()
                .map(serde_json::from_str::<TerminalTurn>)
                .transpose()
                .map_err(internal)?;
            let listed = self.terminal_entry(&session_id).await?;
            let native = recorded
                .as_ref()
                .map(|turn| turn.conversation.as_str())
                .or_else(|| listed.as_ref().map(|entry| entry.id.as_str()))
                .ok_or_else(|| internal(ClaudeInboxDeliveryError::Gone))?;
            let (home, file) = find_terminal_file(self, &session_id, native).await?;
            let turn_record = recorded.map(|record| record.turn);
            let (end, advanced) = read_terminal_turn(&file, turn_record.as_deref())
                .await
                .map_err(internal)?;
            if advanced {
                return Ok(Some(end));
            }
            match listed.as_ref().map(|entry| &entry.activity) {
                Some(StandaloneTerminalActivity::WaitingOnPerson { waiting_for }) => {
                    return Ok(Some(SessionWaitEnd::NeedsPerson {
                        what: waiting_for.clone().unwrap_or_default(),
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
            let receiver = terminal_session(&[home.config_folder().to_owned()], &session_id)
                .await
                .map_err(internal)?
                .filter(|receiver| {
                    listed.as_ref().and_then(|entry| entry.process_id)
                        == Some(receiver.process.id())
                })
                .ok_or_else(|| internal(ClaudeInboxDeliveryError::Gone))?;
            let notice = mint_uuid_v7().to_string();
            let (_guard, idle) = inboxes.peer_replies().listen_for_idle(notice.clone());
            request_idle_notice(
                &receiver,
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

impl ClaudeDriver {
    async fn terminal_entry(
        &self,
        reference: &str,
    ) -> Result<Option<StandaloneTerminalSession>, DriverError> {
        let mut entries = self
            .list_standalone_terminal_sessions()
            .await?
            .into_iter()
            .filter(|entry| entry.reference.text().as_str() == reference);
        let entry = entries.next();
        if entries.next().is_some() {
            return Err(internal(ClaudeInboxDeliveryError::Gone));
        }
        Ok(entry)
    }
}

async fn find_terminal_file(
    driver: &ClaudeDriver,
    reference: &str,
    session_id: &str,
) -> Result<(ClaudeRegistryHome, PathBuf), DriverError> {
    for home in read_driver_registry_homes(&driver.sources).await? {
        if conversation_reference(
            &crate::DESCRIPTOR.provider_id(),
            None,
            home.config_folder(),
            session_id,
        )
        .text()
        .as_str()
            != reference
        {
            continue;
        }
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
