//! The data lock excludes readers during publication. Before the commit rename, a retry undoes
//! every swap. After it, a retry verifies the published files and discards the originals.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use rusqlite::Connection;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sidekicks_contracts::canonical_json::digest_canonical_json;
use sidekicks_contracts::daemon::backup::BackupKeptDistributionPart;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, check_no_nested_mounts, entry_identity, flush_folder, real_path,
    remove_tree, rename_without_replacing,
};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_session::checkpoints::volume_folders::RESTORED_CLONES_SEGMENT;
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::backup_mirror::MirrorRoot;
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::data_folder::transfer::MOVE_MARKER;
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, SEARCH_INDEX_FOLDER_NAME,
};
use sidekicks_store::database::damage::damage_record_path;
use sidekicks_store::database::sibling_path;

use super::accounts::{Destination, MirrorDestination, RestoreAccount};
use super::selection::{Plan, Selection};
use super::{RESTORING_SUFFIX, RestoreLocations};
use crate::database_file::ROLLBACK_JOURNAL_SUFFIX;
use crate::database_file::aside_copy::DATABASE_COMPANION_FILE_SUFFIXES;
use crate::database_file::last_run::{LAST_RUN_SUFFIX, write_clean_stop};
use crate::database_file::repair::{FRESH_FILE_SUFFIX, READY_MARKER_SUFFIX};
use crate::stop_intent::STOP_INTENT_SUFFIX;

const DISCARDING: &str = "discarding";
const STAGING: &str = "staging.json";
const PENDING: &str = "pending.json";
const COMMITTED: &str = "committed.json";
const ROLLED_BACK: &str = "rolled-back.json";

/// A distribution's actions after its files have been staged. Each recovery action can repeat.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub enum RestoreChange {
    /// Exchange the live tree for the staged tree, retaining the original.
    Publish,
    /// Confirm that the staged selection still occupies the final name.
    Verify,
    /// Undo any exchange that ran, including one interrupted between renames.
    Rollback,
    /// Remove private copies once the overall decision is durable.
    Discard,
}

/// The daemon owns the list of managed roots and the protocol for staged distribution files.
pub trait RestoreFiles {
    /// A durable reference to one distribution's staged tree.
    type Guest: Serialize + DeserializeOwned + Send + 'static;

    /// The local provider definitions for recognizing restored account files.
    const PROVIDERS: &'static [&'static ProviderDescriptor];

    /// Whether the name and relative location are exactly those written by the backup.
    fn permits(home: &Path, root: &MirrorRoot) -> bool;

    /// The workflow capture roots still owned by the checked backup generation.
    fn workflow_captures(data: &Path, store: &Connection) -> io::Result<HashSet<PathBuf>>;

    /// Reject projects and backup folders added to a live tree during staging.
    fn check_contents(data: &Path, target: &Path) -> io::Result<()>;

    /// Plan distribution transfers and relocate paths in the private copy only.
    fn prepare(
        &mut self,
        input: RestoreLocations<'_>,
        guests: &mut Vec<Self::Guest>,
    ) -> impl Future<Output = io::Result<Vec<BackupKeptDistributionPart>>>;

    /// Transfer into the private slots recorded in the journal.
    fn stage(
        &mut self,
        staged: &Path,
        guests: &mut [Self::Guest],
    ) -> impl Future<Output = io::Result<()>>;

    /// Apply the decision to every named tree. A failure keeps the journal for another attempt.
    fn change(
        &mut self,
        home: &Path,
        isolated: bool,
        guests: &[Self::Guest],
        change: RestoreChange,
    ) -> impl Future<Output = io::Result<()>>;

    /// Stop any distribution servers the restore opened.
    fn stop(&mut self) -> impl Future<Output = io::Result<()>>;
}

/// Refuses a path through a link or junction, including a dangling one. Only the home above the
/// managed data folder may itself be reached through a link.
pub fn check_restore_path(data: &Path, target: &Path) -> io::Result<()> {
    let relative = target.strip_prefix(data).map_err(io::Error::other)?;
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::other("a restore path leaves the data folder"));
    }
    let mut path = data.to_owned();
    for part in std::iter::once(None).chain(relative.iter().map(Some)) {
        if let Some(part) = part {
            path.push(part);
        }
        if let Some(entry) = entry_identity(&path).none_if_missing()?
            && !entry.is_folder
            && (path == data || path != target || !entry.metadata.is_file())
        {
            return Err(io::Error::other(format!(
                "the restore path {} crosses a link or a non-directory",
                path.display()
            )));
        }
    }
    Ok(())
}

// Renaming a tree must never turn a mounted folder into a target for recursive cleanup.
pub(super) fn check_mounts(path: &Path) -> io::Result<()> {
    if entry_identity(path)
        .none_if_missing()?
        .is_some_and(|entry| entry.is_folder)
    {
        check_no_nested_mounts(&real_path(path)?)?;
    }
    Ok(())
}

/// A staged replacement and its original live on the destination's filesystem.
pub struct RestoreReplacement {
    data: PathBuf,
    target: PathBuf,
    next: Option<PathBuf>,
    previous: PathBuf,
    account: Option<Box<Destination>>,
}

struct NativeChanges {
    accounts: Vec<Destination>,
    entries: Vec<RestoreReplacement>,
}

// A retry may find a path newly occupied. Only put back the entries this swap actually moved.
#[derive(Serialize, Deserialize)]
struct Exchange {
    original: Option<Selection>,
    staged: Option<Selection>,
    parent: DirectoryIdentity,
}

impl RestoreReplacement {
    /// The two slots of a distribution tree. The caller creates its unique private folder.
    pub fn tree(data: &Path, target: PathBuf, folder: &Path) -> Self {
        Self {
            data: data.to_owned(),
            target,
            next: Some(folder.join("next")),
            previous: folder.join("previous"),
            account: None,
        }
    }

    /// The empty location to populate before publishing a tree.
    pub fn staged_tree(&self) -> &Path {
        self.next.as_deref().expect("a tree has a replacement")
    }

    /// Records ownership immediately after creating a private distribution folder.
    pub fn mark_staging_folder(&self) -> io::Result<()> {
        let path = self.previous.parent().expect("each slot has a parent");
        mark_staging_folder(path, &HeldFolder::open(path)?)
    }

    /// Before opening a lock file, distinguish an absent or emptied private slot from a live one.
    pub fn needs_discard(data: &Path, folder: &Path) -> io::Result<bool> {
        check_restore_path(data, folder)?;
        let Some(held) = HeldFolder::open_stored(data, folder).none_if_missing()? else {
            return Ok(false);
        };
        if owns_staging_folder(folder)? {
            held.require_named_entry(folder)?;
            return Ok(true);
        }
        // An interrupted first or last write may leave an empty directory with no marker.
        held.remove_empty(folder)?;
        Ok(false)
    }

    /// Remember the destination before a potentially long upload. A later
    /// occupant cannot become the original by winning the name during staging.
    pub fn plan(&self, pending_profile: Option<DirectoryIdentity>) -> io::Result<()> {
        let selected = Plan::read(&self.data, &self.target)?;
        let plan = if let Some(profile) = pending_profile {
            selected.under_profile(profile)?
        } else {
            selected
                .prepare_parent(&self.data, &self.target, &mut BTreeMap::new())?
                .unwrap_or(selected)
        };
        self.save_plan(plan)
    }

    fn save_plan(&self, selected: Plan) -> io::Result<()> {
        let path = self.previous.with_extension("selection");
        check_restore_path(&self.data, &path)?;
        write_and_flush(&path, &serde_json::to_vec(&selected)?, 0o600).map_err(io::Error::other)
    }

    fn read_plan(&self) -> io::Result<Plan> {
        let path = self.previous.with_extension("selection");
        check_restore_path(&self.data, &path)?;
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    /// Whether removal already verified every retained copy before a crash.
    pub fn discarding(&self) -> io::Result<bool> {
        let folder = self.previous.parent().ok_or(io::ErrorKind::InvalidData)?;
        check_restore_path(&self.data, &folder.join(DISCARDING))?;
        folder.join(DISCARDING).try_exists()
    }

    /// Whether an exchange recorded either destination before its first move.
    pub fn started(&self) -> io::Result<bool> {
        let record = self.previous.with_extension("json");
        check_restore_path(&self.data, &record)?;
        record.try_exists()
    }

    /// Whether an interrupted rollback has an original tree left to put back.
    pub fn has_previous(&self) -> io::Result<bool> {
        check_restore_path(&self.data, &self.previous)?;
        self.previous.try_exists()
    }

    fn receipt(&self) -> io::Result<Exchange> {
        let path = self.previous.with_extension("json");
        check_restore_path(&self.data, &path)?;
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    // All private copies must still be the originals we set aside or the staged
    // replacements we took back. Refuse to discard a changed entry.
    fn verify(&self, published: bool) -> io::Result<()> {
        let exchange = self.receipt()?;
        check_restore_path(&self.data, &self.target)?;
        check_restore_path(&self.data, &self.previous)?;
        let live = if published {
            exchange.staged
        } else {
            exchange.original
        };
        let previous = if published { exchange.original } else { None };
        if Selection::read(&self.target)? != live || Selection::read(&self.previous)? != previous {
            return Err(io::Error::other("the restored or retained entry changed"));
        }
        if let Some(next) = &self.next {
            check_restore_path(&self.data, next)?;
            let staged = if published { None } else { exchange.staged };
            if Selection::read(next)? != staged {
                return Err(io::Error::other("the staged replacement changed"));
            }
        }
        let parent = self.target.parent().ok_or(io::ErrorKind::InvalidData)?;
        if published && DirectoryIdentity::read(parent)? != exchange.parent {
            return Err(io::Error::other("the restore destination's parent changed"));
        }
        Ok(())
    }

    /// Performs one step under the data lock. Rollback also works when only the first move ran.
    pub fn change(&self, change: RestoreChange) -> io::Result<()> {
        let folder = self.previous.parent().expect("each slot has a parent");
        check_restore_path(&self.data, folder)?;
        require_staging_folder(folder)?;
        if matches!(change, RestoreChange::Verify) {
            return self.verify(true);
        }
        if matches!(change, RestoreChange::Discard) {
            if self.discarding()? {
                return discard_staging_folder(folder);
            }
            if self.started()? {
                self.verify(!folder.join("canceled").try_exists()?)?;
            } else if self.has_previous()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            write_and_flush(&folder.join(DISCARDING), b"", 0o600).map_err(io::Error::other)?;
            return discard_staging_folder(folder);
        }
        let record = self.previous.with_extension("json");
        check_restore_path(&self.data, &record)?;
        if matches!(change, RestoreChange::Rollback) && !record.try_exists()? {
            if self.has_previous()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            return Ok(());
        }
        check_restore_path(&self.data, &self.previous)?;
        if let Some(next) = &self.next {
            check_restore_path(&self.data, next)?;
        }
        check_restore_path(&self.data, &self.target)?;
        let parent = self
            .target
            .parent()
            .expect("a managed destination has a parent");
        let relative = self
            .target
            .strip_prefix(&self.data)
            .map_err(io::Error::other)?;
        if let Some(first) = relative.iter().next() {
            check_mounts(&self.data.join(first))?;
        }
        let plan = if matches!(change, RestoreChange::Publish) {
            let plan = self.read_plan()?;
            plan.require(&self.data, &self.target)?;
            Some(plan)
        } else {
            None
        };
        let profile = if let Some(account) = &self.account {
            if matches!(change, RestoreChange::Rollback) && account.is_unpublished()? {
                return self.verify(false);
            }
            Some(account.hold()?)
        } else {
            None
        };
        check_restore_path(&self.data, &self.target)?;
        if matches!(change, RestoreChange::Rollback)
            && let Some(next) = &self.next
            && next.try_exists()?
            && !self.has_previous()?
        {
            return self.verify(false);
        }
        let held = HeldFolder::open(parent)?;
        let private = HeldFolder::open(folder)?;
        let moving = |from: &Path, to: &Path, expected: Option<Selection>| -> io::Result<()> {
            let expected = expected.ok_or(io::ErrorKind::InvalidData)?;
            held.require_named_entry(parent)?;
            private.require_named_entry(folder)?;
            expected.require(from)?;
            if fs::symlink_metadata(to).none_if_missing()?.is_some() {
                return Err(io::Error::other(format!(
                    "{} changed during restore",
                    to.display()
                )));
            }
            if let Some(profile) = &profile {
                profile.check()?;
            }
            rename_without_replacing(from, to)?;
            expected.require(to)?;
            held.require_named_entry(parent)?;
            private.require_named_entry(folder)?;
            flush_folder(folder)?;
            flush_folder(parent)
        };
        match change {
            RestoreChange::Publish => {
                let plan = plan.expect("publication selected the destination before holding it");
                plan.require(&self.data, &self.target)?;
                let original = plan.original;
                let staged = self
                    .next
                    .as_deref()
                    .map(Selection::read)
                    .transpose()?
                    .flatten();
                if self.next.is_some() && staged.is_none() {
                    return Err(io::ErrorKind::NotFound.into());
                }
                let directory = matches!(staged, Some(Selection::Folder(_)))
                    || self.target == self.data.join(SEARCH_INDEX_FOLDER_NAME);
                if let Some(live) = original
                    && matches!(live, Selection::Folder(_)) != directory
                {
                    return Err(io::Error::other(
                        "the restore destination has the wrong type",
                    ));
                }
                let exchange = Exchange {
                    original,
                    staged,
                    parent: DirectoryIdentity::read(parent)?,
                };
                if exchange.parent.is_ambiguous() || self.started()? || self.has_previous()? {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                write_and_flush(&record, &serde_json::to_vec(&exchange)?, 0o600)
                    .map_err(io::Error::other)?;
                if exchange.original.is_some() {
                    moving(&self.target, &self.previous, exchange.original)?;
                }
                if let Some(next) = &self.next {
                    moving(next, &self.target, exchange.staged)?;
                }
            }
            RestoreChange::Rollback => {
                let exchange = self.receipt()?;
                if DirectoryIdentity::read(parent)? != exchange.parent {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if let Some(next) = &self.next
                    && !next.try_exists()?
                {
                    moving(&self.target, next, exchange.staged)?;
                }
                if self.previous.try_exists()? {
                    moving(&self.previous, &self.target, exchange.original)?;
                }
                self.verify(false)?;
            }
            RestoreChange::Verify | RestoreChange::Discard => unreachable!(),
        }
        Ok(())
    }
}

/// A durable list of all the replacements, including ones that have not started.
#[derive(Serialize, Deserialize)]
pub(super) struct Journal<G> {
    pub(super) native: Vec<MirrorRoot>,
    pub(super) accounts: Vec<RestoreAccount>,
    pub(super) guests: Vec<G>,
}

/// The private restore directory under the service lock. Backups must live outside it.
pub fn restore_staging_folder(data: &Path) -> PathBuf {
    sibling_path(&data.join(DAEMON_DATABASE_FILE_NAME), RESTORING_SUFFIX)
}

// The marker's name binds the complete directory identity, including evidence
// against reuse. Encode as text first to preserve the full-width file number.
fn owner_name(identity: DirectoryIdentity) -> io::Result<String> {
    if identity.is_ambiguous() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let text = serde_json::Value::String(serde_json::to_string(&identity)?);
    let digest = digest_canonical_json(&text).map_err(io::Error::other)?;
    Ok(format!("owner-{}", digest.as_str()))
}

// A single mkdir publishes the proof. A crash leaves either an empty
// directory or a complete marker, never an unowned temporary file.
pub(super) fn mark_staging_folder(folder: &Path, held: &HeldFolder) -> io::Result<()> {
    held.require_named_entry(folder)?;
    if fs::read_dir(folder)?.next().transpose()?.is_some() {
        return Err(io::ErrorKind::DirectoryNotEmpty.into());
    }
    let name = owner_name(DirectoryIdentity::read(folder)?)?;
    held.create_private_child(folder, name.as_ref())?;
    flush_folder(&folder.join(name))?;
    flush_folder(folder)?;
    held.require_named_entry(folder)?;
    flush_folder(folder.parent().expect("the restore folder has a parent"))
}

fn owns_staging_folder(folder: &Path) -> io::Result<bool> {
    let Some(entry) = entry_identity(folder).none_if_missing()? else {
        return Ok(false);
    };
    let owner = folder.join(owner_name(entry.directory_identity(folder)?)?);
    let Some(marker) = entry_identity(&owner).none_if_missing()? else {
        return Ok(false);
    };
    check_mounts(folder)?;
    if !marker.is_folder || fs::read_dir(&owner)?.next().transpose()?.is_some() {
        return Err(io::Error::other("the restore ownership record changed"));
    }
    Ok(true)
}

fn require_staging_folder(folder: &Path) -> io::Result<()> {
    if owns_staging_folder(folder)? {
        Ok(())
    } else {
        Err(io::Error::other(
            "the restore folder has no ownership record",
        ))
    }
}

fn discard_idle_stage(folder: &Path) -> io::Result<()> {
    if owns_staging_folder(folder)? {
        remove_staging_files(folder)?;
    }
    Ok(())
}

fn discard_staging_folder(folder: &Path) -> io::Result<()> {
    require_staging_folder(folder)?;
    remove_staging_files(folder)
}

// Keep the proof of ownership until even the last private copy is gone.
fn remove_staging_files(folder: &Path) -> io::Result<()> {
    let held = HeldFolder::open(folder)?;
    require_staging_folder(folder)?;
    let owner = folder.join(owner_name(DirectoryIdentity::read(folder)?)?);
    let marker = HeldFolder::open_stored(folder, &owner)?;
    held.require_named_entry(folder)?;
    for child in fs::read_dir(folder)? {
        let child = child?;
        if child.path() != owner && child.file_name() != DISCARDING {
            held.require_named_entry(folder)?;
            remove_tree(&child.path())?;
        }
    }
    held.require_named_entry(folder)?;
    flush_folder(folder)?;
    fs::remove_file(folder.join(DISCARDING)).none_if_missing()?;
    flush_folder(folder)?;
    held.require_named_entry(folder)?;
    marker.remove_empty(&owner)?;
    drop(marker);
    held.remove_empty(folder)?;
    flush_folder(folder.parent().expect("the restore folder has a parent"))
}

/// Under the service lock, refuse an unsettled restore and discard any abandoned private copy.
pub fn check_restore_settled(data: &Path) -> io::Result<()> {
    let folder = restore_staging_folder(data);
    check_restore_path(data, &folder)?;
    for name in [STAGING, PENDING, COMMITTED, ROLLED_BACK] {
        if fs::symlink_metadata(folder.join(name))
            .none_if_missing()?
            .is_some()
        {
            return Err(io::Error::other(
                "an interrupted backup restore must finish first",
            ));
        }
    }
    discard_idle_stage(&folder)
}

/// A private slot for the corresponding mirror entry.
pub(super) fn native_copy(folder: &Path, index: usize) -> PathBuf {
    folder.join(format!("copy-{index}"))
}

fn native_changes<F: RestoreFiles>(
    home: &Path,
    journal: &Journal<F::Guest>,
) -> io::Result<NativeChanges> {
    let data = data_folder(home);
    let folder = restore_staging_folder(&data);
    let store = data.join(DAEMON_DATABASE_FILE_NAME);
    let staged = folder.join(DAEMON_DATABASE_FILE_NAME);
    let homes = Destination::select::<F>(&data, &journal.accounts)?;
    let mut entries = Vec::new();
    let mut add = |target, next, account| {
        let previous = folder.join(format!("previous-{}", entries.len()));
        entries.push(RestoreReplacement {
            data: data.clone(),
            target,
            next,
            previous,
            account,
        });
    };
    for (index, root) in journal.native.iter().enumerate() {
        if !F::permits(home, root) {
            return Err(io::Error::other(
                "the restore names an unmanaged destination",
            ));
        }
        let target = root.place(home);
        let account = match Destination::for_mirror(&data, &homes, &target)? {
            MirrorDestination::Account(owner) => Some(owner),
            MirrorDestination::Unrelated => return Err(io::ErrorKind::InvalidData.into()),
            MirrorDestination::Other => None,
        };
        add(target, Some(native_copy(&folder, index)), account);
    }
    // The restore journal guards publication. The repair's old ready marker
    // must not survive the restore or be confused with the private candidate's.
    for suffix in [FRESH_FILE_SUFFIX, READY_MARKER_SUFFIX] {
        add(sibling_path(&store, suffix), None, None);
    }
    add(damage_record_path(&store), None, None);
    add(
        sibling_path(&store, STOP_INTENT_SUFFIX),
        Some(sibling_path(&staged, STOP_INTENT_SUFFIX)),
        None,
    );
    // Never reopen the candidate with the previous database's journals. Every
    // displaced companion stays in the same rollback set as the old database.
    for suffix in DATABASE_COMPANION_FILE_SUFFIXES
        .into_iter()
        .chain([ROLLBACK_JOURNAL_SUFFIX])
    {
        add(sibling_path(&store, suffix), None, None);
    }
    add(data.join(SEARCH_INDEX_FOLDER_NAME), None, None);
    add(data.join(MOVE_MARKER), Some(folder.join(MOVE_MARKER)), None);
    let last_run = sibling_path(&store, LAST_RUN_SUFFIX);
    add(store, Some(sibling_path(&staged, FRESH_FILE_SUFFIX)), None);
    // A rename changes the database's change time. Publish its clean-stop record last.
    add(last_run, Some(sibling_path(&staged, LAST_RUN_SUFFIX)), None);
    Ok(NativeChanges {
        accounts: homes.into_values().collect(),
        entries,
    })
}

/// Record every private slot before the first upload. The guest can now create
/// empty profiles and bind their identities in the private candidate database.
pub(super) async fn stage<F: RestoreFiles>(
    files: &mut F,
    home: &Path,
    staged: &Path,
    journal: &mut Journal<F::Guest>,
    plans: BTreeMap<PathBuf, Plan>,
) -> io::Result<()> {
    let changes = native_changes::<F>(home, journal)?;
    let folder = staged
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .to_owned();
    let bytes = serde_json::to_vec(journal)?;
    tokio::task::spawn_blocking(move || {
        require_staging_folder(&folder)?;
        for entry in &changes.entries {
            let plan = plans.get(&entry.target).ok_or(io::ErrorKind::InvalidData)?;
            plan.require(&entry.data, &entry.target)?;
        }
        // Native and guest clone destinations share this branch on the host.
        // Bind missing parents before a guest staging slot can create them.
        let mut created = BTreeMap::new();
        for entry in changes.entries {
            let mut plan = plans[&entry.target];
            if entry
                .target
                .starts_with(entry.data.join(RESTORED_CLONES_SEGMENT))
                && let Some(bound) =
                    plan.prepare_parent(&entry.data, &entry.target, &mut created)?
            {
                plan = bound;
            }
            entry.save_plan(plan)?;
        }
        write_and_flush(&folder.join(STAGING), &bytes, 0o600).map_err(io::Error::other)?;
        flush_folder(
            folder
                .parent()
                .expect("the stage is inside the data folder"),
        )
    })
    .await??;
    files.stage(staged, &mut journal.guests).await
}

/// A successful rename selects the decision. Only a flush of this exact journal
/// lets the caller report it, even if later cleanup must resume at startup.
pub(super) struct Commit {
    journal: Selection,
    pub(super) durable: bool,
}

fn flush_decision(stage: &Path, path: &Path, decision: Selection) -> io::Result<()> {
    require_staging_folder(stage)?;
    decision.require(path)?;
    flush_folder(stage)?;
    require_staging_folder(stage)?;
    decision.require(path)
}

/// Commit the exact placements returned by staging before any guest or host rename.
pub(super) async fn publish<F: RestoreFiles>(
    files: &mut F,
    home: &Path,
    isolated: bool,
    mut journal: Journal<F::Guest>,
) -> io::Result<Commit> {
    let data = data_folder(home);
    let folder = restore_staging_folder(&data);
    let native_home = home.to_owned();
    let stage = folder.clone();
    let (mut changes, profiles, mut created, guests) = tokio::task::spawn_blocking(move || {
        require_staging_folder(&stage)?;
        let changes = native_changes::<F>(&native_home, &journal)?;
        for account in &changes.accounts {
            account.preflight()?;
        }
        for entry in &changes.entries {
            entry.read_plan()?.require(&entry.data, &entry.target)?;
        }
        let mut created = BTreeMap::new();
        for account in &mut journal.accounts {
            account.prepare_parent(&data, &mut created)?;
        }
        let changes = native_changes::<F>(&native_home, &journal)?;
        let bytes = serde_json::to_vec(&journal)?;
        write_and_flush(&stage.join(STAGING), &bytes, 0o600).map_err(io::Error::other)?;
        rename_without_replacing(&stage.join(STAGING), &stage.join(PENDING))?;
        flush_folder(&stage)?;
        let profiles = changes
            .accounts
            .iter()
            .map(Destination::publish)
            .collect::<io::Result<Vec<_>>>()?;
        Ok::<_, io::Error>((changes, profiles, created, journal.guests))
    })
    .await??;
    files
        .change(home, isolated, &guests, RestoreChange::Publish)
        .await?;
    let marker = changes.entries.pop().expect("the clean-stop record");
    let (changes, profiles) = tokio::task::spawn_blocking(move || {
        for profile in &profiles {
            profile.check()?;
        }
        for entry in &changes.entries {
            let plan = entry.read_plan()?;
            if let Some(bound) = plan.prepare_parent(&entry.data, &entry.target, &mut created)? {
                entry.save_plan(bound)?;
            }
            if matches!(plan.original, Some(Selection::Folder(_))) {
                plan.require(&entry.data, &entry.target)?;
                F::check_contents(&entry.data, &entry.target)?;
            }
            entry.change(RestoreChange::Publish)?;
        }
        Ok::<_, io::Error>((changes, profiles))
    })
    .await??;
    let store = data_folder(home).join(DAEMON_DATABASE_FILE_NAME);
    write_clean_stop(&store, marker.next.as_deref().expect("the staged record"))
        .await
        .map_err(io::Error::other)?;
    files
        .change(home, isolated, &guests, RestoreChange::Verify)
        .await?;
    tokio::task::spawn_blocking(move || {
        require_staging_folder(&folder)?;
        marker.change(RestoreChange::Publish)?;
        for profile in &profiles {
            profile.check()?;
        }
        for entry in changes.entries.iter().chain([&marker]) {
            entry.change(RestoreChange::Verify)?;
        }
        let pending = folder.join(PENDING);
        let committed = folder.join(COMMITTED);
        let decision = Selection::read(&pending)?.ok_or(io::ErrorKind::NotFound)?;
        rename_without_replacing(&pending, &committed)?;
        let flush = flush_decision(&folder, &committed, decision).or_else(|error| {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "retrying the restore commit flush"
            );
            flush_decision(&folder, &committed, decision)
        });
        if let Err(error) = &flush {
            tracing::warn!(
                error = error as &(dyn std::error::Error + 'static),
                "the restore commit still needs a durable decision"
            );
        }
        Ok(Commit {
            journal: decision,
            durable: flush.is_ok(),
        })
    })
    .await?
}

/// Resolves a restore interrupted under the data lock. An unavailable guest or a failed rollback
/// keeps the journal and prevents the service from opening a mixture of two generations.
pub async fn settle_restore<F: RestoreFiles>(
    files: &mut F,
    home: &Path,
    isolated: bool,
) -> io::Result<()> {
    settle(files, home, isolated, None).await
}

/// A running restore retains its receipt through a retry of the decision flush.
pub(super) async fn settle<F: RestoreFiles>(
    files: &mut F,
    home: &Path,
    isolated: bool,
    commit: Option<&mut Commit>,
) -> io::Result<()> {
    let data = data_folder(home);
    let folder = restore_staging_folder(&data);
    let stage = folder.clone();
    let expected = commit.as_ref().map(|commit| commit.journal);
    let read = tokio::task::spawn_blocking(move || {
        check_restore_path(&data, &stage)?;
        for name in [COMMITTED, PENDING, ROLLED_BACK, STAGING] {
            let path = stage.join(name);
            check_restore_path(&data, &path)?;
            if path.try_exists()? {
                require_staging_folder(&stage)?;
                let decision = Selection::read(&path)?.ok_or(io::ErrorKind::NotFound)?;
                if expected.is_some_and(|entry| name != COMMITTED || decision != entry) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                let bytes = fs::read(&path)?;
                // Never discard old slots until the observed decision is durable.
                flush_decision(&stage, &path, decision)?;
                return Ok::<_, io::Error>(Some((name, bytes)));
            }
        }
        if expected.is_some() {
            return Err(io::ErrorKind::NotFound.into());
        }
        discard_idle_stage(&stage)?;
        Ok(None)
    })
    .await??;
    let Some((mut name, bytes)) = read else {
        return Ok(());
    };
    let journal: Journal<F::Guest> = serde_json::from_slice(&bytes)?;
    if let Some(commit) = commit {
        commit.durable = true;
    }
    if name == PENDING {
        let changes = native_changes::<F>(home, &journal)?;
        let accounts = tokio::task::spawn_blocking(move || {
            for entry in changes.entries.iter().rev() {
                entry.change(RestoreChange::Rollback)?;
            }
            Ok::<_, io::Error>(changes.accounts)
        })
        .await??;
        files
            .change(home, isolated, &journal.guests, RestoreChange::Rollback)
            .await?;
        // Discard can stop between two guests. Never ask one whose old files are already
        // gone to repeat rollback, even if the host crashes during cleanup.
        let stage = folder.clone();
        tokio::task::spawn_blocking(move || {
            for account in accounts {
                account.rollback()?;
            }
            rename_without_replacing(&stage.join(PENDING), &stage.join(ROLLED_BACK))?;
            flush_folder(&stage)
        })
        .await??;
        name = ROLLED_BACK;
    } else if name == COMMITTED {
        let changes = native_changes::<F>(home, &journal)?;
        tokio::task::spawn_blocking(move || {
            for account in &changes.accounts {
                account.check()?;
            }
            for entry in &changes.entries {
                entry.change(RestoreChange::Verify)?;
            }
            Ok::<_, io::Error>(())
        })
        .await??;
    }
    let changes = native_changes::<F>(home, &journal)?;
    files
        .change(home, isolated, &journal.guests, RestoreChange::Discard)
        .await?;
    tokio::task::spawn_blocking(move || {
        require_staging_folder(&folder)?;
        for account in &changes.accounts {
            if name == COMMITTED {
                account.check()?;
            }
            account.check_staged(name == COMMITTED)?;
        }
        for entry in &changes.entries {
            if name == COMMITTED || entry.started()? {
                entry.verify(name == COMMITTED)?;
            } else if entry.has_previous()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        fs::remove_file(folder.join(name))?;
        flush_folder(&folder)?;
        remove_staging_files(&folder)
    })
    .await?
}
