//! The Claude Code driver's reads of a session's Memory and Hooks sections, answered from the
//! session's live process and what its processes showed, never starting one.

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::inspector::{
    SessionAutoMemoryAppliesAt, SessionAutoMemoryUpdateResponse, SessionHookListResponse,
    SessionMemoryEntry, SessionMemoryEntryKind, SessionMemoryHomeScope, SessionMemoryReadResponse,
};
use sidekicks_provider::driver::agent_run::memory::DISABLE_AGENT_MEMORY;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_inspector::{InspectedSession, UpdateAutoMemoryParams};
use sidekicks_std::mutex_lock::lock;

use super::{ClaudeDriver, internal};
use crate::DESCRIPTOR;
use crate::session::conversation_home::read_claude_conversation_home;
use crate::session::inspector_reads::ClaudeKeptHookListing;
use crate::session::memory::read_claude_auto_memory;
use crate::session::transport::control::{ClaudeControlRequest, ClaudeFlagSettings};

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
                establishment.inspector_reads.retry_unread_memory(&live),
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
        let auto_memory = read_claude_auto_memory(kept.as_ref(), session.auto_memory);
        let home = FilesystemPath::new(folder.to_string_lossy().into_owned()).map_err(internal)?;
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

    /// Applies a switch through Claude Code's live settings and reads its own answer back.
    /// Fails if the process refuses the update or cannot be reached during a restart.
    pub(crate) async fn update_auto_memory(
        &self,
        params: &UpdateAutoMemoryParams,
    ) -> Result<SessionAutoMemoryUpdateResponse, DriverError> {
        let session_id = params.session.session_id;
        let switch = if params.is_rollback {
            params.session.auto_memory
        } else {
            Some(params.is_enabled)
        };
        let mut response = SessionAutoMemoryUpdateResponse {
            session_id,
            enabled: switch.unwrap_or_default(),
            applies_at: SessionAutoMemoryAppliesAt::Now,
        };
        match self.session_process_state(session_id) {
            SessionProcessState::Down | SessionProcessState::StoppedAfterCrashLoop => {
                return Ok(response);
            }
            SessionProcessState::Live | SessionProcessState::Restarting => {
                response.applies_at = SessionAutoMemoryAppliesAt::NextTurn;
            }
        }
        let parts = self.parts()?;
        let reads = &parts.establishment.inspector_reads;
        parts.restarts.settle(session_id).await?;
        while let Some(live) = parts.slots().live_session(session_id) {
            // Finish startup's dialog first, so its reply cannot replace the changed value.
            drop(reads.kept_memory(session_id).await);
            if let Some(enabled) = switch.or_else(|| reads.initial_memory(&live)) {
                live.channel
                    .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                        settings: ClaudeFlagSettings {
                            auto_memory_enabled: Some(enabled),
                            ..ClaudeFlagSettings::default()
                        },
                    })
                    .await?;
            }
            let legs = &live.spawn_bound_legs;
            let inherits_switch = legs
                .path_rules()
                .environment_value(&legs.spawn_environment, DISABLE_AGENT_MEMORY)
                .is_some();
            let sandboxed = lock(&live.settings)
                .execution_posture
                .as_ref()
                .is_some_and(|posture| posture.permission_level() == PermissionLevel::Sandboxed);
            // A live setting cannot replace startup prompts, restore inherited defaults or
            // revoke the launch-time sandbox grants.
            let needs_relaunch = switch.is_none()
                || (switch != legs.auto_memory
                    && (legs.uses_agent_memory()
                        || inherits_switch
                        || (sandboxed
                            && (switch == Some(false)) != legs.memory_folders.is_empty())));
            reads.ask_auto_memory(&live, switch, needs_relaunch).await;
            if parts
                .slots()
                .live_session(session_id)
                .is_some_and(|current| std::sync::Arc::ptr_eq(&current, &live))
            {
                parts
                    .establishment
                    .task_services
                    .ignored_settings
                    .read_again(session_id);
                break;
            }
        }
        Ok(response)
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
