//! The marks the daemon keeps beside the homes, never inside one: a file named for the account in
//! a daemon-owned folder, naming its provider, home identity and state. A new account
//! carries its minted mark from its mint until a row takes it, which lets a start sign out and
//! remove a home a stop left with no row. A removed mark keeps a home out of that sweep
//! even if the minted mark survived. It also tells erase which homes to sign out.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, RegularFileChange, RegularFileOpen, ReplacementMode,
    check_mount_path, create_missing_private_folders, is_regular_write_stage, open_regular_file,
    real_path,
};
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::identity::HomePresence;
use super::provision::StagedFolder;
use super::{
    CredentialHome, CredentialHomeIdentity, account_homes_folder, check_managed_home, has_folder,
    home_path,
};
use crate::account::registry::HomePlacements;
use crate::driver::ProviderDescriptor;

/// The random bytes of a minted account id, written as hexadecimal.
pub(in crate::account) const ACCOUNT_ID_BYTES: usize = 16;

// Include the bounded names of distributions that hold retained conversations.
const MAX_MARK_BYTES: usize = 1024 * 1024;

/// The folder of minted marks under the data folder, one file per minted account.
pub const MINTED_MARKS_FOLDER_NAME: &str = "minted-accounts";

/// The folder of removed marks under the data folder, one file per removed account.
pub const REMOVED_MARKS_FOLDER_NAME: &str = "removed-accounts";

// Keep the account in the record too. Moving a mark cannot transfer authorization
// to a different account, even if someone moves the original folder with it.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Record {
    account: ProviderAccountId,
    provider: ProviderId,
    distribution_homes: HomePlacements,
    previous: Option<CredentialHomeIdentity>,
    state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum State {
    // Only the service has used this folder. Cleanup cannot launch the provider.
    Publishing(StagedFolder),
    // Keep the original accounts folder when a store stage names the home as its parent.
    Preparing(DirectoryIdentity, DirectoryIdentity),
    Installing(StagedFolder, DirectoryIdentity),
    Minted(CredentialHomeIdentity, DirectoryIdentity),
    // The provider has been released. Only deletion of these original folders remains.
    Cleaning(CredentialHomeIdentity, DirectoryIdentity),
    Removed(Option<CredentialHomeIdentity>),
}

/// A marked account and the folder the mark names. During a new sign-in the
/// original folder stays open even while waiting for the provider.
#[derive(Clone)]
pub struct MarkedHome {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// The provider the mark names.
    pub provider: ProviderId,
    /// The account's location in the service data folder.
    pub home: CredentialHome,
    /// Local conversation homes of a removed account, never sign-in authority.
    pub(in crate::account) distribution_homes: HomePlacements,
    previous: Option<CredentialHomeIdentity>,
    state: State,
    held: Option<Arc<HeldFolder>>,
    // Only abandonment requires absence before the mark can be cleared.
    pub(super) cleanup_parent: Option<Arc<HeldFolder>>,
}

impl State {
    fn identity(self) -> Option<CredentialHomeIdentity> {
        match self {
            Self::Publishing(_) | Self::Preparing(..) | Self::Installing(..) => None,
            Self::Minted(identity, _) | Self::Cleaning(identity, _) => Some(identity),
            Self::Removed(identity) => identity,
        }
    }
}

impl Record {
    // A permanent removal can supersede only a completed mint of this exact home.
    fn check_removal(&self, removed: &Self) -> io::Result<()> {
        let State::Minted(identity, _) = self.state else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if self.account != removed.account
            || self.provider != removed.provider
            || removed.state != State::Removed(Some(identity))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

impl std::fmt::Debug for MarkedHome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MarkedHome")
            .field("account_id", &self.account_id)
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl MarkedHome {
    /// The original parent of a pending home, preserved across every provisioning step.
    pub(super) fn accounts_folder(&self) -> Option<DirectoryIdentity> {
        match self.state {
            State::Publishing(stage) => Some(stage.parent),
            State::Preparing(_, accounts)
            | State::Installing(_, accounts)
            | State::Minted(_, accounts)
            | State::Cleaning(_, accounts) => Some(accounts),
            State::Removed(_) => None,
        }
    }

    /// Record a new configuration before giving it its final name. When only
    /// the store is missing, the registered configuration stays in place.
    pub(super) fn begin(
        data: &Path,
        account: &ProviderAccountId,
        provider: &ProviderId,
        home: CredentialHome,
        previous: Option<CredentialHomeIdentity>,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<(Self, Arc<HeldFolder>)> {
        let (mut marked, held) = Self::stage(data, account, provider, home, previous, descriptor)?;
        if let State::Publishing(stage) = marked.state {
            marked.require_mint(data, descriptor)?;
            stage.publish(marked.home.path(), &held)?;
            let before = marked.state;
            marked.state = State::Preparing(stage.entry, stage.parent);
            write_mark(data, &marked, Some(&before), descriptor)?;
        }
        Ok((marked, held))
    }

    fn stage(
        data: &Path,
        account: &ProviderAccountId,
        provider: &ProviderId,
        mut home: CredentialHome,
        previous: Option<CredentialHomeIdentity>,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<(Self, Arc<HeldFolder>)> {
        let (state, held) = match home.1.take() {
            Some(original) if Some(original) == previous => {
                let accounts = DirectoryIdentity::read(&account_homes_folder(data))?;
                let held = HeldFolder::open(home.path())?;
                (State::Preparing(original.home, accounts), held)
            }
            Some(_) => return Err(io::ErrorKind::InvalidData.into()),
            None => {
                let (stage, held) = StagedFolder::create(home.path(), None)?;
                (State::Publishing(stage), held)
            }
        };
        let held = Arc::new(held);
        let marked = Self {
            account_id: account.clone(),
            provider: provider.clone(),
            home,
            distribution_homes: HomePlacements::default(),
            previous,
            state,
            held: Some(Arc::clone(&held)),
            cleanup_parent: None,
        };
        if let Err(error) = write_mark(data, &marked, None, descriptor) {
            if let State::Publishing(stage) = state
                && let Err(cleanup) = stage.retire(marked.home.path())
            {
                tracing::warn!(
                    error = &cleanup as &(dyn std::error::Error + 'static),
                    "an unmarked account directory could not be released"
                );
            }
            return Err(error);
        }
        Ok((marked, held))
    }

    /// The guest carries a new directory through a disconnected reply using
    /// its original mint mark. Only native registration retires that proof.
    pub(super) fn guest_selection(
        data: &Path,
        account: &ProviderAccountId,
        provider: &ProviderId,
        registered: Option<StagedFolder>,
    ) -> io::Result<StagedFolder> {
        let path = home_path(data, account);
        let marked = match (pending_mint(data, account)?, registered) {
            (Some(marked), _) => marked,
            (None, Some(selected)) => {
                super::verify_guest_home(data, account, selected)?;
                return Ok(selected);
            }
            (None, None) => {
                let home = CredentialHome(path, None);
                Self::stage(data, account, provider, home, None, None)?.0
            }
        };
        let State::Publishing(selected) = marked.state else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        if marked.provider != *provider
            || marked.previous.is_some()
            || registered.is_some_and(|expected| expected != selected)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        marked.require_mint(data, None)?;
        if registered.is_some() {
            super::verify_guest_home(data, account, selected)?;
            clear_minted_mark(data, &marked)?;
        }
        Ok(selected)
    }

    /// Bind a distinct store to its own identity before publishing its name.
    /// Only a completed pair may be handed to a provider.
    pub(super) fn finish(
        &mut self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<()> {
        let State::Preparing(root, accounts) = self.state else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        self.require_mint(data, descriptor)?;
        let identity = if let Some(target) = self.home.separate_store(descriptor) {
            let (stage, held) = StagedFolder::create(&target, Some(root))?;
            let previous = self.state;
            self.state = State::Installing(stage, accounts);
            write_mark(data, self, Some(&previous), descriptor)?;
            self.require_mint(data, descriptor)?;
            stage.publish(&target, &held)?;
            self.require_mint(data, descriptor)?;
            CredentialHomeIdentity {
                home: root,
                store: Some(stage.entry),
            }
        } else {
            self.home.furnished(descriptor)?
        };
        if identity.home != root {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let previous = self.state;
        self.home.1 = Some(identity);
        self.state = State::Minted(identity, accounts);
        write_mark(data, self, Some(&previous), descriptor)
    }

    fn store(&self, descriptor: Option<&ProviderDescriptor>) -> io::Result<std::path::PathBuf> {
        self.home
            .separate_store(descriptor)
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    /// After release, persist the cleanup decision before deleting either folder. An
    /// interrupted cleanup can resume without another provider launch. Return the exact
    /// record the caller may clear once both folders are gone.
    pub(super) fn retire_unadmitted(
        mut self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
        held: &Arc<HeldFolder>,
    ) -> io::Result<Self> {
        if self.previous.is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.held = Some(Arc::clone(held));
        self.prepare_cleanup(data)?;
        if let State::Minted(identity, accounts) = self.state {
            let previous = self.state;
            self.state = State::Cleaning(identity, accounts);
            write_mark(data, &self, Some(&previous), descriptor)?;
        }
        if matches!(self.state, State::Cleaning(..)) {
            self.remove_home(data, descriptor, held)?;
        } else {
            self.retire_preparation(data, descriptor, held)?;
        }
        self.held = None;
        Ok(self)
    }

    // A separate store owns a distinct identity. Never let the recursive walk of
    // the configuration remove a replacement that appears at the store's name.
    fn remove_home(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
        held: &HeldFolder,
    ) -> io::Result<()> {
        self.require_mint(data, descriptor)?;
        let home = self.home.path();
        let store = self.home.separate_store(descriptor);
        let reserved = if let Some(path) = &store {
            if path.parent() != Some(home) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let name = path.file_name().ok_or(io::ErrorKind::InvalidData)?;
            if has_folder(path)? {
                let State::Cleaning(identity, _) = self.state else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                let expected = identity.store.ok_or(io::ErrorKind::InvalidData)?;
                if expected.is_ambiguous() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let child = HeldFolder::open(path)?;
                self.require_mint(data, descriptor)?;
                held.require_named_entry(home)?;
                child.require_identity(path, expected)?;
                child.remove_tree(path, None)?;
                drop(child);
                self.require_mint(data, descriptor)?;
            }
            Some(name)
        } else {
            None
        };
        held.remove_tree(home, reserved)
    }

    /// A pending store repair owns only its new store. Never remove the retained
    /// configuration folder, its conversations or the previous sign-in's settings.
    pub(in crate::account) fn retire_preparation(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
        held: &HeldFolder,
    ) -> io::Result<()> {
        self.require_mint(data, descriptor)?;
        let root = match self.state {
            State::Publishing(stage) => return stage.retire(self.home.path()),
            State::Preparing(root, _) => root,
            State::Installing(stage, _) => {
                stage.retire(&self.store(descriptor)?)?;
                stage.parent
            }
            State::Minted(..) | State::Cleaning(..) | State::Removed(_) => {
                return Err(io::ErrorKind::InvalidData.into());
            }
        };
        if self.previous.is_some_and(|previous| previous.home == root) {
            return Ok(());
        }
        self.remove_home(data, descriptor, held)
    }

    /// A live setup requires the original folder at every effect.
    pub(super) fn require_mint(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<()> {
        self.check_minted(data, descriptor)?
            .map(drop)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn record(&self) -> Record {
        Record {
            account: self.account_id.clone(),
            provider: self.provider.clone(),
            distribution_homes: self.distribution_homes.clone(),
            previous: self.previous,
            state: self.state,
        }
    }

    /// An explicit account change may rebuild an absent home. Only that same
    /// registration may take the new identity if the write was interrupted.
    pub fn replaces(&self) -> Option<CredentialHomeIdentity> {
        self.previous
    }

    /// The exact local conversation directory retained in this distribution.
    /// An absent placement cannot authorize opening a new home.
    pub fn retained_folder(&self, place: &WslPlace) -> io::Result<StagedFolder> {
        if !matches!(self.state, State::Removed(Some(_))) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.distribution_homes
            .selection(place)
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// Require the same removal record and the native home held when it was selected.
    /// Blocks on disk. Fails if either has changed or disappeared.
    pub fn verify_removed(&self, data: &Path, descriptor: &ProviderDescriptor) -> io::Result<()> {
        if self.provider != descriptor.provider_id()
            || self.held.is_none()
            || read_mark(data, REMOVED_MARKS_FOLDER_NAME, &self.account_id)? != Some(self.record())
            || self.hold(data, Some(descriptor))?.is_none()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// Whether the provider might still need to sign out of this folder.
    pub(in crate::account) fn needs_sign_out(&self) -> bool {
        matches!(self.state, State::Minted(..) | State::Removed(_))
    }

    /// Hold the selected directory, checking the original name and disk evidence.
    /// A missing home has no hold. A replaced or ambiguous home fails closed.
    pub(in crate::account) fn hold(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<Option<Arc<HeldFolder>>> {
        let path = self.home.path();
        let present = check_managed_home(data, &self.account_id, path, descriptor)?;
        self.check_parent(data)?;
        if let State::Publishing(stage) = self.state {
            return stage
                .locate(path)?
                .map(|selected| self.pin(&selected, stage.entry))
                .transpose();
        }
        if !present {
            return Ok(None);
        }
        let expected = match self.state {
            State::Preparing(identity, _) => {
                if let Some(store) = self.home.separate_store(descriptor)
                    && has_folder(&store)?
                {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                identity
            }
            State::Installing(stage, _) => {
                let _location = stage.locate(&self.store(descriptor)?)?;
                stage.parent
            }
            State::Minted(identity, _)
            | State::Cleaning(identity, _)
            | State::Removed(Some(identity)) => {
                match self.home.presence(data, &self.account_id, descriptor)? {
                    HomePresence::Complete => {}
                    HomePresence::Missing => return Ok(None),
                    HomePresence::ConfigurationOnly => {
                        if matches!(self.state, State::Removed(_)) {
                            return Ok(None);
                        }
                        if !matches!(self.state, State::Cleaning(..)) {
                            return Err(io::ErrorKind::NotFound.into());
                        }
                    }
                }
                identity.home
            }
            State::Removed(None) | State::Publishing(_) => {
                return Err(io::ErrorKind::InvalidData.into());
            }
        };
        self.pin(path, expected).map(Some)
    }

    fn pin(&self, path: &Path, expected: DirectoryIdentity) -> io::Result<Arc<HeldFolder>> {
        let held = match &self.held {
            Some(held) => Arc::clone(held),
            None if expected.is_ambiguous() => return Err(io::ErrorKind::InvalidData.into()),
            None => Arc::new(HeldFolder::open(path)?),
        };
        held.require_identity(path, expected)?;
        Ok(held)
    }

    /// Where both records survived a stop, they must describe the same home.
    pub(in crate::account) fn check_retained(&self, data: &Path) -> io::Result<()> {
        if !matches!(self.state, State::Removed(_))
            && let Some(removed) = read_mark(data, REMOVED_MARKS_FOLDER_NAME, &self.account_id)?
        {
            self.record().check_removal(&removed)?;
        }
        Ok(())
    }

    /// Verify a live sign-in or recovery against the same mark and account.
    pub(in crate::account) fn check_minted(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<Option<Arc<HeldFolder>>> {
        self.require_record(data)?;
        self.hold(data, descriptor)
    }

    /// An existing registration can reconcile the original configuration when
    /// its store later disappeared. This cannot authorize a provider launch.
    pub(in crate::account) fn check_recovery(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<Option<Arc<HeldFolder>>> {
        self.require_record(data)?;
        if matches!(self.state, State::Cleaning(..)) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let State::Minted(pair, _) = self.state
            && self.home.presence(data, &self.account_id, descriptor)?
                == HomePresence::ConfigurationOnly
        {
            self.check_parent(data)?;
            return self.pin(self.home.path(), pair.home).map(Some);
        }
        self.hold(data, descriptor)
    }

    fn require_record(&self, data: &Path) -> io::Result<()> {
        if has_removed_mark(data, &self.account_id)?
            || read_mark(data, MINTED_MARKS_FOLDER_NAME, &self.account_id)? != Some(self.record())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }
}

/// Mark a furnished home whose admission did not clear its mark. Fails if
/// the home cannot be identified or the mark belongs to another account.
#[cfg(any(test, feature = "test-support"))]
pub fn mark_minted(
    data: &Path,
    account: &ProviderAccountId,
    provider: &ProviderId,
    descriptor: Option<&ProviderDescriptor>,
) -> io::Result<()> {
    let mut home = CredentialHome(home_path(data, account), None);
    let accounts = DirectoryIdentity::read(&account_homes_folder(data))?;
    let held = Arc::new(HeldFolder::open(home.path())?);
    let identity = home.furnished(descriptor)?;
    home.1 = Some(identity);
    let marked = MarkedHome {
        account_id: account.clone(),
        provider: provider.clone(),
        home,
        distribution_homes: HomePlacements::default(),
        previous: None,
        state: State::Minted(identity, accounts),
        held: Some(held),
        cleanup_parent: None,
    };
    write_mark(data, &marked, None, descriptor)
}

/// Mark a removed account before its row goes. Preserve the registered identity
/// even if the folder or store disappeared. A later occupant cannot inherit it.
pub fn mark_removed(
    data: &Path,
    account: &ProviderAccountId,
    provider: &ProviderId,
    descriptor: Option<&ProviderDescriptor>,
    home: CredentialHome,
    distribution_homes: HomePlacements,
) -> io::Result<()> {
    let present = home.presence(data, account, descriptor)? == HomePresence::Complete;
    let held = present
        .then(|| HeldFolder::open(home.path()))
        .transpose()?
        .map(Arc::new);
    // Keep the registered identity through a disappearance and all removal
    // retries. A new occupant can never inherit the removed account.
    let identity = home.1;
    let marked = MarkedHome {
        account_id: account.clone(),
        provider: provider.clone(),
        home,
        distribution_homes,
        previous: None,
        state: State::Removed(identity),
        held,
        cleanup_parent: None,
    };
    write_mark(data, &marked, None, descriptor)?;
    // An interrupted admission can leave its original minted record. Only
    // the same provider's removal of the same directory supersedes it.
    if let Some(record) = read_mark(data, MINTED_MARKS_FOLDER_NAME, account)? {
        clear_minted_mark(data, &marked_home(data, record))?;
    }
    Ok(())
}

/// Clear only the selected record, after admission or cleanup. A concurrent
/// removal must name the same provider and home before it can replace this mark.
pub fn clear_minted_mark(data_folder: &Path, selected: &MarkedHome) -> io::Result<()> {
    let account_id = &selected.account_id;
    selected.check_retained(data_folder)?;
    if let Some(accounts) = &selected.cleanup_parent {
        // A retry may find the home gone after a failed flush.
        selected.check_parent(data_folder)?;
        accounts.flush(&account_homes_folder(data_folder))?;
    }
    if !check_marks_folder(data_folder, MINTED_MARKS_FOLDER_NAME)? {
        return Ok(());
    }
    let root = data_folder.join(MINTED_MARKS_FOLDER_NAME);
    let parent = HeldFolder::open(&root)?;
    let read = || read_mark_snapshot(data_folder, MINTED_MARKS_FOLDER_NAME, account_id);
    let Some((record, file)) = read()? else {
        return Ok(());
    };
    if record != selected.record() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let name = Path::new(mark_name(account_id)?);
    let removed = parent.remove_regular_file_while(&root, name, file.file(), || {
        let (_, current) = read()?.ok_or(io::ErrorKind::NotFound)?;
        if selected.cleanup_parent.is_some() {
            if has_removed_mark(data_folder, account_id)?
                || selected.hold(data_folder, None)?.is_some()
            {
                return Ok(false);
            }
            selected.check_parent(data_folder)?;
        } else {
            selected.check_retained(data_folder)?;
        }
        file.still_matches(&current)
    })?;
    if !removed {
        return Err(io::ErrorKind::InvalidData.into());
    }
    drop(file);
    parent.flush(&root)
}

/// Whether removal has left a mark on disk. Even an unreadable mark means that the
/// startup sweep cannot safely assume this home was never admitted.
pub fn has_removed_mark(data_folder: &Path, account: &ProviderAccountId) -> io::Result<bool> {
    if !check_marks_folder(data_folder, REMOVED_MARKS_FOLDER_NAME)? {
        return Ok(false);
    }
    let mark = Path::new(REMOVED_MARKS_FOLDER_NAME).join(mark_name(account)?);
    Ok(!matches!(
        open_regular_file(data_folder, &mark)?,
        RegularFileOpen::Gone
    ))
}

/// A reservation may arrive after an interrupted recreation, before a restart.
pub(in crate::account) fn pending_mint(
    data: &Path,
    account: &ProviderAccountId,
) -> io::Result<Option<MarkedHome>> {
    if !is_minted_id(account) {
        return Ok(None);
    }
    read_mark(data, MINTED_MARKS_FOLDER_NAME, account)
        .map(|record| record.map(|record| marked_home(data, record)))
}

/// Read the minted homes under `data_folder`. Blocks on disk. A missing
/// folder gives an empty list. Unreadable records fail the inventory.
pub fn read_minted_homes(data_folder: &Path) -> io::Result<Vec<MarkedHome>> {
    read_marks(MINTED_MARKS_FOLDER_NAME, data_folder)
}

/// Every account marked removed under `data_folder`, read as [`read_minted_homes`] reads the
/// minted ones.
pub fn read_removed_homes(data_folder: &Path) -> io::Result<Vec<MarkedHome>> {
    read_marks(REMOVED_MARKS_FOLDER_NAME, data_folder)
}

/// Select the retained home of a removed account for this provider. Never
/// authorize a new directory under the name of a missing or redirected one.
pub async fn removed_home(
    data_folder: &Path,
    account_id: &ProviderAccountId,
    descriptor: &'static ProviderDescriptor,
) -> io::Result<Option<MarkedHome>> {
    if !is_minted_id(account_id) {
        return Ok(None);
    }
    let data = data_folder.to_owned();
    let account = account_id.clone();
    tokio::task::spawn_blocking(move || {
        if !has_folder(&data)? {
            return Ok(None);
        }
        let Some(record) = read_mark(&data, REMOVED_MARKS_FOLDER_NAME, &account)? else {
            return Ok(None);
        };
        let mut marked = marked_home(&data, record);
        if marked.provider != descriptor.provider_id() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        marked.held = Some(
            marked
                .hold(&data, Some(descriptor))?
                .ok_or(io::ErrorKind::NotFound)?,
        );
        Ok(Some(marked))
    })
    .await?
}

/// Check the exact registry spelling so recovery cannot delete through an alias.
pub fn is_minted_id(account: &ProviderAccountId) -> bool {
    let id = account.as_str();
    id.len() == ACCOUNT_ID_BYTES * 2
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

// A mark can authorize a later removal. Reject aliases even for a typed, opaque id.
fn mark_name(account: &ProviderAccountId) -> io::Result<&str> {
    is_minted_id(account)
        .then_some(account.as_str())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

// A redirected marker directory cannot vouch for the provider that owns a home.
fn check_marks_folder(data: &Path, name: &str) -> io::Result<bool> {
    let folder = data.join(name);
    if !has_folder(data)? || !has_folder(&folder)? {
        return Ok(false);
    }
    let root = real_path(&folder)?;
    check_mount_path(&root, &root)?;
    Ok(true)
}

// A new mark never replaces an existing one. Only the exact provisioning
// record may be updated, while the original home remains held and verified.
fn write_mark(
    data: &Path,
    marked: &MarkedHome,
    previous: Option<&State>,
    descriptor: Option<&ProviderDescriptor>,
) -> io::Result<()> {
    let account = &marked.account_id;
    let folder = if matches!(marked.state, State::Removed(_)) {
        REMOVED_MARKS_FOLDER_NAME
    } else {
        MINTED_MARKS_FOLDER_NAME
    };
    let mark = Path::new(mark_name(account)?);
    let root = data.join(folder);
    has_folder(data)?;
    create_missing_private_folders(&root)?;
    let held = HeldFolder::open(&root)?;
    let record = marked.record();
    let check = || -> io::Result<()> {
        if matches!(record.state, State::Removed(_)) {
            if let Some(minted) = read_mark(data, MINTED_MARKS_FOLDER_NAME, account)? {
                minted.check_removal(&record)?;
            }
        } else if has_removed_mark(data, account)? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if !check_marks_folder(data, folder)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        held.require_named_entry(&root)?;
        if let State::Cleaning(identity, _) = record.state {
            // A displaced store must not undo the provider's receipt. Record release
            // against the original home, then verify both entries before any deletion.
            marked.check_parent(data)?;
            let original = marked.held.as_ref().ok_or(io::ErrorKind::NotFound)?;
            original.require_identity(marked.home.path(), identity.home)?;
        } else if marked.hold(data, descriptor)?.is_some() != marked.held.is_some() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    };
    check()?;
    let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
    if bytes.len() > MAX_MARK_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let published = held.write_regular_file_while(
        &root,
        mark,
        ReplacementMode::Exact(0o600),
        |file| file.write_all(&bytes),
        || {
            check()?;
            let Some(&state) = previous else {
                return Ok(RegularFileChange::Create);
            };
            let expected = Record {
                state,
                ..marked.record()
            };
            if read_mark(data, folder, account)? != Some(expected) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok(RegularFileChange::Replace)
        },
    )?;
    check()?;
    if (!published && !matches!(marked.state, State::Removed(_)))
        || read_mark(data, folder, account)? != Some(record)
    {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    held.flush(&root)
}

fn read_mark(data: &Path, folder: &str, account: &ProviderAccountId) -> io::Result<Option<Record>> {
    Ok(read_mark_snapshot(data, folder, account)?.map(|(record, _)| record))
}

fn read_mark_snapshot(
    data: &Path,
    folder: &str,
    account: &ProviderAccountId,
) -> io::Result<Option<(Record, FileSnapshot)>> {
    if !check_marks_folder(data, folder)? {
        return Ok(None);
    }
    let mark = data.join(folder).join(mark_name(account)?);
    let file = FileSnapshot::read(&mark, MAX_MARK_BYTES, |facts| {
        if facts.link_count != 1 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })
    .none_if_missing()?;
    let Some(file) = file else { return Ok(None) };
    let record: Record = serde_json::from_slice(&file.bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let removed = matches!(record.state, State::Removed(_));
    if record.account != *account
        || removed != (folder == REMOVED_MARKS_FOLDER_NAME)
        || (!removed && !record.distribution_homes.is_empty())
        || (matches!(record.state, State::Cleaning(..)) && record.previous.is_some())
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some((record, file)))
}

fn marked_home(data: &Path, record: Record) -> MarkedHome {
    MarkedHome {
        home: CredentialHome(home_path(data, &record.account), record.state.identity()),
        account_id: record.account,
        provider: record.provider,
        distribution_homes: record.distribution_homes,
        previous: record.previous,
        state: record.state,
        held: None,
        cleanup_parent: None,
    }
}

// Ignore foreign filenames. A valid marker name with unreadable contents prevents cleanup.
fn read_marks(marks_folder_name: &str, data_folder: &Path) -> io::Result<Vec<MarkedHome>> {
    let folder = data_folder.join(marks_folder_name);
    if !check_marks_folder(data_folder, marks_folder_name)? {
        return Ok(Vec::new());
    }
    let mut marked = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // A live write or an interrupted one's temporary is never an account.
        if is_regular_write_stage(&name) {
            continue;
        }
        let Some(account_id) = ProviderAccountId::new(name).filter(is_minted_id) else {
            continue;
        };
        if let Some(record) = read_mark(data_folder, marks_folder_name, &account_id)? {
            marked.push(marked_home(data_folder, record));
        }
    }
    Ok(marked)
}
