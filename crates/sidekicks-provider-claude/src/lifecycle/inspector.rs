//! The Claude Code driver's reads of a session's Memory and Hooks sections, answered from the
//! session's live process and what its processes showed, never starting one.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::inspector::{
    SessionHookListResponse, SessionMemoryEntry, SessionMemoryEntryKind, SessionMemoryHomeScope,
    SessionMemoryReadResponse,
};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_inspector::InspectedSession;

use super::{ClaudeDriver, internal};
use crate::DESCRIPTOR;
use crate::session::establishment::spawn_sources::claude_account_config_folder;
use crate::session::inspector_reads::ClaudeKeptHookListing;
use crate::session::memory::read_claude_auto_memory;

impl ClaudeDriver {
    /// The session's Memory section: the memory files its last context read named and the store
    /// folders its last process declared, in its account's own config folder, with its `Auto
    /// memory` switch as Claude Code answered it. A live process's context is read again first,
    /// joining a read under way. Fails as the account's folders or the config folder's path cannot
    /// be read.
    #[expect(dead_code, reason = "the driver interface's memory read calls it")]
    pub(crate) async fn read_session_memory(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionMemoryReadResponse, DriverError> {
        let session_id = session.session_id;
        let parts = self.composed_parts();
        if let Some(parts) = parts
            && let Some(live) = parts.slots().live_session(session_id)
        {
            parts
                .establishment
                .task_services
                .context_readings
                .read_for_opening(&live)
                .await;
        }
        let kept = match parts {
            Some(parts) => {
                parts
                    .establishment
                    .inspector_reads
                    .kept_memory(session_id)
                    .await
            }
            None => None,
        };
        let environment = match self.last_conversation(session_id) {
            Some(conversation) => conversation.spawn_environment,
            None => {
                self.sources
                    .account_environment(&session.provider_account_id)
                    .await?
            }
        };
        let auto_memory = read_claude_auto_memory(kept.as_ref(), session.auto_memory);
        let home = FilesystemPath::new(
            claude_account_config_folder(&environment)
                .to_string_lossy()
                .into_owned(),
        )
        .map_err(internal)?;
        let entries = kept
            .iter()
            .flat_map(|kept| {
                let files = kept
                    .files
                    .iter()
                    .map(|file| (file, SessionMemoryEntryKind::File));
                let stores = kept
                    .stores
                    .iter()
                    .map(|store| (store, SessionMemoryEntryKind::Folder));
                files.chain(stores)
            })
            .map(|(path, kind)| SessionMemoryEntry {
                path: path.clone(),
                kind,
            })
            .collect();
        Ok(SessionMemoryReadResponse {
            session_id,
            home,
            home_scope: SessionMemoryHomeScope::Account,
            auto_memory,
            entries,
            listed_at_next_start: kept.is_none(),
        })
    }

    /// The session's Hooks section: the listing its last process gave after its start, waiting
    /// only while that listing is under way; never a listing of its own. Fails when that process
    /// listed nothing the daemon could read.
    #[expect(dead_code, reason = "the driver interface's hooks read calls it")]
    pub(crate) async fn list_session_hooks(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionHookListResponse, DriverError> {
        let session_id = session.session_id;
        let listing = match self.composed_parts() {
            Some(parts) => {
                parts
                    .establishment
                    .inspector_reads
                    .kept_hook_listing(session_id)
                    .await
            }
            None => ClaudeKeptHookListing::NoProcess,
        };
        match listing {
            ClaudeKeptHookListing::NoProcess => Ok(SessionHookListResponse::ListedAtNextStart {
                session_id,
                provider: DESCRIPTOR.provider_id(),
                folders: None,
                hooks: None,
                errors: None,
                policy: None,
            }),
            ClaudeKeptHookListing::Listed(response) => Ok(response),
            ClaudeKeptHookListing::Unread => Err(DriverError::Internal(
                format!(
                    "the Claude Code process of session {session_id} listed no hooks the daemon \
                     could read"
                )
                .into(),
            )),
        }
    }
}
