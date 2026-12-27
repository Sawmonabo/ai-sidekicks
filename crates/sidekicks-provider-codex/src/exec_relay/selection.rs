//! The thread's default for turns Codex can start by itself. A reply to
//! `thread/settings/update` acknowledges the request but does not name the selection.

use std::path::Path;

use super::session_environments::require_relay;
use crate::app_server_protocol::THREAD_SETTINGS_UPDATE_METHOD;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::thread::settings::{
    CodexThreadSettings, CodexThreadSettingsUpdateParams, compose_codex_relay_environments,
};
use crate::thread::view::request_thread_reading;
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

/// Check the route and the exact channel folders that supplied the permission profile.
/// A delayed open must never lend a replacement conversation its session's relay.
pub(crate) fn check_owner(
    service: &CodexService,
    sender: &CodexSessionInboundSender,
    thread_id: &str,
    settings: &CodexThreadSettings,
) -> Result<(), CodexError> {
    let relay = require_relay(service)?;
    if service.registered_on(sender, thread_id)
        && settings
            .profile_folders
            .command_channel
            .as_ref()
            .is_some_and(|folders| relay.holds_profile(sender.session_id(), folders))
    {
        return Ok(());
    }
    Err(CodexError::Transport {
        detail: "The Codex conversation or its command folder changed.".to_owned(),
        cause: None,
    })
}

/// A start selects its environment inline. A resumed thread and an ordinary fork
/// carry no selection, so install one before exposing either for work.
pub(crate) async fn select_environment(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    sender: &CodexSessionInboundSender,
    thread_id: &str,
    settings: &CodexThreadSettings,
    environment_id: &str,
) -> Result<(), CodexError> {
    check_owner(service, sender, thread_id, settings)?;
    connection
        .request(
            THREAD_SETTINGS_UPDATE_METHOD,
            &CodexThreadSettingsUpdateParams {
                thread_id: thread_id.to_owned(),
                environments: Some(compose_codex_relay_environments(
                    environment_id,
                    &settings.working_directory,
                )),
                collaboration_mode: None,
                model: None,
                permissions: None,
                approval_policy: None,
                approvals_reviewer: None,
                service_tier: None,
            },
        )
        .await?;
    confirm_environment(
        connection,
        thread_id,
        environment_id,
        &settings.working_directory,
    )
    .await?;
    check_owner(service, sender, thread_id, settings)
}

/// A single live environment is the thread's default. The provider expands an omitted
/// list of environment roots to the selected folder alone, in the executor's spelling.
pub(crate) async fn confirm_environment(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    environment_id: &str,
    folder: &Path,
) -> Result<(), CodexError> {
    let thread = request_thread_reading(connection, thread_id, CODEX_REQUEST_TIMEOUT).await?;
    if let Some(thread) = thread
        && thread.id.as_deref() == Some(thread_id)
        && let Some([environment]) = thread.environments.as_deref()
        && environment.environment_id == environment_id
        && folder.to_str() == Some(environment.cwd.as_str())
        && environment.runtime_workspace_roots.as_slice() == std::slice::from_ref(&environment.cwd)
    {
        return Ok(());
    }
    Err(CodexError::Transport {
        detail: "Codex did not confirm the command environment for this checkout.".to_owned(),
        cause: None,
    })
}
