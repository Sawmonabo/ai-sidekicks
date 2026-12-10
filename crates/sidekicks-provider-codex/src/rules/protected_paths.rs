//! The paths Codex's permission profiles deny on this machine, read from Codex's own merged
//! settings: `config/read` on each home's service, for the home and for each attached project as
//! the working folder, so Codex's merge, layer order and per-home trust decide. The profile Codex
//! reports active on a throwaway conversation for the same folder is followed through each profile
//! it `extends`, and each deny is named by the layer Codex's `origins` give for it.

#![expect(
    dead_code,
    reason = "the provider settings page's protected paths, which the Codex driver serves"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::settings::rules::ProviderProtectedPath;
use sidekicks_platforms::PathRules;

use super::listing::{CodexRuleListingSources, CodexRuleProject, listable_path, listable_text};
use super::{CodexRulesError, ListingSource};
use crate::config_read::permission_profiles::{CodexPermissionConfig, resolve_filesystem_entries};
use crate::config_read::{
    CodexConfigLayerSource, CodexConfigRead, read_codex_config, unreadable_config_reply,
};
use crate::lifecycle::naming::lockdown::read_config_server_names;
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::permission_profiles::read_codex_settings_posture;

// The access word a filesystem entry denies with.
const DENY_ACCESS: &str = "deny";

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

// The permission members of a folder's settings, and the rest, whose tool servers the throwaway
// conversation switches off.
#[derive(Deserialize)]
struct PermissionValues {
    #[serde(flatten)]
    permissions: CodexPermissionConfig,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

// One folder's settings: its `config/read` reply, and the profile Codex reports active on a
// conversation there, `None` where it runs Codex's older sandbox keys.
struct FolderReply {
    reply: CodexConfigRead<PermissionValues>,
    active_profile: Option<String>,
}

// One home's replies: its own settings for no folder, then each attached project's, in order.
struct HomeReplies {
    home: FolderReply,
    projects: Vec<FolderReply>,
}

/// The paths Codex's permission profiles deny, read through `config/read` and a throwaway
/// conversation's start on each home's service, each account's home and then the person's own
/// Codex folder, one home at a time: the denies the
/// home's own settings set, read for no folder, are the home's rows, `Global` where a file sets
/// them and `Managed` where an administrator's settings in no file do, and the denies a project's
/// read brings in beyond those are that project's rows. A row repeating across homes is listed
/// once. Fails with `ConfigRead` where a read fails, Codex's refusal of a profile among them,
/// `UnnamedSource` where a deny's layer is of a kind the list cannot name, and `Unlistable` where
/// a pattern or path does not fit the list.
pub(crate) async fn read_codex_protected_paths(
    registry: &CodexServiceRegistry,
    sources: &CodexRuleListingSources<'_>,
) -> Result<Vec<ProviderProtectedPath>, CodexRulesError> {
    let mut rows = Vec::new();
    for home in sources.account_homes {
        let replies = registry
            .read_on_account_home(&home.account_id, |service| {
                read_home(service, sources.projects)
            })
            .await?;
        list_home_rows(&mut rows, sources, &replies)?;
    }
    let replies = registry
        .read_on_personal_folder(PersonalFolderRead::Probe, |service| {
            read_home(service, sources.projects)
        })
        .await?;
    list_home_rows(&mut rows, sources, &replies)?;
    Ok(rows)
}

// Codex's settings on `service`'s home for no folder, then with each project's folder as the
// working folder. Fails as a read or a conversation's start fails.
async fn read_home(
    service: Arc<CodexService>,
    projects: &[CodexRuleProject],
) -> Result<HomeReplies, CodexError> {
    let home = read_folder(&service, None).await?;
    let mut project_replies = Vec::with_capacity(projects.len());
    for project in projects {
        project_replies.push(read_folder(&service, Some(project.project_folder.as_path())).await?);
    }
    Ok(HomeReplies {
        home,
        projects: project_replies,
    })
}

// Codex's settings on `service`'s home for `folder`, and the profile it reports active on a
// throwaway conversation there. Fails as the read or the conversation's start fails.
async fn read_folder(
    service: &CodexService,
    folder: Option<&Path>,
) -> Result<FolderReply, CodexError> {
    let reply: CodexConfigRead<PermissionValues> =
        read_codex_config(&*service.connection()?, folder, false).await?;
    let server_names = read_config_server_names(&reply.config.rest);
    let posture = read_codex_settings_posture(service, folder, &server_names).await?;
    Ok(FolderReply {
        reply,
        active_profile: posture.profile,
    })
}

// Adds the rows `replies` give: each deny the home's own settings set, from its reply for no
// folder, as the home's row, and each deny a project's reply brings in beyond those as that
// project's row, each row once.
fn list_home_rows(
    rows: &mut Vec<ProviderProtectedPath>,
    sources: &CodexRuleListingSources<'_>,
    replies: &HomeReplies,
) -> Result<(), CodexRulesError> {
    let home_denies = read_denies(&replies.home, sources.path_rules)?;
    for deny in &home_denies {
        push_once(rows, list_row(deny, sources, None)?);
    }
    for (project, reply) in sources.projects.iter().zip(&replies.projects) {
        for deny in read_denies(reply, sources.path_rules)? {
            if !home_denies.contains(&deny) {
                push_once(rows, list_row(&deny, sources, Some(project))?);
            }
        }
    }
    Ok(())
}

// The denies in force in `folder`'s settings, each named by the layer its origin gives; none where
// Codex reports no profile active. Fails as an unreadable reply where a deny has no origin.
fn read_denies(
    folder: &FolderReply,
    path_rules: PathRules,
) -> Result<Vec<DenyEntry>, CodexRulesError> {
    let Some(active) = folder.active_profile.as_deref() else {
        return Ok(Vec::new());
    };
    let reply = &folder.reply;
    let mut denies = Vec::new();
    let profiles = reply.config.permissions.permissions.as_ref();
    for entry in resolve_filesystem_entries(active, profiles)? {
        if entry.access != DENY_ACCESS {
            continue;
        }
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
