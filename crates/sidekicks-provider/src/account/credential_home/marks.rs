//! The marks the daemon keeps beside the homes, never inside one: a file named for the account in
//! a daemon-owned folder, naming its provider, home identity and state. A new account
//! carries its minted mark from its mint until a row takes it, which lets a start sign out and
//! remove a home a stop left with no row. A removed mark keeps a home out of that sweep
//! even if the minted mark survived. It also tells erase which homes to sign out.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, RegularFileChange, RegularFileOpen, ReplacementMode,
    check_mount_path, create_missing_private_folders, file_facts_of, flush_folder,
    is_regular_write_stage, open_regular_file, real_path, remove_regular_file,
    replace_regular_file_while,
};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{CredentialHome, check_managed_home, has_folder, home_path};
use crate::account::registry::is_minted_id;
use crate::driver::ProviderDescriptor;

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
    state: State,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum State {
    // Only the service has used this folder. Cleanup cannot launch the provider.
    Preparing(DirectoryIdentity),
    Minted(DirectoryIdentity),
    Removed(Option<DirectoryIdentity>),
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
    state: State,
    held: Option<Arc<HeldFolder>>,
}

impl Record {
    // A permanent removal can supersede only a completed mint of this exact home.
    fn check_removal(&self, removed: &Self) -> io::Result<()> {
        let State::Minted(identity) = self.state else {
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
    /// Record a newly created, empty directory before populating it.
    pub(super) fn begin(
        data: &Path,
        account: &ProviderAccountId,
        provider: &ProviderId,
        home: CredentialHome,
        held: Arc<HeldFolder>,
    ) -> io::Result<Self> {
        let state = State::Preparing(DirectoryIdentity::read(home.path())?);
        let marked = Self {
            account_id: account.clone(),
            provider: provider.clone(),
            home,
            state,
            held: Some(held),
        };
        write_mark(data, &marked, None)?;
        Ok(marked)
    }

    /// Publish that the provider may use this home. A failed transition cannot
    /// turn another account's or a replacement folder's mark into this one.
    pub(super) fn finish(&mut self, data: &Path) -> io::Result<()> {
        let previous = self.state;
        let State::Preparing(identity) = previous else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        self.state = State::Minted(identity);
        write_mark(data, self, Some(previous))
    }

    fn record(&self) -> Record {
        Record {
            account: self.account_id.clone(),
            provider: self.provider.clone(),
            state: self.state,
        }
    }

    /// Whether a provider could have run in this folder.
    pub(in crate::account) fn needs_sign_out(&self) -> bool {
        !matches!(self.state, State::Preparing(_))
    }

    /// Hold the selected directory, checking the original name and disk evidence.
    /// A missing home has no hold. A replaced or ambiguous home fails closed.
    pub(in crate::account) fn hold(
        &self,
        data: &Path,
        descriptor: Option<&ProviderDescriptor>,
    ) -> io::Result<Option<Arc<HeldFolder>>> {
        let path = self.home.path();
        if !check_managed_home(data, &self.account_id, path, descriptor)? {
            return Ok(None);
        }
        let expected = match self.state {
            State::Preparing(identity)
            | State::Minted(identity)
            | State::Removed(Some(identity)) => identity,
            State::Removed(None) => return Err(io::ErrorKind::InvalidData.into()),
        };
        let held = match &self.held {
            Some(held) => Arc::clone(held),
            None if expected.is_ambiguous() => return Err(io::ErrorKind::InvalidData.into()),
            None => Arc::new(HeldFolder::open(path)?),
        };
        if DirectoryIdentity::read(path)? != expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.require_named_entry(path)?;
        Ok(Some(held))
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
        if has_removed_mark(data, &self.account_id)?
            || read_mark(data, MINTED_MARKS_FOLDER_NAME, &self.account_id)? != Some(self.record())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.hold(data, descriptor)
    }
}

/// Mark a furnished home whose admission did not clear its mark. Fails if
/// the home cannot be identified or the mark belongs to another account.
#[cfg(any(test, feature = "test-support"))]
pub fn mark_minted(
    data: &Path,
    account: &ProviderAccountId,
    provider: &ProviderId,
) -> io::Result<()> {
    let home = CredentialHome(home_path(data, account));
    let held = Arc::new(HeldFolder::open(home.path())?);
    let state = State::Minted(DirectoryIdentity::read(home.path())?);
    let marked = MarkedHome {
        account_id: account.clone(),
        provider: provider.clone(),
        home,
        state,
        held: Some(held),
    };
    write_mark(data, &marked, None)
}

/// Mark a removed account before its row goes. An already missing home is
/// recorded as such. A later directory at that name cannot inherit the mark.
pub fn mark_removed(
    data: &Path,
    account: &ProviderAccountId,
    provider: &ProviderId,
) -> io::Result<()> {
    let home = CredentialHome(home_path(data, account));
    let present = check_managed_home(data, account, home.path(), None)?;
    let held = present
        .then(|| HeldFolder::open(home.path()))
        .transpose()?
        .map(Arc::new);
    let identity = present
        .then(|| DirectoryIdentity::read(home.path()))
        .transpose()?;
    let marked = MarkedHome {
        account_id: account.clone(),
        provider: provider.clone(),
        home,
        state: State::Removed(identity),
        held,
    };
    write_mark(data, &marked, None)?;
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
    let Some(record) = read_mark(data_folder, MINTED_MARKS_FOLDER_NAME, account_id)? else {
        return Ok(());
    };
    if record != selected.record() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mark = Path::new(MINTED_MARKS_FOLDER_NAME).join(mark_name(account_id)?);
    remove_regular_file(data_folder, &mark)
        .none_if_missing()
        .map(drop)?;
    flush_folder(&data_folder.join(MINTED_MARKS_FOLDER_NAME))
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

/// The provider of a removed account, if marked. A purge may open its kept conversation
/// folder without admitting the account again. Fails if the mark cannot be read.
pub async fn removed_provider(
    data_folder: &Path,
    account_id: &ProviderAccountId,
) -> io::Result<Option<ProviderId>> {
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
        let marked = marked_home(&data, record);
        let _held = marked.hold(&data, None)?;
        Ok(Some(marked.provider))
    })
    .await?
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
fn write_mark(data: &Path, marked: &MarkedHome, previous: Option<State>) -> io::Result<()> {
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
    let check = || {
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
        if marked.hold(data, None)?.is_some() != marked.held.is_some() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    };
    check()?;
    let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
    let published = replace_regular_file_while(
        &root,
        mark,
        ReplacementMode::Exact(0o600),
        |file| file.write_all(&bytes),
        || {
            check()?;
            let Some(state) = previous else {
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
    flush_folder(&root)
}

fn read_mark(data: &Path, folder: &str, account: &ProviderAccountId) -> io::Result<Option<Record>> {
    if !check_marks_folder(data, folder)? {
        return Ok(None);
    }
    let mark = Path::new(folder).join(mark_name(account)?);
    match open_regular_file(data, &mark)? {
        RegularFileOpen::Opened(file) => {
            let facts = file_facts_of(&file)?;
            if facts.link_count != 1 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // The record has bounded ids, one identity and a state. It never holds credentials.
            let mut bytes = Vec::new();
            (&file).take(1024).read_to_end(&mut bytes)?;
            if file_facts_of(&file)? != facts || facts.size != bytes.len() as u64 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let record: Record = serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
            let removed = matches!(record.state, State::Removed(_));
            if record.account != *account || removed != (folder == REMOVED_MARKS_FOLDER_NAME) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(Some(record))
        }
        RegularFileOpen::Gone => Ok(None),
        RegularFileOpen::Link | RegularFileOpen::SpecialFile => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "an account mark is a link or special file",
        )),
    }
}

fn marked_home(data: &Path, record: Record) -> MarkedHome {
    MarkedHome {
        home: CredentialHome(home_path(data, &record.account)),
        account_id: record.account,
        provider: record.provider,
        state: record.state,
        held: None,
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
