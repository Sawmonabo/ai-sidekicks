//! The session's skill plugin directories and native overrides, applied at launch and reloaded
//! in a running process without restarting its conversation.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::skill::SkillListEntry;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_pack::{SessionPacks, SkillPack};
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::lifecycle::{ClaudeDriver, ClaudeSessionParts};
use crate::session::permissions::hold_claude_permission_sends;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::{ClaudeControlRequest, ClaudeFlagSettings};
use crate::spawn::settings::ClaudeSpawnSettings;

/// Claude Code qualifies a nested skill whose bare name already occurs above it.
pub(crate) fn native_skill_name(
    entry: &SkillListEntry,
    earlier: Option<&SkillListEntry>,
) -> String {
    let name = entry.name.as_str();
    let parent = |skill: &SkillListEntry| {
        Path::new(skill.folder_path.as_str())
            .ancestors()
            .nth(3)
            .map(Path::to_owned)
    };
    if let Some(root) = earlier.and_then(parent)
        && let Some(folder) = parent(entry)
        && folder != root
        && folder.starts_with(&root)
        && let Some(part) = folder.file_name().and_then(|name| name.to_str())
    {
        return format!("{part}:{name}");
    }
    name.to_owned()
}

/// Loads the current revision for a new process or a running session.
pub(crate) async fn load_pack(
    source: &SessionPacks,
    session_id: SessionId,
) -> Result<Arc<SkillPack>, DriverError> {
    source
        .require_port()
        .map_err(|error| DriverError::Internal(Box::new(error)))?
        .skills(session_id, DESCRIPTOR.provider_id())
        .await
}

fn overrides(pack: &SkillPack) -> BTreeMap<String, &'static str> {
    pack.disabled_names
        .iter()
        .cloned()
        .map(|name| (name, "off"))
        .collect()
}

/// Gives each plugin its own flag, even when currently empty so a later reload can fill it.
pub(crate) fn apply_pack(
    pack: &SkillPack,
    arguments: &mut Vec<String>,
    settings: &mut ClaudeSpawnSettings,
) {
    for folder in pack.plugins.values() {
        arguments.extend([
            "--plugin-dir".to_owned(),
            folder.to_string_lossy().into_owned(),
        ]);
    }
    settings.skill_overrides = overrides(pack);
}

impl ClaudeDriver {
    /// Applies one new revision per live process, keeping the other sessions going on failure.
    pub(crate) async fn refresh_packs(&self, plugins_changed: bool) -> Result<(), DriverError> {
        let mut first_failure = None;
        let mut parts = Vec::new();
        if let Some(lead) = self.composed_parts() {
            parts.push(Arc::clone(lead));
        }
        for run in self.agents.bound_runs() {
            if let Some(agent) = self.agents.running(run) {
                parts.push(agent);
            }
        }
        for conversations in parts {
            for live in conversations.slots().live_sessions() {
                if let Err(error) = self
                    .refresh_session(&conversations, &live, plugins_changed)
                    .await
                {
                    tracing::error!(%error,session_id=%live.session_id,"could not update Claude Code's session pack");
                    first_failure.get_or_insert(error);
                }
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    async fn refresh_session(
        &self,
        parts: &ClaudeSessionParts,
        live: &LiveClaudeSession,
        plugins_changed: bool,
    ) -> Result<(), DriverError> {
        let pack = load_pack(&self.sources.ports.session_packs, live.session_id).await?;
        let held = &live.spawn_bound_legs.skill_pack;
        let prior = Arc::clone(&lock(held));
        if plugins_changed || prior.revision != pack.revision {
            if pack.disabled_names != prior.disabled_names {
                live.channel
                    .send_control_request(ClaudeControlRequest::ApplyFlagSettings {
                        settings: ClaudeFlagSettings {
                            skill_overrides: Some(overrides(&pack)),
                            ..ClaudeFlagSettings::default()
                        },
                    })
                    .await?;
            }
            // A plugin reload can start a new local program. The process that
            // moved onto Sandboxed in place has no protected prefix. Its idle
            // replacement loads the new pack with the correct launcher.
            let permission = hold_claude_permission_sends(live.session_id).await;
            if live.launch_held.held_programs().is_none() {
                live.channel
                    .send_control_request(ClaudeControlRequest::ReloadPlugins {})
                    .await?;
                drop(permission);
                // The process reader already applied this reply and later pushes in order.
                parts.session_controls.send_live_list(live.session_id);
                *lock(held) = pack;
                if plugins_changed {
                    live.read_mcp_status().await;
                }
            }
        }
        if self
            .composed_parts()
            .is_some_and(|lead| std::ptr::eq(lead.as_ref(), parts))
        {
            crate::agent_list::refresh_agents(self, live.session_id).await?;
        }
        Ok(())
    }
}
