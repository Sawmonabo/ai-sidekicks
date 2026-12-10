//! The session inspector's reads of a Codex session, each answered by the service that holds the
//! session's conversation.

use std::sync::Arc;

use sidekicks_contracts::session::inspector::SessionHookListResponse;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_inspector::InspectedSession;

use super::CodexDriver;
use crate::DESCRIPTOR;
use crate::service::home::CodexConversationHome;
use crate::service::hook_listing::{CodexListedConversation, list_session_hooks_on};

impl CodexDriver {
    /// The session's Hooks section: every hook, warning and error Codex lists for its loaded
    /// conversation, else for its folder, the daemon's own hooks left out. One `hooks/list`, a
    /// second only when Codex no longer holds the conversation; no conversation is started; the
    /// home's service is started where it is down. Fails as that start or the listing does.
    #[expect(dead_code, reason = "the driver interface's hooks read calls it")]
    pub(crate) async fn list_session_hooks(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionHookListResponse, DriverError> {
        let folder = session.working_folder.to_string_lossy().into_owned();
        let live = self.views.conversation(session.session_id);
        let service = match &live {
            Some(view) => Arc::clone(&view.service),
            None => {
                // The home the session's own row names, else the one its account pin picks.
                let home = session.runtime_metadata.as_ref().map_or(
                    CodexConversationHome::for_pin(session.account_pin),
                    CodexConversationHome::read,
                );
                self.registry
                    .service_for_conversation(&session.provider_account_id, home)
                    .await?
            }
        };
        let hook_commands = service.hook_commands();
        // The folder sent at the conversation's start, standing in for the one Codex reports.
        let live_cwd = live
            .as_ref()
            .map(|view| view.working_directory.to_string_lossy().into_owned());
        let conversation =
            live.as_ref()
                .zip(live_cwd.as_deref())
                .map(|(view, cwd)| CodexListedConversation {
                    thread_id: &view.thread_id,
                    cwd,
                });
        let source = list_session_hooks_on(
            &*service.connection()?,
            conversation,
            &folder,
            hook_commands.as_ref(),
        )
        .await?;
        Ok(SessionHookListResponse::ByFolder {
            session_id: session.session_id,
            provider: DESCRIPTOR.provider_id(),
            folders: vec![source],
            hooks: None,
            errors: None,
            policy: None,
        })
    }
}
