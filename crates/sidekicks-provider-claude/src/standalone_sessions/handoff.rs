//! Resume a saved conversation in the installed interactive client. The existing
//! configuration owns its history even if the paying account has changed.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::resolver::check_sign_in;
use sidekicks_provider::cloud::terminal::{PreparedConversation, ProviderTerminal};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_messages::{
    TerminalHandoff, WriterRead, conversation_reference,
};
use sidekicks_provider::runtime_binding::store::RuntimeBinding;
use sidekicks_provider::wsl::{GuestTarget, account_guest};

use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::session::conversation_file::read_resume_state;
use crate::session::permissions::read_claude_session_rules;
use crate::session::transport::control::ClaudePermissionMode;
use crate::spawn::arguments::{ClaudeConversationStart, conversation_arguments};
use crate::spawn::environment::{ClaudeAccountFolders, ClaudeProcessHome};
use crate::spawn::launch::bring_up::claude_spawn_permission_mode;
use crate::spawn::one_shot_command::compose_claude_subcommand_arguments;
use crate::spawn::settings::{
    ClaudePermissionsRequest, ClaudePreApprovals, compose_claude_start_permissions,
};

impl TerminalHandoff for ClaudeDriver {
    fn prepare<'a>(
        &'a self,
        session_id: SessionId,
        binding: &'a RuntimeBinding,
        folder: PathBuf,
        posture: ExecutionPosture,
        mode: SessionMode,
    ) -> BoxFuture<'a, Result<PreparedConversation, DriverError>> {
        Box::pin(async move {
            let sources = &self.sources;
            // An interactive client handles mode consent itself, but it has no
            // desktop control channel to install the session's protected paths.
            if posture.permission_level() == PermissionLevel::Sandboxed {
                return Err(refused(
                    "Continue here to keep Sandboxed. The terminal can’t apply this session’s protected folders before it resumes.",
                ));
            }
            let permission = claude_spawn_permission_mode(
                (mode == SessionMode::Plan).then_some(ClaudePermissionMode::Plan),
                Some(&posture),
            );
            let missing = || {
                refused(
                    "Claude Code can’t read the saved conversation. Continue here until its history is available.",
                )
            };
            let native = binding
                .resume_handle
                .as_ref()
                .filter(|id| uuid::Uuid::try_parse(id).is_ok())
                .ok_or_else(missing)?;
            let account = &binding.spawn_config.provider_account_id;
            let payer = sources
                .ports
                .provider_account_registry
                .require_port()
                .map_err(internal)?
                .read(account.clone())
                .await
                .map_err(internal)?;
            if payer.provider != DESCRIPTOR.provider_id()
                || check_sign_in(
                    payer.health.as_ref().map(|health| health.state),
                    "Sign in to Claude Code.",
                )
                .is_err()
            {
                return Err(refused(
                    "Sign in to this conversation’s Claude Code account and try again.",
                ));
            }
            let (home, place, owner) = sources
                .saved_home(session_id, binding, WriterRead::Current)
                .await?;
            let mut guest = match &place {
                Some(selected) => Some(
                    account_guest(
                        &sources.spawner,
                        &sources.command_search,
                        &DESCRIPTOR,
                        GuestTarget::Running(&selected.place),
                        Some((account, &sources.ports.provider_account_registry)),
                    )
                    .await?,
                ),
                None => None,
            };
            if let (Some(original), Some(current)) = (&place, &guest)
                && !original.shares_storage(current)
            {
                return Err(missing());
            }
            // A guest account already pins its own configuration. Only another
            // history owner contributes a second retained placement.
            let held = if guest.is_some() && owner.id() == account {
                None
            } else {
                owner.retain(&sources.data_folder, guest.as_mut()).await?
            };
            let mut folders = match &guest {
                Some(guest) => {
                    ClaudeAccountFolders::from(guest.account.as_ref().ok_or_else(missing)?)
                }
                None => ClaudeAccountFolders::from(&sources.account_folders(account).await?),
            };
            folders.config_folder = home.to_str().ok_or_else(missing)?.to_owned();
            let environment = sources.read_environment(
                guest.as_deref(),
                ClaudeProcessHome::Account { folders: &folders },
            )?;
            let state = read_resume_state(&environment, guest.as_deref(), native)
                .await
                .map_err(|error| {
                    // A transcript read can carry private text. Retain only the I/O category.
                    tracing::debug!(kind = ?error.kind(), "Could not read Claude resume state");
                    missing()
                })?;
            if !state.has_turns {
                return Err(missing());
            }
            let rules = read_claude_session_rules(&sources.ports.session_rules, session_id)
                .await
                .map_err(DriverError::Internal)?;
            let policy = sources
                .execution_postures
                .resolve_credential_policy(posture.credential_policy_ref().as_str())
                .await
                .map_err(internal)?;
            let permissions = compose_claude_start_permissions(
                &ClaudePermissionsRequest {
                    credential_deny_paths: guest
                        .as_ref()
                        .map_or(&policy.deny_paths, |guest| &guest.deny_paths),
                    memory_folders: &[],
                    working_folders: std::slice::from_ref(&folder),
                    session_rules: &rules,
                    path_rules: if guest.is_some() {
                        PathRules::Posix
                    } else {
                        PathRules::NATIVE
                    },
                    background_work: &sources.background_work,
                    added_folders: &[],
                },
                Some(&posture),
                None,
                &[],
                ClaudePreApprovals::Kept,
                None,
            )
            .map_err(internal)?;
            let (executable, mut settings) = sources
                .terminal_command(guest.as_ref(), environment)
                .await?;
            settings.disable_all_hooks = false;
            settings.permissions = permissions.permissions;
            let conversation = ClaudeConversationStart::Resume {
                resume_handle: native.clone(),
                is_copy: state.is_copy,
            };
            let mut args = conversation_arguments(&conversation);
            args.extend(["--permission-mode", <&str>::from(permission)]);
            let program = ProviderTerminal::new(
                executable,
                compose_claude_subcommand_arguments(&settings, &args),
                folder,
                Some("Claude Code"),
                held,
            );
            Ok(PreparedConversation {
                reference: conversation_reference(
                    &DESCRIPTOR.provider_id(),
                    program.distribution(),
                    &home,
                    native,
                ),
                processes: Arc::clone(&sources.processes),
                program,
            })
        })
    }
}

fn refused(message: &'static str) -> DriverError {
    DomainError::new(message, RefusalCode::SessionChangeRefused)
        .with_detail(serde_json::json!({"fallbackAction":message}))
        .into()
}
