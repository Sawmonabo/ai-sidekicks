//! Codex's permission profiles as a `config/read` reply carries them: every profile as Codex
//! serializes it, and the filesystem entries in force for a profile once each profile is laid over
//! the one it `extends`, which no answer of Codex's carries. Codex itself refuses a config whose
//! chain does not resolve, so a reply that answered holds one Codex accepted; a name the reply
//! defines no profile for is one of Codex's built-in profiles and ends the chain.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Map, Value};

use crate::config_read::{CodexConfigRead, read_codex_config, unreadable_config_reply};
use crate::lifecycle::naming::lockdown::read_config_server_names;
use crate::permission_level::CodexPathAccess;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::thread::permission_profiles::read_codex_settings_posture;

/// The config key that selects a permission profile.
pub(crate) const DEFAULT_PERMISSIONS_KEY: &str = "default_permissions";
/// The config key of the older sandbox mode, which Codex follows in place of the profiles where it
/// decides.
pub(crate) const SANDBOX_MODE_KEY: &str = "sandbox_mode";

/// Codex's built-in read-only profile.
pub(crate) const CODEX_READ_ONLY_PROFILE: &str = ":read-only";
/// Codex's built-in profile that writes inside the workspace.
pub(crate) const CODEX_WORKSPACE_PROFILE: &str = ":workspace";
/// Codex's built-in full-access profile, which runs with no sandbox.
pub(crate) const CODEX_FULL_ACCESS_PROFILE: &str = ":danger-full-access";

// The segments of an effective filesystem entry's dotted key.
const PERMISSIONS_KEY: &str = "permissions";
const FILESYSTEM_KEY: &str = "filesystem";

/// The sub-path of a scoped filesystem entry that names its path itself.
pub(crate) const SCOPED_ROOT_SUBPATH: &str = ".";

/// The permission members of Codex's effective config, read raw from its extra members: every
/// profile, `extends` unresolved; absent or `null` where the config sets none.
#[derive(Deserialize)]
pub(crate) struct CodexPermissionConfig {
    /// Every profile, by name.
    #[serde(default)]
    pub(crate) permissions: Option<BTreeMap<String, CodexPermissionProfile>>,
}

/// One permission profile as Codex serializes it, every member it does not set `null`.
#[derive(Deserialize)]
pub(crate) struct CodexPermissionProfile {
    /// The profile it is laid over.
    #[serde(default)]
    pub(crate) extends: Option<String>,
    /// Its filesystem table as Codex serializes it, left raw until the entries in force are
    /// resolved, so a read that needs only the chain never parses it.
    #[serde(default)]
    pub(crate) filesystem: Option<Value>,
}

/// A profile's filesystem table: one entry per path, beside the glob scan depth Codex keeps in the
/// same table.
#[derive(Deserialize)]
pub(crate) struct CodexFilesystemPermissions {
    // Named so the entries never read the depth as a path; nothing here uses it.
    #[serde(default, rename = "glob_scan_max_depth")]
    _glob_scan_max_depth: IgnoredAny,
    /// Each path's entry, by the path as the config writes it.
    #[serde(flatten)]
    pub(crate) entries: BTreeMap<String, CodexFilesystemAccess>,
}

/// One path's entry: an access word over the whole path, or access words by sub-path under it.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum CodexFilesystemAccess {
    /// Codex's access word (`read`, `write`, `deny`) for the path.
    Access(String),
    /// Codex's access word for each sub-path under the path.
    Scoped(BTreeMap<String, String>),
}

/// One filesystem entry in force for the selected profile: the path, the sub-path of a scoped one,
/// Codex's access word, and the profile of the chain that supplied it.
pub(crate) struct CodexFilesystemEntry {
    /// The profile whose own table holds the entry.
    pub(crate) profile: String,
    /// The path.
    pub(crate) path: String,
    /// The sub-path under the path, for a scoped entry.
    pub(crate) subpath: Option<String>,
    /// Codex's access word.
    pub(crate) access: String,
}

impl CodexFilesystemEntry {
    /// The entry as Codex names it: the path, the path alone for the sub-path `.`, and
    /// `<path>/<sub-path>` for any other sub-path.
    pub(crate) fn pattern(&self) -> String {
        match self.subpath.as_deref() {
            None | Some(SCOPED_ROOT_SUBPATH) => self.path.clone(),
            Some(subpath) => format!("{}/{subpath}", self.path),
        }
    }

    /// The dotted key a reply's `origins` names the entry's layer by, built from its segments.
    pub(crate) fn origin_key(&self) -> String {
        let mut segments = vec![
            PERMISSIONS_KEY,
            self.profile.as_str(),
            FILESYSTEM_KEY,
            self.path.as_str(),
        ];
        segments.extend(self.subpath.as_deref());
        segments.join(".")
    }
}

/// The chain of profiles a selected profile `extends` through, as [`walk_profile_chain`] walks it.
pub(crate) struct CodexProfileChain<'profiles> {
    /// Each profile of the chain the config defines, with its name, the selected one first.
    pub(crate) profiles: Vec<(&'profiles str, &'profiles CodexPermissionProfile)>,
    /// The built-in profile the chain ends on; `None` where it ends on a profile with no
    /// `extends`.
    pub(crate) built_in_root: Option<&'profiles str>,
}

// A path's entry as the chain folds it, each word kept with the profile that supplied it.
enum FoldedAccess {
    Access { word: String, profile: String },
    Scoped(BTreeMap<String, (String, String)>),
}

/// The chain from the profile `selected` up through each profile it `extends`, `selected` first,
/// as `profiles` defines them, and the name it stops on: the first name `profiles` defines no
/// profile for, one of Codex's built-in profiles (`selected` itself where `profiles` does not
/// define it), or `None` where the chain ends on a profile with no `extends`. Fails with
/// [`unreadable_config_reply`]'s failure where the chain meets a profile twice, which Codex never
/// answers.
pub(crate) fn walk_profile_chain<'profiles>(
    selected: &'profiles str,
    profiles: Option<&'profiles BTreeMap<String, CodexPermissionProfile>>,
) -> Result<CodexProfileChain<'profiles>, CodexError> {
    let mut chain: Vec<(&str, &CodexPermissionProfile)> = Vec::new();
    let mut next = Some(selected);
    while let Some((name, profile)) = next.and_then(|name| Some((name, profiles?.get(name)?))) {
        if chain.iter().any(|(met, _)| *met == name) {
            return Err(unreadable_config_reply());
        }
        chain.push((name, profile));
        next = profile.extends.as_deref();
    }
    Ok(CodexProfileChain {
        profiles: chain,
        built_in_root: next,
    })
}

/// The filesystem entries the config's own profiles set for the profile `selected`: the chain
/// [`walk_profile_chain`] walks, folded from the root parent down, each child's entry replacing its
/// parent's and two scoped entries merging sub-path by sub-path. A built-in parent's own entries
/// are left out: `:read-only` and `:workspace`, the two a profile may extend, only read or write,
/// so no deny in force is missed. No entry where `profiles` does not define `selected`. Fails as
/// [`walk_profile_chain`] fails, and with [`unreadable_config_reply`]'s failure where a filesystem
/// table of the chain does not read as Codex serializes one.
pub(crate) fn resolve_filesystem_entries(
    selected: &str,
    profiles: Option<&BTreeMap<String, CodexPermissionProfile>>,
) -> Result<Vec<CodexFilesystemEntry>, CodexError> {
    let chain = walk_profile_chain(selected, profiles)?.profiles;
    // Each filesystem table of the chain, the root parent's first.
    let mut tables = Vec::with_capacity(chain.len());
    for (name, profile) in chain.iter().rev() {
        if let Some(filesystem) = &profile.filesystem {
            let table = CodexFilesystemPermissions::deserialize(filesystem)
                .ok()
                .ok_or_else(unreadable_config_reply)?;
            tables.push((*name, table));
        }
    }
    let mut folded: BTreeMap<&str, FoldedAccess> = BTreeMap::new();
    for (name, filesystem) in &tables {
        for (path, access) in &filesystem.entries {
            let supplied = |word: &String| (word.clone(), (*name).to_owned());
            match (access, folded.get_mut(path.as_str())) {
                (CodexFilesystemAccess::Scoped(subpaths), Some(FoldedAccess::Scoped(held))) => {
                    held.extend(
                        subpaths
                            .iter()
                            .map(|(subpath, word)| (subpath.clone(), supplied(word))),
                    );
                }
                (CodexFilesystemAccess::Scoped(subpaths), _) => {
                    let scoped = subpaths
                        .iter()
                        .map(|(subpath, word)| (subpath.clone(), supplied(word)))
                        .collect();
                    folded.insert(path.as_str(), FoldedAccess::Scoped(scoped));
                }
                (CodexFilesystemAccess::Access(word), _) => {
                    let (word, supplier) = supplied(word);
                    folded.insert(
                        path.as_str(),
                        FoldedAccess::Access {
                            word,
                            profile: supplier,
                        },
                    );
                }
            }
        }
    }
    let mut entries = Vec::new();
    for (path, access) in folded {
        match access {
            FoldedAccess::Access { word, profile } => entries.push(CodexFilesystemEntry {
                profile,
                path: path.to_owned(),
                subpath: None,
                access: word,
            }),
            FoldedAccess::Scoped(subpaths) => {
                entries.extend(subpaths.into_iter().map(|(subpath, (word, profile))| {
                    CodexFilesystemEntry {
                        profile,
                        path: path.to_owned(),
                        subpath: Some(subpath),
                        access: word,
                    }
                }));
            }
        }
    }
    Ok(entries)
}

/// The permission members of a folder's settings, and the rest, whose tool servers the throwaway
/// conversation switches off.
#[derive(Deserialize)]
pub(crate) struct CodexPermissionValues {
    /// The permission members.
    #[serde(flatten)]
    pub(crate) permissions: CodexPermissionConfig,
    /// Every other member.
    #[serde(flatten)]
    pub(crate) rest: Map<String, Value>,
}

/// One folder's settings: its `config/read` reply, and the profile Codex reports active on a
/// conversation there, `None` where it runs Codex's older sandbox keys.
pub(crate) struct CodexFolderPermissions {
    /// The reply.
    pub(crate) reply: CodexConfigRead<CodexPermissionValues>,
    /// The profile Codex reports active.
    pub(crate) active_profile: Option<String>,
}

/// Codex's settings on `service`'s home for `folder`, and the profile it reports active on a
/// throwaway conversation there. Fails as the read or the conversation's start fails.
pub(crate) async fn read_codex_folder_permissions(
    service: &CodexService,
    folder: Option<&Path>,
) -> Result<CodexFolderPermissions, CodexError> {
    let reply: CodexConfigRead<CodexPermissionValues> =
        read_codex_config(&*service.connection()?, folder, false).await?;
    let server_names = read_config_server_names(&reply.config.rest);
    let posture = read_codex_settings_posture(service, folder, &server_names).await?;
    Ok(CodexFolderPermissions {
        reply,
        active_profile: posture.profile,
    })
}

/// The filesystem entries that deny in the profile Codex reports active in `folder`, as
/// [`resolve_filesystem_entries`] resolves them; none where Codex reports no profile active.
/// Fails as [`resolve_filesystem_entries`] fails.
pub(crate) fn resolve_active_denies(
    folder: &CodexFolderPermissions,
) -> Result<Vec<CodexFilesystemEntry>, CodexError> {
    let Some(active) = folder.active_profile.as_deref() else {
        return Ok(Vec::new());
    };
    let profiles = folder.reply.config.permissions.permissions.as_ref();
    let mut entries = resolve_filesystem_entries(active, profiles)?;
    entries.retain(|entry| entry.access == CodexPathAccess::Deny.as_str());
    Ok(entries)
}
