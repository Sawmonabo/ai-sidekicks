//! The paths the selected Codex profiles deny, from each home's requirements and Codex's merged
//! settings for the home and each attached project. Codex's origins name each deny's source.

#![expect(
    dead_code,
    reason = "the provider settings page's protected paths, which the Codex driver serves"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::provider::settings::rules::ProviderProtectedPath;
use sidekicks_platforms::PathRules;

use super::listing::{
    CodexRuleListingSources, CodexRuleProject, HomeReplies, listable_path, listable_text, read_home,
};
use super::{CodexRulesError, ListingSource};
use crate::config_read::permission_profiles::{
    CodexPermissionConfig, CodexPermissionRequirements, resolve_active_denies,
};
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigRead, read_codex_requirements, unreadable_config_reply,
};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;

// Where one deny is set: a layer's file, or an administrator's settings of `kind` in no file.
#[derive(PartialEq, Eq)]
enum DenySource {
    File(String),
    Managed { kind: String },
}

// One deny in force: its pattern and where it is set.
#[derive(PartialEq, Eq)]
struct DenyEntry {
    pattern: String,
    source: DenySource,
}

/// Lists the global, managed and project denies once each across account and personal homes.
/// Fails if a home cannot be read or a deny or its source cannot be represented.
pub(crate) async fn read_codex_protected_paths(
    registry: &CodexServiceRegistry,
    sources: &CodexRuleListingSources<'_>,
) -> Result<Vec<ProviderProtectedPath>, CodexRulesError> {
    let mut rows = Vec::new();
    for home in sources.account_homes {
        let (replies, requirements) = registry
            .read_on_account_home(&home.account_id, |service| {
                read_home_permissions(service, sources.projects)
            })
            .await?;
        list_home_rows(&mut rows, sources, &replies, &requirements)?;
    }
    let (replies, requirements) = registry
        .read_on_personal_folder(PersonalFolderRead::Config, |service| {
            read_home_permissions(service, sources.projects)
        })
        .await?;
    list_home_rows(&mut rows, sources, &replies, &requirements)?;
    Ok(rows)
}

// Requirements apply to every folder on the home, so read them only once.
async fn read_home_permissions(
    service: Arc<CodexService>,
    projects: &[CodexRuleProject],
) -> Result<
    (
        HomeReplies<CodexPermissionConfig>,
        CodexPermissionRequirements,
    ),
    CodexError,
> {
    let connection = service.connection()?;
    let replies = read_home(service, projects).await?;
    let requirements = read_codex_requirements(&connection)
        .await?
        .unwrap_or_default();
    Ok((replies, requirements))
}

// Adds the rows `replies` give: each deny the home's own settings set, from its reply for no
// folder, as the home's row, and each deny a project's reply brings in beyond those as that
// project's row, each row once.
fn list_home_rows(
    rows: &mut Vec<ProviderProtectedPath>,
    sources: &CodexRuleListingSources<'_>,
    replies: &HomeReplies<CodexPermissionConfig>,
    requirements: &CodexPermissionRequirements,
) -> Result<(), CodexRulesError> {
    let home_denies = read_denies(&replies.home, requirements, sources.path_rules)?;
    for deny in &home_denies {
        push_once(rows, list_row(deny, sources, None)?);
    }
    for (project, reply) in sources.projects.iter().zip(&replies.projects) {
        for deny in read_denies(reply, requirements, sources.path_rules)? {
            if !home_denies.contains(&deny) {
                push_once(rows, list_row(&deny, sources, Some(project))?);
            }
        }
    }
    Ok(())
}

// Each deny is named by its origin. A missing origin fails the read.
fn read_denies(
    reply: &CodexConfigRead<CodexPermissionConfig>,
    requirements: &CodexPermissionRequirements,
    path_rules: PathRules,
) -> Result<Vec<DenyEntry>, CodexRulesError> {
    let mut denies = Vec::new();
    for entry in resolve_active_denies(&reply.config, reply.layers.as_deref(), requirements)? {
        let origin = reply
            .origins
            .get(&entry.origin_key())
            .ok_or_else(unreadable_config_reply)?;
        denies.push(DenyEntry {
            pattern: entry.pattern(),
            source: read_source(&origin.name, path_rules)?,
        });
    }
    Ok(denies)
}

// Where the layer `source` sets a deny: the file of a system, user, legacy managed or project
// layer, or an administrator's settings in no file. Fails with `UnnamedSource` for any other kind
// and as an unreadable reply for a file's layer that names no file.
fn read_source(
    source: &CodexConfigLayerSource,
    path_rules: PathRules,
) -> Result<DenySource, CodexRulesError> {
    match source.kind.as_str() {
        CodexConfigLayerSource::SYSTEM_KIND
        | CodexConfigLayerSource::USER_KIND
        | CodexConfigLayerSource::LEGACY_MANAGED_FILE_KIND
        | CodexConfigLayerSource::PROJECT_KIND => {
            let file = source
                .config_file(path_rules)
                .ok_or_else(unreadable_config_reply)?;
            Ok(DenySource::File(file))
        }
        CodexConfigLayerSource::MDM_KIND
        | CodexConfigLayerSource::ENTERPRISE_MANAGED_KIND
        | CodexConfigLayerSource::LEGACY_MANAGED_MDM_KIND => Ok(DenySource::Managed {
            kind: source.kind.clone(),
        }),
        kind => Err(CodexRulesError::UnnamedSource {
            kind: kind.to_owned(),
        }),
    }
}

// The row of `deny`: the home's where `project` is `None`, else that project's.
fn list_row(
    deny: &DenyEntry,
    sources: &CodexRuleListingSources<'_>,
    project: Option<&CodexRuleProject>,
) -> Result<ProviderProtectedPath, CodexRulesError> {
    let file = match &deny.source {
        DenySource::File(file) => Path::new(file),
        DenySource::Managed { kind } => {
            let read_from = ListingSource::ManagedSettings(kind.clone());
            return Ok(ProviderProtectedPath::Managed {
                pattern: listable_text(&read_from, deny.pattern.clone())?,
                repo_mount_id: project.map(|project| project.repo_mount_id),
            });
        }
    };
    let pattern = listable_text(
        &ListingSource::File(PathBuf::from(file)),
        deny.pattern.clone(),
    )?;
    let source_path = listable_path(file)?;
    Ok(match project {
        None => ProviderProtectedPath::Global {
            pattern,
            place: sources.place.cloned(),
            source_path,
        },
        Some(project) => ProviderProtectedPath::Project {
            pattern,
            source_path,
            repo_mount_id: project.repo_mount_id,
        },
    })
}

fn push_once(rows: &mut Vec<ProviderProtectedPath>, row: ProviderProtectedPath) {
    if !rows.contains(&row) {
        rows.push(row);
    }
}

#[cfg(test)]
mod tests;
