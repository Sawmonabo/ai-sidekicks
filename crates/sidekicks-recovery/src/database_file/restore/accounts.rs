//! A backup carries conversations and directory identities, never sign-in files.
//! Keep the exact local profile, or prepare a new empty one on the destination
//! disk. Only the restore journal can publish or take that empty folder back.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, create_new_private_folder, flush_folder,
    rename_without_replacing,
};
use sidekicks_provider::account::credential_home::marks::is_minted_id;
use sidekicks_provider::account::credential_home::{
    ACCOUNT_HOMES_FOLDER_NAME, CredentialHome, CredentialHomeIdentity, HomePresence, home_path,
};
use sidekicks_provider::account::homes::AccountHome;
use sidekicks_provider::account::resolver::credential_home_folders;
use sidekicks_provider::driver::{ProviderDescriptor, descriptor_in};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::check_restore_destination;
use super::selection::Plan;
use super::transaction::{RestoreFiles, check_mounts, check_restore_path, restore_staging_folder};

/// One registration in the private database. Paths come only from the account
/// registry and the local provider descriptor, including after a restart.
#[derive(Clone, Serialize, Deserialize)]
pub struct RestoreAccount {
    id: ProviderAccountId,
    provider: ProviderId,
    pair: CredentialHomeIdentity,
    placement: Placement,
    mirrored: bool,
}

#[derive(Clone, Serialize, Deserialize)]
enum Placement {
    // The local owner of the configuration and any distinct store.
    Keep,
    // Only the original configuration remains. Sign-in may rebuild the store.
    ConfigurationOnly,
    // This restore owns an empty staged configuration with its own identity.
    Create(Box<Plan>),
}

/// A journal record bound to its local descriptor and data folder.
#[derive(Clone)]
pub(super) struct Destination {
    account: RestoreAccount,
    descriptor: &'static ProviderDescriptor,
    data: PathBuf,
}

/// Pins the configuration and any distinct credential directory across
/// asynchronous guest work. Compare the held entries again before committing.
pub(super) struct HeldProfile {
    owner: Destination,
    profile: HeldFolder,
    store: Option<HeldFolder>,
}

impl HeldProfile {
    pub(super) fn check(&self) -> io::Result<()> {
        self.owner.check()?;
        let path = self.owner.home();
        self.profile.require_named_entry(&path)?;
        if let Some(store) = &self.store {
            store.require_named_entry(&store_folder(&path, self.owner.descriptor))?;
        }
        Ok(())
    }
}

/// A non-account destination or a conversation tree scoped to this generation.
pub(super) enum MirrorDestination {
    /// This root follows the ordinary mirror rules.
    Other,
    /// This account owns the destination.
    Account(Box<Destination>),
    /// The mirror also contains files for an account outside this generation.
    Unrelated,
}

impl RestoreAccount {
    /// Bind a staged registration to its destination without changing live files.
    /// A retained removed profile can own conversations but has no registry row.
    pub fn prepare(
        store: &Connection,
        data: &Path,
        descriptor: &'static ProviderDescriptor,
        owner: &AccountHome,
        mirrored: bool,
        registered: bool,
    ) -> io::Result<Self> {
        let id = ProviderAccountId::new(owner.account_id.clone())
            .filter(is_minted_id)
            .ok_or(io::ErrorKind::InvalidData)?;
        let path = home_path(data, &id);
        if owner.provider != descriptor.id || owner.home.as_os_str() != path.as_os_str() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        check_restore_path(data, &path)?;
        let selected = owner.credential_home();
        let (pair, placement) = match selected.presence(data, &id, Some(descriptor))? {
            HomePresence::Complete => (selected.identity()?, Placement::Keep),
            HomePresence::ConfigurationOnly => (selected.identity()?, Placement::ConfigurationOnly),
            HomePresence::Missing if !registered => return Err(io::ErrorKind::NotFound.into()),
            HomePresence::Missing => {
                let selected = Plan::read(data, &path)?;
                if selected.original.is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                let stage = staged_home(data, &id);
                check_restore_path(data, &stage)?;
                create_new_private_folder(&stage)?;
                let credentials = store_folder(&stage, descriptor);
                if credentials != stage {
                    create_new_private_folder(&credentials)?;
                    flush_folder(&credentials)?;
                }
                flush_folder(&stage)?;
                flush_folder(stage.parent().expect("the staged home has a parent"))?;
                (
                    CredentialHomeIdentity::read(&stage, &credentials)?,
                    Placement::Create(Box::new(selected)),
                )
            }
        };
        if registered {
            let written = store
                .execute(
                    "UPDATE provider_accounts SET credential_home_identity = ?1
                     WHERE account_id = ?2 AND provider = ?3 AND credential_home_path = ?4",
                    (
                        pair.to_stored()?,
                        id.as_str(),
                        descriptor.id,
                        path.to_str().ok_or(io::ErrorKind::InvalidData)?,
                    ),
                )
                .map_err(io::Error::other)?;
            if written != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(Self {
            id,
            provider: descriptor.provider_id(),
            pair,
            placement,
            mirrored,
        })
    }

    /// Record the exact parent selected or created by this restore before the
    /// journal authorizes the first move. All fresh accounts share that parent.
    pub(super) fn prepare_parent(
        &mut self,
        data: &Path,
        created: &mut BTreeMap<PathBuf, DirectoryIdentity>,
    ) -> io::Result<()> {
        if let Placement::Create(plan) = &mut self.placement {
            let path = home_path(data, &self.id);
            if let Some(bound) = plan.prepare_parent(data, &path, created)? {
                **plan = bound;
            }
            plan.require(data, &path)?;
            created.insert(path, self.pair.configuration());
        }
        Ok(())
    }
}

impl Destination {
    /// Re-derive every journal location from the local provider list.
    pub(super) fn select<F: RestoreFiles>(
        data: &Path,
        accounts: &[RestoreAccount],
    ) -> io::Result<HashMap<PathBuf, Self>> {
        let mut homes = HashMap::with_capacity(accounts.len());
        for account in accounts {
            let descriptor = descriptor_in(F::PROVIDERS, account.provider.as_str())
                .ok_or(io::ErrorKind::InvalidData)?;
            let selection = Self {
                account: account.clone(),
                descriptor,
                data: data.to_owned(),
            };
            if !is_minted_id(&account.id) || homes.insert(selection.home(), selection).is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        Ok(homes)
    }

    /// The shared mirror may be newer than the selected backup. It cannot
    /// create an extra account or write another provider's files.
    pub(super) fn for_mirror(
        data: &Path,
        homes: &HashMap<PathBuf, Self>,
        target: &Path,
    ) -> io::Result<MirrorDestination> {
        let root = data.join(ACCOUNT_HOMES_FOLDER_NAME);
        let Ok(relative) = target.strip_prefix(&root) else {
            return Ok(MirrorDestination::Other);
        };
        let id = relative.iter().next().ok_or(io::ErrorKind::InvalidData)?;
        let path = root.join(id);
        let Some(owner) = homes.get(&path) else {
            return Ok(MirrorDestination::Unrelated);
        };
        if !owner.account.mirrored {
            return Ok(MirrorDestination::Unrelated);
        }
        let folders = owner.descriptor.account_home_conversation_folders;
        if !folders.iter().any(|parts| {
            !parts.is_empty() && path.join(parts.iter().copied().collect::<PathBuf>()) == target
        }) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(MirrorDestination::Account(Box::new(owner.clone())))
    }

    /// Probe the selected tree only after verifying its registration. For a
    /// fresh account the live directory must not have been created yet.
    pub(super) fn preflight(&self) -> io::Result<()> {
        if let Placement::Create(plan) = &self.account.placement {
            let home = self.home();
            plan.require(&self.data, &home)?;
            check_restore_destination(&self.data, &home, true)
        } else {
            self.check()
        }
    }

    fn home(&self) -> PathBuf {
        home_path(&self.data, &self.account.id)
    }

    /// Verify the whole local selection immediately before a mirrored child
    /// moves and before the restored database commits.
    pub(super) fn check(&self) -> io::Result<()> {
        let path = self.home();
        check_restore_path(&self.data, &path)?;
        let expected = match &self.account.placement {
            Placement::ConfigurationOnly => HomePresence::ConfigurationOnly,
            Placement::Keep => HomePresence::Complete,
            Placement::Create(plan) => {
                plan.require_parent(&path)?;
                HomePresence::Complete
            }
        };
        let home = CredentialHome::from_stored(path, Some(self.account.pair));
        if home.presence(&self.data, &self.account.id, Some(self.descriptor))? != expected {
            return Err(io::Error::other("the account changed during restore"));
        }
        Ok(())
    }

    pub(super) fn hold(&self) -> io::Result<HeldProfile> {
        self.check()?;
        let path = self.home();
        let store = store_folder(&path, self.descriptor);
        let separate =
            path != store && !matches!(self.account.placement, Placement::ConfigurationOnly);
        let held = HeldProfile {
            owner: self.clone(),
            profile: HeldFolder::open(&path)?,
            store: separate.then(|| HeldFolder::open(&store)).transpose()?,
        };
        held.check()?;
        Ok(held)
    }

    /// Place an empty profile before its conversations. A competing creator
    /// keeps the name and this restore rolls back.
    pub(super) fn publish(&self) -> io::Result<HeldProfile> {
        if let Placement::Create(plan) = &self.account.placement {
            let stage = staged_home(&self.data, &self.account.id);
            let home = self.home();
            let parent = home.parent().expect("the account has a parent");
            let held_parent = HeldFolder::open(parent)?;
            plan.require(&self.data, &home)?;
            check_mounts(parent)?;
            let held = self.empty_folder(&stage)?;
            held_parent.require_named_entry(parent)?;
            rename_without_replacing(&stage, &home)?;
            held_parent.require_named_entry(parent)?;
            held.require_named_entry(&home)?;
            flush_folder(parent)?;
            flush_folder(stage.parent().expect("the staged home has a parent"))?;
        }
        self.hold()
    }

    /// Whether a fresh account is still in staging, or already back there on retry.
    pub(super) fn is_unpublished(&self) -> io::Result<bool> {
        if !matches!(self.account.placement, Placement::Create(_)) {
            return Ok(false);
        }
        let stage = staged_home(&self.data, &self.account.id);
        check_restore_path(&self.data, &stage)?;
        if fs::symlink_metadata(&stage).none_if_missing()?.is_none() {
            return Ok(false);
        }
        self.empty_folder(&stage)?;
        Ok(true)
    }

    /// Only an unpublished empty account, never an unrelated replacement, may
    /// be discarded from this restoration's private directory.
    pub(super) fn check_staged(&self, committed: bool) -> io::Result<()> {
        if matches!(self.account.placement, Placement::Create(_))
            && self.is_unpublished()? == committed
        {
            return Err(io::Error::other(
                "the staged account changed during restore",
            ));
        }
        Ok(())
    }

    /// Rollback follows the mirrored children. Never move or remove a later
    /// occupant, or a once-empty directory to which someone added their own data.
    pub(super) fn rollback(&self) -> io::Result<()> {
        if !matches!(self.account.placement, Placement::Create(_)) || self.is_unpublished()? {
            return Ok(());
        }
        let stage = staged_home(&self.data, &self.account.id);
        let home = self.home();
        self.check()?;
        let held = self.empty_folder(&home)?;
        rename_without_replacing(&home, &stage)?;
        held.require_named_entry(&stage)?;
        flush_folder(home.parent().expect("the account has a parent"))?;
        flush_folder(stage.parent().expect("the staged home has a parent"))
    }

    fn empty_folder(&self, path: &Path) -> io::Result<HeldFolder> {
        let store = store_folder(path, self.descriptor);
        check_restore_path(&self.data, &store)?;
        check_mounts(path)?;
        let held = HeldFolder::open(path)?;
        if CredentialHomeIdentity::read(path, &store)? != self.account.pair {
            return Err(io::ErrorKind::InvalidData.into());
        }
        for entry in fs::read_dir(path)? {
            if entry?.path() != store || fs::read_dir(&store)?.next().transpose()?.is_some() {
                return Err(io::ErrorKind::DirectoryNotEmpty.into());
            }
        }
        held.require_named_entry(path)?;
        Ok(held)
    }
}

fn staged_home(data: &Path, id: &ProviderAccountId) -> PathBuf {
    restore_staging_folder(data).join(format!("account-{}", id.as_str()))
}

fn store_folder(home: &Path, descriptor: &ProviderDescriptor) -> PathBuf {
    let location = CredentialHome::from_stored(home.to_owned(), None);
    credential_home_folders(Some(descriptor), &location).credential_store_folder
}
