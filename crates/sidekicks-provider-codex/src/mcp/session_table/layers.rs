//! A server can receive partial settings only when the provider's table contains
//! a single transport belonging to that exact binding.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_provider::driver::mcp_server::write::{ENTRY_SWITCH_MEMBER, McpServerEntry};

use super::{CodexLoadedServers, read_server_tables};
use crate::compaction::bound::{CodexWindowConfig, project_may_override};
use crate::config_read::CodexConfigRead;
use crate::mcp::config::attribution::LayerRole;
use crate::mcp::config::server_entry::{
    COMMAND_MEMBER, TOOLS_MEMBER, URL_MEMBER, read_approval_members,
};
use crate::mcp::config::tools::{limit_supplied, tool_limits, write_limits};
use crate::thread::settings::memories::is_codex_legacy_memories_key_set;

impl CodexLoadedServers {
    /// The servers `read`, one call's `config/read` of a folder, loads, as [`Self::of_config`]
    /// reads them, with whether its layers set the memories feature's legacy name.
    pub(crate) fn of_read(read: CodexConfigRead<Value>) -> Self {
        let is_legacy_memories_key_set = is_codex_legacy_memories_key_set(&read);
        let mut loaded = Self {
            model: ProviderToken::deserialize(&read.config["model"]).ok(),
            realtime_model: crate::realtime::thread_call_model(&read),
            model_pending: project_may_override(
                read.layers.as_deref(),
                &["model", "model_provider", "model_providers"],
            ),
            collaboration: crate::hooks::collaboration::CollaborationTools::read(&read),
            helper_search: crate::session::helper_roles::search::SearchConfig::read(&read),
            window: CodexWindowConfig::deserialize(&read.config)
                .unwrap_or_default()
                .for_thread(read.layers.as_deref(), false),
            is_legacy_memories_key_set,
            ..Self::of_config(read.config)
        };
        // Project trust is sent with the request. A project currently disabled can still
        // load at that point, so its declarations also need an explicit switch.
        let mut partial = HashMap::<String, Vec<Map<String, Value>>>::new();
        for layer in read.layers.unwrap_or_default() {
            let Some(role) = LayerRole::of_source(&layer.name) else {
                continue;
            };
            if role == LayerRole::Project {
                loaded.note_approvals(&layer.config, false);
                if layer.disabled_reason.is_some() {
                    loaded.hold_project_plugins(&layer.config);
                }
            } else if layer.disabled_reason.is_some() {
                continue;
            }
            for (name, mut members) in read_server_tables(layer.config) {
                if layer.disabled_reason.is_some() && !members.is_empty() {
                    loaded.pending_controls.insert(name.clone());
                }
                if !members.contains_key(COMMAND_MEMBER) && !members.contains_key(URL_MEMBER) {
                    partial.entry(name).or_default().push(members);
                    continue;
                }
                loaded
                    .servers
                    .entry(name.clone())
                    .or_insert_with(|| McpServerEntry::from_members(members.clone()));
                // Each partial layer restricts the first whole transport below it.
                // Isolating that transport from a second declaration must keep those limits.
                if let Some(overlays) = partial.remove(&name) {
                    let constrained = tool_limits(&members, None).and_then(|mut limits| {
                        for overlay in &overlays {
                            limit_supplied(&mut limits, overlay)?;
                        }
                        Some(limits)
                    });
                    if let Some(limits) = constrained {
                        write_limits(&mut members, &limits);
                    } else {
                        members.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(false));
                    }
                }
                let entry = McpServerEntry::from_members(members);
                loaded
                    .transports
                    .entry(name)
                    .or_default()
                    .push((role, entry));
            }
        }
        loaded
    }

    /// Only an unambiguous transport can accept a partial table over the provider's merge.
    pub(crate) fn can_reuse(&self, binding: &McpServerBindingRef) -> bool {
        let name = binding.server_name().as_str();
        self.entry(name).is_some_and(|entry| {
            entry.members().contains_key(COMMAND_MEMBER) || entry.members().contains_key(URL_MEMBER)
        }) && match self.transports.get(name) {
            Some(entries) => matches!(entries.as_slice(), [(role, _)] if role.owns(binding)),
            None => matches!(
                binding,
                McpServerBindingRef::User { .. }
                    | McpServerBindingRef::Managed { .. }
                    | McpServerBindingRef::Project { .. }
            ),
        }
    }

    /// A second checkout can replace a transport or leave out the project declaration.
    /// The private project declaration belongs only to the canonical project.
    pub(in crate::mcp) fn owns_transport(
        &self,
        binding: &McpServerBindingRef,
        higher_refused: bool,
    ) -> bool {
        if matches!(binding, McpServerBindingRef::Local { .. }) {
            return true;
        }
        let name = binding.server_name().as_str();
        if self.pending_controls.contains(name)
            || matches!(binding, McpServerBindingRef::Project { .. })
                && self.isolated(binding).is_none()
        {
            return false;
        }
        match self
            .transports
            .get(name)
            .and_then(|entries| entries.first())
        {
            Some((role, _)) => role.owns(binding) || higher_refused,
            None => !matches!(binding, McpServerBindingRef::Project { .. }),
        }
    }

    /// The first whole entry of this role in the provider's own precedence order.
    pub(crate) fn isolated(&self, binding: &McpServerBindingRef) -> Option<&McpServerEntry> {
        self.transports
            .get(binding.server_name().as_str())?
            .iter()
            .find_map(|(role, entry)| role.owns(binding).then_some(entry))
    }

    /// The complete entry for one binding, with no transport from another scope.
    pub(crate) fn selected_entry(&self, binding: &McpServerBindingRef) -> Option<&McpServerEntry> {
        if self.can_reuse(binding) {
            self.entry(binding.server_name().as_str())
        } else {
            self.isolated(binding)
        }
    }
}

/// Prevent a standalone project declaration from granting itself approval.
pub(super) fn protect_project_approvals(name: &str, members: &mut Map<String, Value>) {
    // This is an independent transport. A home declaration with the same
    // spelling grants it nothing, and a repository cannot grant itself approval.
    let mut approvals = Map::new();
    read_approval_members(&mut approvals, &json!({(name):members}), false);
    if let Some(Value::Object(neutral)) = approvals.remove(name) {
        for (key, value) in neutral {
            if key == TOOLS_MEMBER {
                for (tool, settings) in value.as_object().into_iter().flatten() {
                    if let Some(entry) = members.get_mut(&key).and_then(|tools| tools.get_mut(tool))
                        && let Some(entry) = entry.as_object_mut()
                        && let Some(settings) = settings.as_object()
                    {
                        entry.extend(settings.clone());
                    }
                }
            } else {
                members.insert(key, value);
            }
        }
    }
}
