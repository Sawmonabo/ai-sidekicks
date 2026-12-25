//! A server can receive partial settings only when the provider's table contains
//! a single transport belonging to that exact binding.

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_provider::driver::mcp_server::write::McpServerEntry;

use super::{CodexLoadedServers, read_server_tables};
use crate::config_read::CodexConfigRead;
use crate::mcp::config::attribution::LayerRole;
use crate::mcp::config::server_entry::{
    COMMAND_MEMBER, TOOLS_MEMBER, URL_MEMBER, read_approval_members,
};
use crate::thread::settings::memories::is_codex_legacy_memories_key_set;

impl CodexLoadedServers {
    /// The servers `read`, one call's `config/read` of a folder, loads, as [`Self::of_config`]
    /// reads them, with whether its layers set the memories feature's legacy name.
    pub(crate) fn of_read(read: CodexConfigRead<Value>) -> Self {
        let is_legacy_memories_key_set = is_codex_legacy_memories_key_set(&read);
        let mut loaded = Self {
            daybreak_enabled: read.config.get("daybreak").and_then(Value::as_bool),
            is_legacy_memories_key_set,
            ..Self::of_config(read.config)
        };
        // Project trust is sent with the request. A project currently disabled can still
        // load at that point, so its declarations also need an explicit switch.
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
            for (name, members) in read_server_tables(layer.config) {
                if !members.contains_key(COMMAND_MEMBER) && !members.contains_key(URL_MEMBER) {
                    continue;
                }
                let entry = McpServerEntry::from_members(members);
                loaded
                    .servers
                    .entry(name.clone())
                    .or_insert_with(|| entry.clone());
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
