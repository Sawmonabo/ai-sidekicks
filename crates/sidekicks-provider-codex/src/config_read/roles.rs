//! Names Codex can load without a thread. Read the original conversation's layer
//! on its own disk, and return only role names and descriptions.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{MAX_FRAME_BYTES, other_data_folder};
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, contains_location, read_descriptor_path, real_path,
};
use sidekicks_provider::account::credential_home::{check_managed_home, home_path};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::native_helpers::AgentRoleFile;
use sidekicks_provider::wsl::{GuestHome, GuestTarget};
use sidekicks_std::file::bounded_read::{FileSnapshot, read_within_ceiling};
use sidekicks_std::missing_entry::MissingEntry;

use super::{CODEX_CONFIG_FILE_NAME, invalid_toml, read_account_config};
use crate::DESCRIPTOR;
use crate::account::auth_file::CODEX_AUTH_FILE_NAME;
use crate::lifecycle::{CodexDriver, internal};
use crate::mcp::sign_in::CODEX_CREDENTIALS_FILE;
use crate::plugins::accounts::Preferences;
use crate::service::registry::{personal_folder, switching_home};

/// The destination is always derived on the selected disk. Only a live distribution
/// launch keeps a separate directory identity for the switching home.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RoleHome {
    /// The local directory registered for a pinned payer.
    Account(ProviderAccountId, DirectoryIdentity),
    /// The daemon's own switching directory, independent of the payer's home.
    Switching(Option<DirectoryIdentity>),
}

/// The original binding's storage and, when present, the live guest's launch selection.
#[derive(PartialEq, Eq)]
pub(crate) struct RoleSelection {
    /// The session's own disk.
    pub(crate) place: Option<WslPlace>,
    /// The managed conversation home on that disk.
    pub(crate) source: RoleHome,
    /// Storage roots and personal folder kept from a guest launch.
    pub(crate) guest: Option<(Arc<GuestHome>, PathBuf)>,
}

impl CodexDriver {
    /// Read the original binding in the writer's own place, even at rest.
    /// A distribution without a pinned account's local folder has no such layer.
    pub(crate) async fn conversation_roles(
        &self,
        session: SessionId,
        account: &ProviderAccountId,
        writer: &RuntimeBindingId,
        user_home: PathBuf,
    ) -> Result<BTreeMap<String, String>, DriverError> {
        let Some(selection) = self.registry.role_home(session, account, writer).await? else {
            return Ok(BTreeMap::new());
        };
        let roles = if let Some(place) = &selection.place {
            let guest = self
                .registry
                .personal_guest(GuestTarget::Running(place))
                .await?;
            if let Some((original, personal)) = &selection.guest
                && (!original.shares_storage(&guest)
                    || guest.host_path(&personal_folder(&guest)) != *personal)
            {
                return Err(internal(changed()));
            }
            self.guest_agent_roles(&guest, selection.source.clone())
                .await?
        } else {
            let personal = self.registry.personal_home();
            let roles = read_roles(
                self.registry.data_folder(),
                selection.source.clone(),
                personal.clone(),
                user_home,
            )
            .await
            .map_err(internal)?;
            if personal != self.registry.personal_home() {
                return Err(internal(changed()));
            }
            roles
        };
        if self.registry.role_home(session, account, writer).await? != Some(selection) {
            return Err(internal(changed()));
        }
        Ok(roles)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("The planning session's role source changed.")]
struct RoleSourceChanged(#[source] Option<std::path::StripPrefixError>);

fn changed() -> io::Error {
    io::Error::other(RoleSourceChanged(None))
}

/// Inspect only the registered home, with the same directory and file checks on both hosts.
/// A missing config or agents directory is normal. A missing declared file is a read failure.
pub(crate) async fn read_roles(
    data: &Path,
    source: RoleHome,
    personal: PathBuf,
    user_home: PathBuf,
) -> io::Result<BTreeMap<String, String>> {
    let home = match &source {
        RoleHome::Account(account, _) => home_path(data, account),
        RoleHome::Switching(_) => switching_home(data),
    };
    let base = data.to_owned();
    let (held, identity) = read_within_ceiling(&home, move |home| {
        let expected = match source {
            RoleHome::Account(account, identity) => {
                if !check_managed_home(&base, &account, home, Some(&DESCRIPTOR))? {
                    return Err(changed());
                }
                Some(identity)
            }
            RoleHome::Switching(identity) => identity,
        };
        let held = HeldFolder::open_stored(&base, home)?;
        let identity = match expected {
            Some(identity) => identity,
            None => DirectoryIdentity::read(home)?,
        };
        held.require_identity(home, identity)?;
        Ok((held, identity))
    })
    .await?;
    let config = home.join(CODEX_CONFIG_FILE_NAME);
    let (held, file) = read_account_config(&config, held)
        .await
        .map_err(io::Error::other)?;
    let table = file.map_or_default(|file| file.table);
    let mut declarations = Preferences::declared_roles(&table, &home, &user_home)?;
    declarations.retain(|name, role| {
        !name.trim().is_empty()
            && role
                .description
                .as_deref()
                .is_none_or(|text| !text.trim().is_empty())
            && valid_nicknames(role.nickname_candidates.as_deref())
    });
    let personal_root = if declarations.values().any(|role| {
        role.config_file.as_deref().is_some_and(|path| {
            !Path::new(path).starts_with(&home) && Path::new(path).starts_with(&personal)
        })
    }) {
        Some(Preferences::selected_root(data, &personal).await?)
    } else {
        None
    };
    let data = data.to_owned();
    read_within_ceiling(&home, move |home| {
        held.require_identity(home, identity)?;
        let root = real_path(home)?;
        held.require_identity(&root, identity)?;
        if let Some(root) = &personal_root {
            // A profile selection does not authorize reading a whole login or
            // using that profile as a route into another managed home.
            let paired = other_data_folder(&data);
            for private in [Some(&user_home), Some(&data), paired.as_ref()]
                .into_iter()
                .flatten()
            {
                if contains_location(root, private)? {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
        }
        let mut roles = BTreeMap::new();
        let mut declared = BTreeSet::new();
        let mut remaining = MAX_FRAME_BYTES;
        for (mut name, role) in declarations {
            let mut description = role.description.map(|text| text.trim().to_owned());
            if let Some(path) = role.config_file {
                let path = Path::new(&path);
                let file = if let Ok(relative) = path.strip_prefix(home) {
                    let path = root.join(relative);
                    let file = read_file(&root, &path, &mut remaining)?;
                    declared.insert(path);
                    file
                } else if let Some(root) = &personal_root
                    && let Ok(relative) = path.strip_prefix(&personal)
                {
                    read_file(root, &root.join(relative), &mut remaining)?
                } else {
                    return Err(io::ErrorKind::PermissionDenied.into());
                };
                let Some(file) = file else {
                    continue;
                };
                if let Some(named) = file.name {
                    name = named;
                }
                description = file.description.or(description);
            }
            // An accepted declaration occupies the name before Codex checks the
            // merged description. A refused declaration reserves no name.
            roles.entry(name).or_insert(description);
        }
        for path in role_files(&root, &mut remaining)? {
            if declared.contains(&path) {
                continue;
            }
            if let Some(file) = read_file(&root, &path, &mut remaining)?
                && file.has_instructions
                && let Some(name) = file.name
            {
                roles.entry(name).or_insert(file.description);
            }
        }
        held.require_identity(home, identity)?;
        Ok(roles
            .into_iter()
            .filter_map(|(name, text)| text.map(|text| (name, text)))
            .collect())
    })
    .await
}

struct RoleMetadata {
    name: Option<String>,
    description: Option<String>,
    has_instructions: bool,
}

fn valid_nicknames(names: Option<&[String]>) -> bool {
    let Some(names) = names else {
        return true;
    };
    let mut seen = BTreeSet::new();
    !names.is_empty()
        && names.iter().map(|name| name.trim()).all(|name| {
            !name.is_empty()
                && name.chars().all(|letter| {
                    letter.is_ascii_alphanumeric() || matches!(letter, ' ' | '-' | '_')
                })
                && seen.insert(name)
        })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Nicknames {
    Names(Vec<String>),
    Malformed(serde::de::IgnoredAny),
}

fn read_file(base: &Path, path: &Path, remaining: &mut usize) -> io::Result<Option<RoleMetadata>> {
    // Explicit files have no extension requirement. Refuse private stores
    // before opening a file, and refuse aliases before reading any bytes.
    let relative = path
        .strip_prefix(base)
        .map_err(|error| io::Error::other(RoleSourceChanged(Some(error))))?;
    let first = relative.iter().next().ok_or_else(changed)?;
    if [
        CODEX_AUTH_FILE_NAME,
        CODEX_CREDENTIALS_FILE,
        CODEX_CONFIG_FILE_NAME,
        "secrets",
    ]
    .iter()
    .any(|name| first.eq_ignore_ascii_case(std::ffi::OsStr::new(name)))
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let folder = HeldFolder::open_stored(base, path.parent().ok_or_else(changed)?)?;
    let source = FileSnapshot::read_isolated_checked(&folder, path, *remaining, |file| {
        if read_descriptor_path(file)? != path {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(())
    })?
    .ok_or_else(changed)?;
    *remaining = remaining
        .checked_sub(source.bytes.len())
        .ok_or_else(changed)?;
    let text = std::str::from_utf8(&source.bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut role: AgentRoleFile<String, Option<String>, Nicknames> = toml_edit::de::from_str(text)
        .map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                invalid_toml(path, text, error.span()),
            )
        })?;
    match &role.nickname_candidates {
        None => {}
        Some(Nicknames::Names(names)) if valid_nicknames(Some(names)) => {}
        Some(_) => return Ok(None),
    }
    role.name = role
        .name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    if role
        .developer_instructions
        .as_deref()
        .is_some_and(|text| text.trim().is_empty())
    {
        return Ok(None);
    }
    role.description = role.description.map(|text| text.trim().to_owned());
    if role.description.as_deref() == Some("") {
        return Ok(None);
    }
    Ok(Some(RoleMetadata {
        name: role.name,
        description: role.description,
        has_instructions: role.developer_instructions.is_some(),
    }))
}

fn role_files(home: &Path, remaining: &mut usize) -> io::Result<BTreeSet<PathBuf>> {
    let mut files = BTreeSet::new();
    let root = home.join("agents");
    if root.symlink_metadata().none_if_missing()?.is_none() {
        return Ok(files);
    }
    let mut pending = vec![root];
    while let Some(path) = pending.pop() {
        let folder = HeldFolder::open_stored(home, &path)?;
        for name in folder.entry_names()? {
            let entry = path.join(name?);
            *remaining = remaining
                .checked_sub(entry.as_os_str().len())
                .ok_or(io::ErrorKind::InvalidData)?;
            let kind = entry.symlink_metadata()?.file_type();
            if kind.is_dir() {
                pending.push(entry);
            } else if entry
                .extension()
                .is_some_and(|ext| ext == DESCRIPTOR.agent_file_extension)
            {
                files.insert(entry);
            }
        }
    }
    Ok(files)
}
