//! The marks the daemon keeps beside the homes, never inside one: a file named for the account in
//! a daemon-owned folder under the data folder, holding the account's provider. A new account
//! carries its minted mark from its mint until a row takes it, which lets a start sign out and
//! remove a home a stop left with no row. A removed mark keeps a home out of that sweep
//! even if the minted mark survived. It also tells erase which homes to sign out.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_platforms::{
    HeldFolder, RegularFileChange, RegularFileOpen, ReplacementMode, check_mount_path,
    create_missing_private_folders, file_facts_of, flush_folder, is_regular_write_stage,
    open_regular_file, real_path, remove_regular_file, replace_regular_file_while,
};
use sidekicks_std::missing_entry::MissingEntry as _;

use super::{CredentialHome, has_folder, home_path};
use crate::account::registry::is_minted_id;

/// The folder of minted marks under the data folder, one file per minted account.
pub const MINTED_MARKS_FOLDER_NAME: &str = "minted-accounts";

/// The folder of removed marks under the data folder, one file per removed account.
pub const REMOVED_MARKS_FOLDER_NAME: &str = "removed-accounts";

/// A marked account and its home: the account's id, its provider and where its home is, or would
/// be.
#[derive(Debug)]
pub struct MarkedHome {
    /// The account's id.
    pub account_id: ProviderAccountId,
    /// The provider the mark names.
    pub provider: ProviderId,
    /// The account's home, which a stop may have left made, half made or never made.
    pub home: CredentialHome,
}

/// Marks `account_id` under `data_folder` as minted for `provider` and taken by no row, before its
/// home is made. Fails with the system's error.
pub fn mark_minted(
    data_folder: &Path,
    account_id: &ProviderAccountId,
    provider: &ProviderId,
) -> io::Result<()> {
    write_mark(MINTED_MARKS_FOLDER_NAME, data_folder, account_id, provider)
}

/// Marks `account_id` under `data_folder` as `provider`'s account removed from the list, before its
/// row goes, so its kept home stays known as the app's. Fails with the system's error.
pub fn mark_removed(
    data_folder: &Path,
    account_id: &ProviderAccountId,
    provider: &ProviderId,
) -> io::Result<()> {
    write_mark(REMOVED_MARKS_FOLDER_NAME, data_folder, account_id, provider)
}

/// Takes `account_id`'s minted mark under `data_folder` away, once a row names its home or its
/// home is gone; an account with no mark changes nothing. Fails with the system's error.
pub fn clear_minted_mark(data_folder: &Path, account_id: &ProviderAccountId) -> io::Result<()> {
    if !check_marks_folder(data_folder, MINTED_MARKS_FOLDER_NAME)? {
        return Ok(());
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

/// Every account marked minted under `data_folder`, a mark whose name is no minted id or whose
/// contents are not UTF-8 or name no provider id left out, as no mint wrote it. Reads on the
/// calling thread. Fails with the system's error, none where the folder of marks is missing.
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
        read_mark(&data, REMOVED_MARKS_FOLDER_NAME, &account)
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

// Writes `account_id`'s mark naming `provider` into the folder `marks_folder_name` names under
// `data_folder`, made when missing.
fn write_mark(
    marks_folder_name: &str,
    data_folder: &Path,
    account_id: &ProviderAccountId,
    provider: &ProviderId,
) -> io::Result<()> {
    let mark = Path::new(mark_name(account_id)?);
    let root = data_folder.join(marks_folder_name);
    has_folder(data_folder)?;
    create_missing_private_folders(&root)?;
    let held = HeldFolder::open(&root)?;
    let check = || {
        if !check_marks_folder(data_folder, marks_folder_name)? {
            return Err(io::ErrorKind::NotFound.into());
        }
        held.require_named_entry(&root)
    };
    check()?;
    // A repeated removal after a stop may have made this mark already. Neither
    // that retry nor a concurrent creation can replace a different owner's mark.
    let created = replace_regular_file_while(
        &root,
        mark,
        ReplacementMode::Exact(0o600),
        |file| file.write_all(provider.as_str().as_bytes()),
        || {
            check()?;
            Ok(RegularFileChange::Create)
        },
    )?;
    check()?;
    if !created && read_mark(data_folder, marks_folder_name, account_id)?.as_ref() != Some(provider)
    {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    flush_folder(&root)
}

fn read_mark(
    data: &Path,
    folder: &str,
    account: &ProviderAccountId,
) -> io::Result<Option<ProviderId>> {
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
            // A provider id is short. Never read an unbounded replacement into memory.
            let mut bytes = Vec::new();
            (&file).take(1024).read_to_end(&mut bytes)?;
            if file_facts_of(&file)? != facts || facts.size != bytes.len() as u64 {
                return Ok(None);
            }
            Ok(String::from_utf8(bytes).ok().and_then(ProviderId::new))
        }
        RegularFileOpen::Gone => Ok(None),
        RegularFileOpen::Link | RegularFileOpen::SpecialFile => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "an account mark is a link or special file",
        )),
    }
}

// Every account marked in the folder `marks_folder_name` names under `data_folder`, a mark that
// names no account id, or whose contents are not UTF-8 or name no provider id, left out.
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
        let Some(provider) = read_mark(data_folder, marks_folder_name, &account_id)? else {
            continue;
        };
        marked.push(MarkedHome {
            home: CredentialHome(home_path(data_folder, &account_id)),
            account_id,
            provider,
        });
    }
    Ok(marked)
}
