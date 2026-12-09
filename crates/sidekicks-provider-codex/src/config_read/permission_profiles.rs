//! Codex's permission profiles as a `config/read` reply carries them: whether its enabled layers
//! select the profiles over the older sandbox keys, the selected profile's name and every profile
//! as Codex serializes it, and the filesystem entries in force for the selected profile once each
//! profile is laid over the one it `extends`. Codex itself refuses a config whose chain does not
//! resolve, so a reply that answered holds one Codex accepted; a name the reply defines no profile
//! for is one of Codex's built-in profiles and ends the chain.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::config_read::{CodexConfigLayer, unreadable_config_reply};
use crate::session::errors::CodexError;

/// The config key that selects a permission profile.
pub(crate) const DEFAULT_PERMISSIONS_KEY: &str = "default_permissions";
/// The config key of the older sandbox mode, which Codex follows in place of the profiles where it
/// decides.
pub(crate) const SANDBOX_MODE_KEY: &str = "sandbox_mode";

// The segments of an effective filesystem entry's dotted key.
const PERMISSIONS_KEY: &str = "permissions";
const FILESYSTEM_KEY: &str = "filesystem";

// The sub-path of a scoped filesystem entry that names its path itself.
const SCOPED_ROOT_SUBPATH: &str = ".";

/// The permission members of Codex's effective config, read raw from its extra members: the
/// selected profile's name and every profile, `extends` unresolved; either absent or `null` where
/// the config sets none.
#[derive(Deserialize)]
pub(crate) struct CodexPermissionConfig {
    /// The profile `default_permissions` selects.
    #[serde(default)]
    pub(crate) default_permissions: Option<String>,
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
    /// Its filesystem entries.
    #[serde(default)]
    pub(crate) filesystem: Option<CodexFilesystemPermissions>,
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

// A path's entry as the chain folds it, each word kept with the profile that supplied it.
enum FoldedAccess {
    Access { word: String, profile: String },
    Scoped(BTreeMap<String, (String, String)>),
}

/// Whether Codex's enabled `layers`, highest first as a reply lists them, select the permission
/// profiles: the highest enabled layer whose own config names `sandbox_mode` or
/// `default_permissions` decides, one naming `default_permissions` selecting them; `false` where
/// no enabled layer names either.
pub(crate) fn selects_permission_profiles(layers: &[CodexConfigLayer]) -> bool {
    layers
        .iter()
        .filter(|layer| layer.disabled_reason.is_none())
        .find(|layer| {
            layer.config.get(SANDBOX_MODE_KEY).is_some()
                || layer.config.get(DEFAULT_PERMISSIONS_KEY).is_some()
        })
        .is_some_and(|layer| layer.config.get(DEFAULT_PERMISSIONS_KEY).is_some())
}

/// The filesystem entries in force for the profile `selected`: the chain from it up through each
/// profile it `extends`, ended at a name `profiles` does not define, folded from the root parent
/// down, each child's entry replacing its parent's and two scoped entries merging sub-path by
/// sub-path. No entry where `profiles` does not define `selected`. Fails with
/// [`unreadable_config_reply`]'s failure where the chain meets a profile twice, which Codex never
/// answers.
pub(crate) fn resolve_filesystem_entries(
    selected: &str,
    profiles: Option<&BTreeMap<String, CodexPermissionProfile>>,
) -> Result<Vec<CodexFilesystemEntry>, CodexError> {
    let mut chain: Vec<(&str, &CodexPermissionProfile)> = Vec::new();
    let mut next = Some(selected);
    while let Some((name, profile)) = next.and_then(|name| Some((name, profiles?.get(name)?))) {
        if chain.iter().any(|(met, _)| *met == name) {
            return Err(unreadable_config_reply());
        }
        chain.push((name, profile));
        next = profile.extends.as_deref();
    }
    let mut folded: BTreeMap<&str, FoldedAccess> = BTreeMap::new();
    for (name, profile) in chain.iter().rev() {
        let Some(filesystem) = &profile.filesystem else {
            continue;
        };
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
