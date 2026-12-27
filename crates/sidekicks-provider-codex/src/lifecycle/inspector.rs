//! The session inspector's reads of a Codex session, each answered by the service that holds the
//! session's conversation.

use std::sync::Arc;

use sidekicks_contracts::session::inspector::SessionHookListResponse;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_inspector::InspectedSession;

use super::CodexDriver;
use super::views::CodexConversationView;
use crate::DESCRIPTOR;
use crate::service::home::CodexConversationHome;
use crate::service::hook_listing::{
    CodexListedConversation, HookAdmission, HookSources, list_session_hooks_on,
};
use crate::service::supervisor::CodexService;

impl CodexDriver {
    /// The session's Hooks section: every hook, warning and error Codex lists for its loaded
    /// conversation, else for its folder, the daemon's own hooks left out. One `hooks/list`, a
    /// second only when Codex no longer holds the conversation; no conversation is started; the
    /// home's service is started where it is down. Fails as that start or the listing does.
    pub(crate) async fn list_session_hooks(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionHookListResponse, DriverError> {
        let folder = session.working_folder.to_string_lossy().into_owned();
        let live = self.sessions.views.conversation(session.session_id);
        let service = self.inspected_service(session, live.as_ref()).await?;
        let (connection, hook_commands) = service.connection_with_hooks()?;
        // A conversation whose reply named no folder is listed by the session's folder alone.
        let conversation = live.as_ref().and_then(|view| {
            view.cwd.as_deref().map(|cwd| CodexListedConversation {
                thread_id: &view.thread_id,
                cwd,
            })
        });
        let account = live.as_ref().map_or(&session.provider_account_id, |view| {
            &view.provider_account_id
        });
        let admission = (connection.files.is_some() || service.provider_account_id().is_some())
            .then(|| HookAdmission::capture(&service, &connection, account))
            .transpose()?;
        let guards = admission
            .as_ref()
            .map(|login| login.guards())
            .unwrap_or_default();
        let sources = HookSources::selected(&service, &connection).await?;
        let source = list_session_hooks_on(
            &connection,
            conversation,
            &folder,
            hook_commands.as_ref(),
            sources.as_ref(),
            &guards,
        )
        .await?;
        if let Some(login) = admission {
            login.verify(&service)?;
        }
        Ok(SessionHookListResponse::ByFolder {
            session_id: session.session_id,
            provider: DESCRIPTOR.provider_id(),
            folders: vec![source],
            hooks: None,
            errors: None,
            policy: None,
        })
    }

    /// The service holding `session`'s conversation: `live`'s, the session's live view, else the
    /// one on the home [`CodexConversationHome::of_inspected`] picks, started where it is down.
    /// Fails as that start fails.
    pub(crate) async fn inspected_service(
        &self,
        session: &InspectedSession,
        live: Option<&CodexConversationView>,
    ) -> Result<Arc<CodexService>, DriverError> {
        match live {
            Some(view) => Ok(Arc::clone(&view.service)),
            None => {
                let service = self
                    .registry
                    .session_service(
                        session.session_id,
                        &session.provider_account_id,
                        CodexConversationHome::of_inspected(session)?,
                    )
                    .await?;
                service
                    .ensure_started(service.dependencies().startup_timeout)
                    .await?;
                Ok(service)
            }
        }
    }
}
