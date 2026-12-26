//! Linux trees cross the channel one file at a time. Only the guest resolves a Linux name,
//! including names a Windows folder could not represent.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{GuestFolders, InstalledRuntime, Operation};
use sidekicks_platforms::{DirectoryIdentity, VolumeId};
use sidekicks_provider::account::credential_home::StagedFolder;
use sidekicks_recovery::database_file::restore::RestoreChange;
use sidekicks_session::checkpoints::store::shadows::{VolumeFolder, VolumeFolderId};
use sidekicks_session::checkpoints::volume_folders::restored_clone_folder;
use sidekicks_workspace::managed::service::managed_workspaces_folder;

use super::roots::account_folder;
use crate::provider_table::descriptor_of;

mod accounts;
mod guest;
mod locations;
mod mirror;
mod restore;

pub(crate) use guest::serve;
pub(super) use mirror::backup;
pub(crate) use restore::Restore;

const CHUNK_BYTES: usize = 64 * 1024;

fn chunk_size(remaining: u64) -> usize {
    usize::try_from(remaining.min(CHUNK_BYTES as u64)).expect("a chunk fits in memory")
}

/// Operations addressed to the guest that owns these files.
#[derive(Serialize, Deserialize)]
pub(crate) struct Request(Work);

impl Operation for Request {
    const SERVICE: &'static str = "backup";
}

#[derive(Serialize, Deserialize)]
enum Work {
    Read {
        root: Root,
        volume: Option<VolumeFolder>,
        owner: Option<StagedFolder>,
    },
    Check(Root, Option<StagedFolder>),
    Stage(Target, u64),
    Change(Target, u64, RestoreChange),
}

// The host constructs this only after a guest preflight. The archive cannot
// supply the profile flag, a directory identity or a private slot.
#[derive(Clone, Serialize, Deserialize)]
struct Target {
    root: Root,
    storage: DirectoryIdentity,
    runtime: InstalledRuntime,
    owner: Option<StagedFolder>,
    profile: bool,
    missing_profile: bool,
}

impl Target {
    fn account(&self) -> Option<&ProviderAccountId> {
        match &self.root {
            Root::Conversations { account, .. } => account.as_ref(),
            Root::Workspaces | Root::Clones(..) => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Checked {
    storage: DirectoryIdentity,
    missing_profile: bool,
}

// An absent conversation tree under a known account can be pruned. A
// missing account itself has no authority to discard an earlier copy.
#[derive(Serialize, Deserialize)]
enum BackupSource {
    Present,
    Missing,
    OwnerMissing,
}

// A backup may only target a known workspace, conversation folder or session's clone store.
// In particular the archive never chooses an arbitrary path in a credential home.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
enum Root {
    Workspaces,
    Conversations {
        provider: String,
        account: Option<ProviderAccountId>,
        components: Vec<String>,
    },
    Clones(SessionId, VolumeId, VolumeFolderId),
}

impl Root {
    fn clones(row: &VolumeFolder) -> Self {
        Self::Clones(row.session_id, row.volume_id.clone(), row.folder_id)
    }

    fn storage<'a>(&self, folders: &'a GuestFolders) -> &'a Path {
        match self {
            Self::Clones(..) => &folders.mounted_data,
            Self::Workspaces | Self::Conversations { .. } => &folders.data,
        }
    }

    fn resolve(&self, folders: &GuestFolders) -> io::Result<PathBuf> {
        let invalid = || io::Error::other("the backup names an unknown distribution folder");
        match self {
            Self::Workspaces => Ok(managed_workspaces_folder(
                folders.data.parent().ok_or_else(invalid)?,
            )),
            Self::Conversations {
                provider,
                account,
                components,
            } => {
                let descriptor = descriptor_of(provider).ok_or_else(invalid)?;
                let mut folder = match account {
                    Some(account) => account_folder(&folders.data, account).ok_or_else(invalid)?,
                    None => folders
                        .data
                        .join(descriptor.switching_home_folder.ok_or_else(invalid)?),
                };
                let parts = descriptor
                    .account_home_conversation_folders
                    .iter()
                    .find(|parts| {
                        !parts.is_empty()
                            && parts
                                .iter()
                                .copied()
                                .eq(components.iter().map(String::as_str))
                    })
                    .ok_or_else(invalid)?;
                folder.extend(parts.iter().copied());
                Ok(folder)
            }
            Self::Clones(session, volume, folder_id) => Ok(restored_clone_folder(
                &folders.mounted_data,
                session,
                volume,
                *folder_id,
            )),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    relative: String,
    // None is a directory, including an empty directory.
    size: Option<u64>,
    mode: u32,
    modified: SystemTime,
}
