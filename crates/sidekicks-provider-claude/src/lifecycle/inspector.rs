//! The Claude Code driver's reads of a session's Memory and Hooks sections, answered from the
//! session's live process and what its processes showed, never starting one.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryAppliesAt, SessionAutoMemoryReading, SessionAutoMemoryUpdateResponse,
    SessionHookListResponse, SessionMemoryEntry, SessionMemoryEntryKind, SessionMemoryHomeScope,
    SessionMemoryReadResponse,
};
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_inspector::{
    AppliedAutoMemory, AutoMemoryStore, FinishAutoMemory, InspectedSession, UpdateAutoMemoryParams,
};

use super::{ClaudeDriver, internal};
use crate::DESCRIPTOR;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::inspector_reads::ClaudeKeptHookListing;
use crate::session::memory::read_claude_auto_memory;

impl ClaudeDriver {
    /// The session's Memory section: the memory files its last context read named and the store
    /// folders its last process declared, in its account's own config folder, with its `Auto
    /// memory` switch as Claude Code answered it. A live process's context is read again first,
    /// joining a read under way. Fails as the account's folders or the config folder's path cannot
    /// be read.
    pub(crate) async fn read_session_memory(
        &self,
        session: &InspectedSession,
    ) -> Result<SessionMemoryReadResponse, DriverError> {
        let session_id = session.session_id;
        let recorded = session
            .runtime_metadata
            .as_ref()
            .map(read_claude_conversation_home)
            .transpose()
            .map_err(internal)?
            .flatten();
        let (folder, guest) = if let Some(known) = self.last_conversation(session_id) {
            let folder = known
                .config_folder()
                .ok_or_else(|| internal(std::io::Error::from(std::io::ErrorKind::InvalidData)))?;
            if recorded.is_some_and(|home| home.as_os_str() != folder.as_os_str()) {
                return Err(internal(std::io::Error::from(
                    std::io::ErrorKind::InvalidData,
                )));
            }
            (folder, known.guest)
        } else {
            let guest = self.sources.session_files_guest(session_id).await?;
            let folder = match recorded {
                Some(home) => home,
                None => self
                    .sources
                    .bound_home(&session.provider_account_id, guest.as_deref())?,
            };
            (folder, guest)
        };
        self.sources
            .check_conversation_home(&folder, guest.as_deref())
            .await?;
        let parts = self.composed_parts();
        if let Some(parts) = parts
            && let Some(live) = parts.slots().live_session(session_id)
        {
            let establishment = &parts.establishment;
            tokio::join!(
                establishment
                    .task_services
                    .context_readings
                    .read_for_opening(&live),
                establishment
                    .inspector_reads
                    .retry_unread_memory(&live, &parts.run_start),
            );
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
        let live = parts.and_then(|parts| parts.slots().live_session(session_id));
        let is_live = live.is_some();
        let auto_memory = read_claude_auto_memory(kept.as_ref(), session.auto_memory, is_live);
        let home = FilesystemPath::new(folder.to_string_lossy().into_owned()).map_err(internal)?;
        let mut entries: Vec<_> = kept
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
                shared_project: false,
            })
            .collect();
        sidekicks_provider::account::memory_import::ProjectNotes::exclude_reported(
            &self.sources.data_folder,
            guest.as_deref(),
            &mut entries,
        )
        .map_err(internal)?;
        if let Some(live) = live
            && let Some(notes) = &live.spawn_bound_legs.project_notes
        {
            let grant = live.inspector_reads.memory_grant(&live);
            if let Some(grant) = grant
                && self
                    .sources
                    .current_project_notes(&live)
                    .await
                    .map_err(internal)?
                && grant()
            {
                notes.list(&mut entries).map_err(internal)?;
            }
        }
        Ok(SessionMemoryReadResponse {
            session_id,
            home,
            home_scope: SessionMemoryHomeScope::Account,
            auto_memory,
            entries,
            listed_at_next_start: kept.is_none(),
        })
    }

    /// Queue a launch with the new setting without changing a running turn's prompts or grants.
    /// A policy restriction leaves the saved choice available for a later eligible launch.
    pub(crate) async fn update_auto_memory(
        &self,
        params: &UpdateAutoMemoryParams,
    ) -> Result<AppliedAutoMemory<'_>, DriverError> {
        let session_id = params.session.session_id;
        let enabled = params.is_enabled;
        let mut response = SessionAutoMemoryUpdateResponse {
            session_id,
            enabled,
            applies_at: SessionAutoMemoryAppliesAt::NextTurn {},
        };
        let mut finish: Option<FinishAutoMemory<'_>> = None;
        if matches!(
            self.session_process_state(session_id),
            SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop
        ) {
            return Ok(AppliedAutoMemory::Ready {
                response,
                finish,
                wrote_provider: false,
            });
        }
        let parts = self.parts()?;
        let reads = &parts.establishment.inspector_reads;
        parts.restarts.settle(session_id).await?;
        while let Some(live) = parts.slots().live_session(session_id) {
            let Some(kept) = reads.kept_memory(session_id).await else {
                return Ok(AppliedAutoMemory::Ready {
                    response,
                    finish,
                    wrote_provider: false,
                });
            };
            let pending = (live.spawn_bound_legs.auto_memory != Some(enabled)).then_some(enabled);
            let mut applies_at = SessionAutoMemoryAppliesAt::NextTurn {};
            let restriction = parts
                .establishment
                .task_services
                .ignored_settings
                .memory_restriction(&live, enabled)
                .await;
            if let Some(reason) = restriction {
                applies_at = SessionAutoMemoryAppliesAt::Unavailable { reason };
            } else if let SessionAutoMemoryReading::Read {
                enabled: current,
                can_change,
                status,
            } = kept.auto_memory
            {
                if current != enabled && (!can_change || pending.is_none()) {
                    let mut reason = String::from("Choice saved · Claude Code kept Auto memory ");
                    reason.push_str(if current { "on" } else { "off" });
                    if !can_change && let Some(status) = status {
                        reason.push_str(" · ");
                        reason.push_str(status.as_str());
                    }
                    applies_at = SessionAutoMemoryAppliesAt::Unavailable {
                        reason: ComposedText::new(reason).expect("a memory restriction has text"),
                    };
                } else if pending.is_none() {
                    applies_at = SessionAutoMemoryAppliesAt::Now {};
                }
            }
            if !parts
                .slots()
                .live_session(session_id)
                .is_some_and(|current| std::sync::Arc::ptr_eq(&current, &live))
            {
                continue;
            }
            response.applies_at = applies_at;
            finish = Some(Box::new(move |stored| {
                Box::pin(async move {
                    if stored == AutoMemoryStore::Saved && !reads.set_pending_memory(&live, pending)
                    {
                        return Err(DriverError::Internal(
                            "The Claude Code process changed before the saved choice reached it."
                                .into(),
                        ));
                    }
                    Ok(())
                })
            }));
            break;
        }
        Ok(AppliedAutoMemory::Ready {
            response,
            finish,
            wrote_provider: false,
        })
    }

    /// The session's Hooks section: the listing its last process gave after its start, waiting
    /// only while that listing is under way; never a listing of its own. Fails when that process
    /// listed nothing the daemon could read.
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
