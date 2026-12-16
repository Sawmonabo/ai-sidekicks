//! The library, its collision preview and every pack use the same provider-facing names.
//! The registry supplies global folders first and each origin in the provider's root order.

use std::collections::{HashMap, HashSet};

use sidekicks_contracts::agent::definition::AgentDefinitionOrigin;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::skill::{
    SkillCallForm, SkillCallForms, SkillListEntry, SkillProviderCallForm,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::registry::ProviderRegistry;

use crate::session_pack::{OWN_PLUGIN, packed_name};

/// The plugin carrying a crossing folder. Native skills already live in the provider's roots.
pub(super) fn plugin_for<'skill>(
    entry: &'skill SkillListEntry,
    target: &ProviderId,
) -> Option<&'skill str> {
    match entry.origin {
        AgentDefinitionOrigin::Ours => Some(OWN_PLUGIN),
        AgentDefinitionOrigin::Provider => entry
            .origin_provider
            .as_ref()
            .filter(|provider| *provider != target)
            .map(ProviderId::as_str),
        AgentDefinitionOrigin::Plugin => None,
    }
}

fn available_on(entry: &SkillListEntry, provider: &ProviderId) -> bool {
    !entry.orphaned
        && entry
            .availability
            .as_slice()
            .iter()
            .any(|pick| &pick.provider == provider && pick.available)
}

/// A failed load has a name for the picker, but no grant in a session.
pub(super) fn enabled_on(entry: &SkillListEntry, provider: &ProviderId) -> bool {
    available_on(entry, provider)
        && !entry.disabled_in_provider.contains(provider)
        && !entry
            .load_errors
            .as_slice()
            .iter()
            .any(|failure| &failure.provider == provider)
}

/// Assigns names to a registry read or proposed save. A project's names never consume another
/// project's suffixes. Native conflicts keep the provider's own spelling.
pub fn assign_call_forms(providers: &ProviderRegistry, skills: &mut [SkillListEntry]) {
    let mut forms = vec![Vec::new(); skills.len()];
    for (target, driver) in providers.drivers() {
        let descriptor = providers.descriptor(target).expect("a registered provider");
        let mut used = HashSet::new();
        let mut native = HashMap::new();
        for (index, skill) in skills.iter().enumerate() {
            if !available_on(skill, target) {
                continue;
            }
            let (name, hint) = if let Some(plugin) = &skill.plugin_name {
                (packed_name(plugin.as_str(), skill.name.as_str()), None)
            } else if let Some(plugin) = plugin_for(skill, target) {
                let mut ordinal = 1;
                let mut candidate = packed_name(plugin, skill.name.as_str());
                let key = |project, name: &String| (skill.place.as_ref(), project, name.clone());
                while (skill.origin == AgentDefinitionOrigin::Ours
                    && used.contains(&(None, None, candidate.clone())))
                    || used.contains(&key(None, &candidate))
                    || used.contains(&key(skill.project_id, &candidate))
                {
                    ordinal += 1;
                    candidate = packed_name(plugin, &format!("{}-{ordinal}", skill.name.as_str()));
                }
                used.insert(key(skill.project_id, &candidate));
                (candidate, None)
            } else {
                let key = (skill.place.as_ref(), skill.project_id, skill.name.as_str());
                let earlier = native.get(&key).copied();
                native.entry(key).or_insert(skill);
                driver.native_skill_name(skill, earlier)
            };
            let command = format!("{}{name}", descriptor.skill_call_sigil);
            match SkillCallForm::new(command) {
                Ok(call_form) => forms[index].push(SkillProviderCallForm {
                    provider: target.clone(),
                    hint: hint.and_then(|hint| NonEmptyText::new(hint.to_owned())),
                    call_form,
                }),
                Err(error) => {
                    tracing::warn!(%target, %error, "skill command exceeds the wire limit");
                }
            }
        }
    }
    for (skill, forms) in skills.iter_mut().zip(forms) {
        skill.call_forms =
            SkillCallForms::new(forms).expect("one spelling per registered provider");
    }
}
