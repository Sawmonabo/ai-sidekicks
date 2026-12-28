//! Merges the file's own fields with the fields a particular format cannot store.

use std::path::Path;

use sidekicks_contracts::agent::definition::binding::{
    AgentListedBindings, AgentListedProviderBinding, INHERIT_MODEL, ProviderToken,
};
use sidekicks_contracts::agent::definition::{AgentDefinitionScope, ProviderLoadError, ToolName};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::text_cut::cut_to_code_points;

use super::scan::file_leaf;
use super::{DefinitionRegistry, file_error, internal, refused};
use crate::definition::file::claude::{edit_claude_agent_file, read_claude_agent_file};
use crate::definition::file::codex::{edit_codex_role_file, read_codex_role_file};
use crate::definition::file::ours::{read_own_agent_file, render_file};
use crate::definition::file::{
    AgentFileChange, AgentFileRecord, KeyChange, load_failure, native_binding,
};
use crate::definition::store::{DefinitionOrigin, DefinitionPlace};
use crate::errors::AgentDefinitionRefusal;

pub(super) fn without_accounts(bindings: &mut AgentListedBindings) {
    for binding in std::iter::once(&mut bindings.default).chain(&mut bindings.overrides) {
        match binding {
            AgentListedProviderBinding::Supported(row) => row.provider_account_id = None,
            AgentListedProviderBinding::Unsupported(row) => row.provider_account_id = None,
        }
    }
}

fn preserve_accounts(bindings: &mut AgentListedBindings, existing: Option<&AgentFileRecord>) {
    without_accounts(bindings);
    let Some(existing) = existing else {
        return;
    };
    for binding in std::iter::once(&mut bindings.default).chain(&mut bindings.overrides) {
        for old in std::iter::once(&existing.bindings.default).chain(&existing.bindings.overrides) {
            match (&mut *binding, old) {
                (
                    AgentListedProviderBinding::Supported(row),
                    AgentListedProviderBinding::Supported(saved),
                ) if row.provider_name == saved.provider_name => row
                    .provider_account_id
                    .clone_from(&saved.provider_account_id),
                (
                    AgentListedProviderBinding::Unsupported(row),
                    AgentListedProviderBinding::Unsupported(saved),
                ) if row.unsupported_provider_name == saved.unsupported_provider_name => row
                    .provider_account_id
                    .clone_from(&saved.provider_account_id),
                _ => {}
            }
        }
    }
}

impl DefinitionRegistry {
    pub(super) fn providers(&self) -> Vec<ProviderId> {
        self.library
            .providers()
            .drivers()
            .map(|(provider, _)| provider.clone())
            .collect()
    }

    pub(super) fn read_fields(
        &self,
        source: Result<&str, &HandlerError>,
        path: &Path,
        place: &DefinitionPlace,
        plugin_provider: Option<&ProviderId>,
        previous: Option<&AgentFileRecord>,
    ) -> Result<AgentFileRecord, Vec<ProviderLoadError>> {
        let provider = match &place.origin {
            DefinitionOrigin::Provider(provider) => Some(provider),
            DefinitionOrigin::Ours => None,
            DefinitionOrigin::Plugin(_) => plugin_provider,
        };
        let providers =
            provider.map_or_else(|| self.providers(), |provider| vec![provider.clone()]);
        let failures = |reason: &str| {
            providers
                .iter()
                .map(|id| load_failure(id, reason))
                .collect::<Vec<_>>()
        };
        let text = source.map_err(|error| failures(&error.to_string()))?;
        let role = is_role(path, place);
        let mut file = if let Some(provider) = provider {
            if role {
                let name = file_name(path, place).map_err(|error| failures(&error.to_string()))?;
                read_codex_role_file(text, &name, provider)
            } else {
                read_claude_agent_file(
                    text,
                    provider,
                    matches!(place.origin, DefinitionOrigin::Plugin(_)),
                )
            }
            .map_err(|failure| vec![failure])?
        } else {
            read_own_agent_file(text, &providers)?
        };
        if provider.is_some() || place.project_id.is_some() {
            preserve_accounts(&mut file.bindings, previous);
        }
        if let Some(provider) = provider
            && let Some(previous) = previous
        {
            file.icon.clone_from(&previous.icon);
            file.accent_hue = previous.accent_hue;
            file.turn_cap = previous.turn_cap;
            file.goal.clone_from(&previous.goal);
            if role {
                file.hooks.clone_from(&previous.hooks);
                file.memory_scope = previous.memory_scope;
                file.tool_allowlist.clone_from(&previous.tool_allowlist);
            }
            let mut merged = previous.bindings.clone();
            if let Some(binding) = std::iter::once(&mut merged.default)
                .chain(&mut merged.overrides)
                .find(|b| b.provider_name() == Some(provider))
            {
                // Native files name the model. The record keeps its selected window.
                if let (
                    AgentListedProviderBinding::Supported(saved),
                    AgentListedProviderBinding::Supported(read),
                ) = (&*binding, &mut file.bindings.default)
                    && saved.model_id == read.model_id
                {
                    read.larger_window = saved.larger_window;
                }
                *binding = file.bindings.default;
            }
            // An absent binding deliberately leaves this provider out of the saved
            // selection. It does not turn the native file's settings into an override.
            file.bindings = merged;
        }
        Ok(file)
    }

    pub(super) fn failed_fields(
        path: &Path,
        place: &DefinitionPlace,
        provider: &ProviderId,
    ) -> Result<AgentFileRecord, HandlerError> {
        Ok(AgentFileRecord {
            native: None,
            name: file_name(path, place).or_else(|_| {
                let file = file_leaf(path, place);
                ToolName::new(
                    cut_to_code_points(file.trim_start(), PROVIDER_TOOL_NAME_MAX_LEN).to_owned(),
                )
                .map_err(internal)
            })?,
            description: String::new(),
            icon: None,
            accent_hue: None,
            bindings: native_binding(provider, None, None),
            instructions: String::new(),
            goal: None,
            tool_allowlist: None,
            turn_cap: None,
            hooks: None,
            memory_scope: None,
        })
    }
}

// Match the registered extension exactly, using the leaf on the file's own disk.
fn is_role(path: &Path, place: &DefinitionPlace) -> bool {
    matches!(file_leaf(path, place).rsplit_once('.'), Some((_, "toml")))
}

fn file_name(path: &Path, place: &DefinitionPlace) -> Result<ToolName, HandlerError> {
    let name = file_leaf(path, place);
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    ToolName::new(stem.to_owned()).map_err(internal)
}

pub(super) fn edited_file(
    path: &Path,
    text: Option<&str>,
    place: &DefinitionPlace,
    old: &AgentFileRecord,
    new: &AgentFileRecord,
) -> Result<Option<String>, HandlerError> {
    let readable = || text.ok_or_else(|| refused(AgentDefinitionRefusal::Unreadable));
    if old == new {
        return Ok(None);
    }
    let DefinitionOrigin::Provider(provider) = &place.origin else {
        let scope = if place.project_id.is_some() {
            let mut sidecar = old.clone();
            preserve_accounts(&mut sidecar.bindings, Some(new));
            if sidecar == *new {
                return Ok(None);
            }
            AgentDefinitionScope::Project
        } else {
            AgentDefinitionScope::Global
        };
        return render_file(path, new, scope, readable()?)
            .map(Some)
            .map_err(file_error);
    };
    let mut changes = AgentFileChange {
        name: (old.name != new.name).then(|| new.name.clone()),
        description: (old.description != new.description).then(|| new.description.clone()),
        instructions: (old.instructions != new.instructions).then(|| new.instructions.clone()),
        ..AgentFileChange::default()
    };
    if let Some((model, effort)) = native_settings(&new.bindings, provider) {
        let previous = native_settings(&old.bindings, provider);
        if previous.map(|pair| pair.0) != Some(model) {
            changes.model = KeyChange::Replace(model.cloned());
        }
        if previous.map(|pair| pair.1) != Some(effort) {
            changes.effort = KeyChange::Replace(effort.cloned());
        }
    }
    let role = is_role(path, place);
    if !role {
        changes.hooks = KeyChange::between(old.hooks.as_ref(), new.hooks.as_ref());
        changes.memory_scope =
            KeyChange::between(old.memory_scope.as_ref(), new.memory_scope.as_ref());
        changes.tool_allowlist =
            KeyChange::between(old.tool_allowlist.as_ref(), new.tool_allowlist.as_ref());
    }
    if changes == AgentFileChange::default() {
        return Ok(None);
    }
    let edited = if role {
        edit_codex_role_file(path, readable()?, &changes)
    } else {
        edit_claude_agent_file(path, readable()?, &changes)
    };
    edited.map(Some).map_err(file_error)
}

fn native_settings<'record>(
    bindings: &'record AgentListedBindings,
    provider: &ProviderId,
) -> Option<(
    Option<&'record ProviderToken>,
    Option<&'record ProviderToken>,
)> {
    std::iter::once(&bindings.default)
        .chain(&bindings.overrides)
        .find_map(|binding| match binding {
            AgentListedProviderBinding::Supported(row) if row.provider_name == *provider => Some((
                (row.model_id.as_str() != INHERIT_MODEL).then_some(&row.model_id),
                row.effort.as_ref(),
            )),
            AgentListedProviderBinding::Supported(_)
            | AgentListedProviderBinding::Unsupported(_) => None,
        })
}
