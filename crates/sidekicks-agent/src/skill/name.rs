//! The same name and folder choice for a new skill, a rename and its live preview.

use std::path::{Path, PathBuf};

use sidekicks_contracts::agent::definition::AgentDefinitionOrigin;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::skill::{
    SkillAvailability, SkillCallFormCollision, SkillCallFormReadRequest, SkillCallFormReadResponse,
    SkillNameTooLongDetails, SkillPathRefusedReason,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::ProviderDescriptor;
use unicode_normalization::UnicodeNormalization as _;

use super::SkillLibrary;
use super::call_form::assign_call_forms;
use super::folder::row;
use super::record::Record;
use super::refusal::path_refused;
use super::roots::Root;
use crate::wsl;

/// A name longer than one provider takes. A scan warns while a create or rename refuses.
pub(super) fn over_limit(
    name: &str,
    provider: &ProviderId,
    descriptor: &ProviderDescriptor,
) -> Option<SkillNameTooLongDetails> {
    let limit = descriptor.skill_name_max_length?;
    (name.chars().count() as u64 > limit).then(|| SkillNameTooLongDetails {
        provider: provider.clone(),
        limit: SafeInt::new(limit).expect("a driver declares a positive limit"),
    })
}

/// Unicode compatibility caseless matching followed by the ASCII folder alphabet.
pub(super) fn fold(name: &str) -> Result<String, HandlerError> {
    let decomposed = fold_name(&name.nfd().collect::<String>())
        .nfkd()
        .collect::<String>();
    let mut result = String::new();
    for character in fold_name(&decomposed).nfkd() {
        if character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || (character == '-' && !result.is_empty() && !result.ends_with('-'))
        {
            result.push(character);
        }
    }
    if result.ends_with('-') {
        result.pop();
    }
    if result.is_empty() {
        return Err(path_refused(name, SkillPathRefusedReason::EmptyName));
    }
    Ok(result)
}

/// Picks a new folder in this scope. A rename is never silently suffixed.
pub(super) async fn destination(
    library: &SkillLibrary,
    roots: &[Root],
    project: Option<ProjectId>,
    typed: &str,
    creating: bool,
    held: &[sidekicks_contracts::skill::SkillListEntry],
) -> Result<PathBuf, HandlerError> {
    let root = roots
        .iter()
        .find(|root| root.project == project && root.provider.is_none())
        .ok_or_else(|| {
            DomainError::new(
                "This project is no longer attached.",
                RefusalCode::ProjectNotFound,
            )
        })?;
    let name = fold(typed)?;
    let mut target = wsl::child(root.place.as_ref(), &root.path, &name);
    let mut ordinal = 1;
    while creating
        && (held
            .iter()
            .any(|entry| entry.place == root.place && SkillLibrary::folder(entry) == target)
            || wsl::execute(
                &library.spawner,
                root.place.as_ref(),
                vec![],
                wsl::Exists(target.clone()),
            )
            .await?)
    {
        ordinal += 1;
        target = wsl::child(
            root.place.as_ref(),
            &root.path,
            &format!("{name}-{ordinal}"),
        );
    }
    Ok(target)
}

/// The display and front-matter spelling of a folder the daemon named.
pub(super) fn folder_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .expect("a folded skill name is ASCII")
}

impl SkillLibrary {
    /// Applies the active providers' name caps only when a name is set.
    pub(super) fn check_name(
        &self,
        name: &str,
        availability: &SkillAvailability,
    ) -> Result<(), HandlerError> {
        for switch in availability
            .as_slice()
            .iter()
            .filter(|switch| switch.available)
        {
            let descriptor = self.providers.descriptor(&switch.provider)?;
            if let Some(details) = over_limit(name, &switch.provider, descriptor) {
                let message = format!(
                    "For {}, the name must be {} characters or less.",
                    descriptor.name,
                    details.limit.get()
                );
                return Err(DomainError::new(message, RefusalCode::SkillNameTooLong)
                    .with_detail(details)
                    .into());
            }
        }
        Ok(())
    }

    /// Previews the same path and provider forms the list will show once saved.
    pub async fn preview(
        &self,
        request: SkillCallFormReadRequest,
    ) -> Result<SkillCallFormReadResponse, HandlerError> {
        let previous = request.skill_id.map(|id| self.entry(id)).transpose()?;
        let project = previous
            .as_ref()
            .map_or(request.project_id, |entry| entry.project_id);
        let place = self.project_place(project).await?;
        let roots = self.roots.lock().await;
        let folder = destination(
            self,
            &roots,
            project,
            request.name.as_str(),
            previous.is_none(),
            &self.list().skills,
        )
        .await?;
        let unsuffixed = fold(request.name.as_str())?;
        let mut preview = row(
            &Record::new(folder, place, None, project),
            &self.descriptors,
        )?;
        if let Some(existing) = previous {
            preview.skill_id = existing.skill_id;
            preview.availability = existing.availability;
        }
        let id = preview.skill_id;
        let mut entries = self.list().skills.clone();
        entries.retain(|entry| entry.skill_id != id);
        let colliding_id = entries
            .iter()
            .find(|other| {
                !other.orphaned
                    && other.origin == AgentDefinitionOrigin::Ours
                    && (other.project_id.is_none()
                        || project.is_none()
                        || other.project_id == project)
                    && other.name.as_str() == unsuffixed
            })
            .map(|other| other.skill_id);
        let index = entries
            .iter()
            .position(|other| {
                other.project_id > project
                    || (other.project_id == project
                        && other.origin == AgentDefinitionOrigin::Ours
                        && other.folder_path > preview.folder_path)
            })
            .unwrap_or(entries.len());
        entries.insert(index, preview);
        assign_call_forms(&self.providers, &mut entries);
        let entry = entries.swap_remove(index);
        let collision = colliding_id
            .and_then(|id| entries.into_iter().find(|other| other.skill_id == id))
            .map(|other| SkillCallFormCollision {
                skill_id: other.skill_id,
                scope: other.scope,
                folder_path: other.folder_path,
                place: other.place,
                call_forms: other.call_forms,
            });
        Ok(SkillCallFormReadResponse {
            name: entry.name,
            folder_path: entry.folder_path,
            place: entry.place,
            call_forms: entry.call_forms,
            collision,
        })
    }
}
