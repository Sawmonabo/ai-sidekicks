//! Restore only the selected generation's guest folders. Keep the checked storage
//! and account identities in the journal through publication, rollback and retry.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags};
use sidekicks_contracts::daemon::backup::BackupKeptDistributionPart;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::wsl::{self, InstalledRuntime, WslStream};
use sidekicks_platforms::{Spawner, check_no_nested_mounts, real_path};
use sidekicks_provider::account::credential_home::StagedFolder;
use sidekicks_provider::account::registry::HomePlacements;
use sidekicks_recovery::database_file::restore::{
    RestoreChange, RestoreFiles, RestoreLocations, check_restore_path,
};
use sidekicks_store::backup_mirror::MirrorRoot;
use sidekicks_store::data_folder::{data_folder, workflow_run_folder};
use sidekicks_store::database::damage::is_database_damage_error;
use sidekicks_workflow::runs::deletion::live_run_captures;
use sidekicks_workspace::git::turn_snapshot::capture_folder::CAPTURES_SEGMENT;
use tokio::io::AsyncWriteExt as _;
use tokio::runtime::Handle;

use super::accounts::GuestAccount;
use super::mirror::{DATABASE, DIRECTORY, MirrorResult, Parts, check_archive_files, session_parts};
use super::{CHUNK_BYTES, Checked, Entry, Request, Root, Target, Work, locations};
use crate::daemon::backup::roots::permits_restore;
use crate::daemon::machine_settings::file::machine_settings_file_path;
use crate::daemon::process::DAEMON_STOP_DRAIN_BOUND;
use crate::daemon::wsl::offline::{OfflineRuntimes, query_installations};

/// One distribution's privately staged copy. Only the guest interprets its destination.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct StagedTree {
    place: WslPlace,
    target: Target,
    id: u64,
    // A retry only needs the guest's slot. No subsequent step reads the archive.
    #[serde(skip)]
    mirror_id: Option<i64>,
}

/// One offline restore reuses each distribution's channel through the commit or rollback.
#[derive(Default)]
pub(crate) struct Restore {
    runtime: Option<(Spawner, Arc<OfflineRuntimes>)>,
    archive: Option<Connection>,
}

impl Restore {
    fn runtime(
        &mut self,
        home: &Path,
        isolated: bool,
        installed: impl FnOnce() -> io::Result<HashMap<WslPlace, InstalledRuntime>>,
    ) -> io::Result<(Spawner, Arc<OfflineRuntimes>)> {
        if let Some(runtime) = &self.runtime {
            return Ok(runtime.clone());
        }
        let spawner = Spawner::new(Handle::current())?;
        let data = data_folder(home);
        let runtimes = OfflineRuntimes::configure(&spawner, &data, isolated, installed()?)?;
        self.runtime = Some((spawner.clone(), runtimes.clone()));
        Ok((spawner, runtimes))
    }
}

impl RestoreFiles for Restore {
    type Guest = StagedTree;

    const PROVIDERS: &'static [&'static sidekicks_provider::driver::ProviderDescriptor] =
        crate::provider_table::PROVIDERS;

    fn permits(home: &Path, root: &MirrorRoot) -> bool {
        permits_restore(home, root)
    }

    fn workflow_captures(data: &Path, store: &Connection) -> io::Result<HashSet<PathBuf>> {
        Ok(live_run_captures(store)
            .map_err(io::Error::other)?
            .into_iter()
            .map(|(definition, run)| {
                workflow_run_folder(data, &definition, &run).join(CAPTURES_SEGMENT)
            })
            .collect())
    }

    fn check_contents(data: &Path, target: &Path) -> io::Result<()> {
        crate::data_acts::erase::storage::check_folder_contents(data, vec![target.to_owned()])
    }

    async fn stage(&mut self, staged: &Path, guests: &mut [StagedTree]) -> io::Result<()> {
        let Some(archive) = self.archive.take() else {
            return Ok(());
        };
        let (spawner, _) = self
            .runtime
            .as_ref()
            .expect("a checked distribution has a runtime");
        let spawner = spawner.clone();
        let staged = staged.to_owned();
        let mut pending = guests.to_vec();
        let uploaded = tokio::task::spawn_blocking(move || -> MirrorResult<_> {
            let store = Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            store.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON;")?;
            let transaction = store.unchecked_transaction()?;
            let mut created = HashMap::new();
            for tree in &mut pending {
                if tree.target.missing_profile && !tree.target.profile {
                    let id = tree
                        .target
                        .account()
                        .ok_or("the distribution profile is missing")?;
                    let key = (tree.place.clone(), id.clone());
                    tree.target.owner = Some(
                        *created
                            .get(&key)
                            .ok_or("the distribution profile is missing")?,
                    );
                }
                let request = Request(Work::Stage(tree.target.clone(), tree.id));
                let runtime = Handle::current();
                let mut stream = runtime.block_on(wsl::open(&spawner, &tree.place, &request))?;
                if let Some(root) = tree.mirror_id {
                    runtime.block_on(restore_tree(&archive, root, &mut stream))?;
                } else {
                    let selected = runtime.block_on(stream.read_reply::<StagedFolder>())?;
                    let id = tree
                        .target
                        .account()
                        .ok_or("the distribution profile is missing")?;
                    let previous: String = transaction.query_row(
                        "SELECT distribution_homes FROM provider_accounts
                         WHERE account_id = ?1 AND removal_intent = 0",
                        [id.as_str()],
                        |row| row.get(0),
                    )?;
                    let mut homes: HomePlacements = serde_json::from_str(&previous)?;
                    homes.set_selection(&tree.place, tree.target.owner, selected)?;
                    if transaction.execute(
                        "UPDATE provider_accounts SET distribution_homes = ?1
                         WHERE account_id = ?2 AND distribution_homes = ?3",
                        (serde_json::to_string(&homes)?, id.as_str(), previous),
                    )? != 1
                    {
                        return Err("the distribution registration changed".into());
                    }
                    created.insert((tree.place.clone(), id.clone()), selected);
                    tree.target.owner = Some(selected);
                }
            }
            transaction.commit()?;
            store.close().map_err(|(_, error)| error)?;
            Ok(pending)
        })
        .await?
        .map_err(io::Error::other)?;
        guests.clone_from_slice(&uploaded);
        Ok(())
    }

    async fn change(
        &mut self,
        home: &Path,
        isolated: bool,
        guests: &[StagedTree],
        change: RestoreChange,
    ) -> io::Result<()> {
        if guests.is_empty() {
            return Ok(());
        }
        let (spawner, _) = self.runtime(home, isolated, || {
            // Never open either database in the middle of a journal decision.
            // A restart launches only the installations checked by this restore.
            let mut installed = HashMap::new();
            for tree in guests {
                let selected = &tree.target.runtime;
                if installed
                    .insert(tree.place.clone(), selected.clone())
                    .is_some_and(|other| other != *selected)
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            Ok(installed)
        })?;
        for index in 0..guests.len() {
            // Put conversations back before taking away an empty new profile.
            let tree = if matches!(change, RestoreChange::Rollback) {
                &guests[guests.len() - 1 - index]
            } else {
                &guests[index]
            };
            let request = Request(Work::Change(tree.target.clone(), tree.id, change));
            let mut stream = wsl::open(&spawner, &tree.place, &request).await?;
            stream.read_reply::<()>().await?;
        }
        Ok(())
    }

    async fn stop(&mut self) -> io::Result<()> {
        if let Some((spawner, _)) = self.runtime.take() {
            wsl::stop(&spawner, DAEMON_STOP_DRAIN_BOUND).await?;
        }
        Ok(())
    }

    async fn prepare(
        &mut self,
        input: RestoreLocations<'_>,
        guests: &mut Vec<StagedTree>,
    ) -> io::Result<Vec<BackupKeptDistributionPart>> {
        let data = data_folder(input.home);
        let index =
            data.join(sidekicks_store::database::connection::writer_open::SEARCH_INDEX_FOLDER_NAME);
        let destinations = input
            .kept
            .iter()
            .map(|root| root.place.clone())
            .chain([index])
            .collect();
        let live = input.live;
        let (live, installed) = tokio::task::spawn_blocking(move || {
            let installed = match live.reader().map(query_installations).transpose() {
                Ok(installed) => installed.unwrap_or_default(),
                Err(error)
                    if error
                        .get_ref()
                        .is_some_and(|cause| is_database_damage_error(cause)) =>
                {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "recovering installations without the damaged database"
                    );
                    HashMap::new()
                }
                Err(error) => return Err(error),
            };
            crate::data_acts::erase::storage::check_restore_folders(
                &data,
                destinations,
                live.reader(),
                &installed,
            )?;
            Ok((live, installed))
        })
        .await??;
        // A previous interrupted restore could have reopened only a subset of
        // this machine's distributions. Refresh the whole inventory under the lock.
        self.stop().await?;
        let (guest, runtimes) = self.runtime(input.home, input.is_isolated, || {
            Ok(if wsl::CAN_HOST {
                installed
            } else {
                HashMap::new()
            })
        })?;
        let parts = input.manifest.distribution_parts.clone();
        let staged = input.staged.to_owned();
        let backup = input.backup.to_owned();
        let home = input.home.to_owned();
        let settings_path = machine_settings_file_path(input.home);
        for root in &*input.kept {
            if tokio::fs::symlink_metadata(&root.copy).await?.is_file()
                != (root.place == settings_path)
            {
                return Err(io::Error::other("a mirror root has the wrong file type"));
            }
        }
        let settings = input
            .kept
            .iter_mut()
            // A settings file already staged from this computer needs no path relocation.
            .find(|root| root.place == settings_path && root.copy.parent() != staged.parent());
        let settings_copy = settings.as_ref().map(|root| root.copy.clone());
        let (locations, present, archive) =
            tokio::task::spawn_blocking(move || -> MirrorResult<_> {
                let store =
                    Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                store.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON;")?;
                let mut present = Vec::new();
                let archive = if parts.is_some() {
                    let directory = backup
                        .parent()
                        .ok_or("the backup has no enclosing folder")?;
                    let folder = directory.join(DIRECTORY);
                    let path = folder.join(DATABASE);
                    check_restore_path(directory, &path)?;
                    check_no_nested_mounts(&real_path(&folder)?)?;
                    check_archive_files(&folder)?;
                    let mirror =
                        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                    mirror.execute_batch("PRAGMA trusted_schema = OFF; BEGIN;")?;
                    Some(mirror)
                } else {
                    None
                };
                let locations = locations::restore(
                    &store,
                    live,
                    &backup,
                    &home,
                    |accounts| {
                        let mut kept = Vec::new();
                        if let (Some(mirror), Some(parts)) = (&archive, &parts) {
                            (kept, present) = Handle::current().block_on(check_parts(
                                &guest, &store, mirror, parts, accounts, &runtimes,
                            ))?;
                        }
                        Ok(locations::GuestLocations {
                            installed: runtimes.installed_runtimes(),
                            kept,
                        })
                    },
                    settings_copy.as_deref(),
                    &staged,
                )?;
                Ok((locations, present, archive))
            })
            .await?
            .map_err(io::Error::other)?;
        *guests = present;
        *input.accounts = locations.accounts;
        self.archive = archive;
        if let (Some(settings), Some(path)) = (settings, locations.settings) {
            settings.copy = path;
        }
        Ok(locations.kept)
    }
}

async fn check_parts(
    spawner: &Spawner,
    store: &Connection,
    mirror: &Connection,
    parts: &Parts,
    accounts: &HashMap<String, GuestAccount>,
    runtimes: &OfflineRuntimes,
) -> MirrorResult<(Vec<BackupKeptDistributionPart>, Vec<StagedTree>)> {
    let sessions = session_parts(store)?;
    let distributions = wsl::distributions(spawner).await?;
    let mut kept = Vec::new();
    let mut present = Vec::new();
    for distro in parts.as_slice() {
        let place = WslPlace {
            distro: distro.clone(),
        };
        let name = distro.as_str();
        mirror.query_row("SELECT 1 FROM parts WHERE distro = ?1", [name], |_| Ok(()))?;
        if !distributions
            .iter()
            .any(|item| item.place == place && item.version == 2)
        {
            let count = sessions.get(&place).map_or(0, |part| part.sessions);
            kept.push(BackupKeptDistributionPart {
                distro: distro.clone(),
                session_count: SafeInt::new(count).expect("session count fits a safe integer"),
            });
            continue;
        }
        let damaged: bool = mirror.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM entries e JOIN roots r ON r.id = e.root
                 WHERE r.distro = ?1 AND (
                     json_extract(e.metadata, '$.relative') IS NOT e.path
                     OR coalesce(json_extract(e.metadata, '$.size'), 0) <>
                        (SELECT coalesce(sum(length(data)), 0) FROM chunks WHERE entry = e.id)
                 )
             )",
            [name],
            |row| row.get(0),
        )?;
        if damaged {
            return Err(format!("the backup contains an incomplete file in {name}").into());
        }
        let mut roots = mirror.prepare("SELECT id, spec FROM roots WHERE distro = ?1")?;
        let mut rows = roots.query([name])?;
        let mut seen = HashSet::new();
        let mut profiles = HashSet::new();
        let mut runtime = None;
        while let Some(row) = rows.next()? {
            let root: Root = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let mut owner = None;
            let mut removed = false;
            if let Root::Conversations {
                provider,
                account: Some(id),
                ..
            } = &root
            {
                let Some(account) = accounts.get(id.as_str()) else {
                    continue;
                };
                if account.provider != *provider {
                    return Err("a distribution mirror names the wrong account owner".into());
                }
                if !account.source.contains(&place) {
                    continue;
                }
                owner = account.local.selection(&place);
                removed = account.removed;
            }
            if !seen.insert(serde_json::to_string(&root)?) {
                return Err("a distribution restore names a destination twice".into());
            }
            let checked = wsl::request::<Checked>(
                spawner,
                &place,
                &Request(Work::Check(root.clone(), owner)),
            )
            .await?;
            if runtime.is_none() {
                runtime = runtimes.installed_runtimes().remove(&place);
            }
            let target = Target {
                root,
                runtime: runtime
                    .clone()
                    .ok_or("the distribution installation is missing")?,
                storage: checked.storage,
                owner,
                profile: false,
                missing_profile: checked.missing_profile,
            };
            if checked.missing_profile {
                if removed {
                    continue;
                }
                let id = target
                    .account()
                    .ok_or("the distribution profile is missing")?;
                if profiles.insert(id.clone()) {
                    present.push(StagedTree {
                        place: place.clone(),
                        target: Target {
                            profile: true,
                            ..target.clone()
                        },
                        id: getrandom::u64()?,
                        mirror_id: None,
                    });
                }
            }
            present.push(StagedTree {
                place: place.clone(),
                target,
                id: getrandom::u64()?,
                mirror_id: Some(row.get(0)?),
            });
        }
        if seen.is_empty() {
            wsl::request::<Checked>(
                spawner,
                &place,
                &Request(Work::Check(Root::Workspaces, None)),
            )
            .await?;
        }
    }
    Ok((kept, present))
}

async fn restore_tree(mirror: &Connection, root: i64, stream: &mut WslStream) -> MirrorResult<()> {
    // A directory's path is a strict prefix of each child's, independent of insertion order.
    let mut query =
        mirror.prepare("SELECT id, metadata FROM entries WHERE root = ?1 ORDER BY path")?;
    let mut rows = query.query([root])?;
    let mut chunks = mirror.prepare("SELECT data FROM chunks WHERE entry = ?1 ORDER BY number")?;
    while let Some(row) = rows.next()? {
        let entry: Entry = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let mut remaining = entry.size.unwrap_or_default();
        stream.reply(&Some(entry)).await?;
        let mut data = chunks.query([row.get::<_, i64>(0)?])?;
        while let Some(chunk) = data.next()? {
            let bytes = chunk.get_ref(0)?.as_blob()?;
            if bytes.len() > CHUNK_BYTES || bytes.len() as u64 > remaining {
                return Err("the backup holds an invalid distribution file chunk".into());
            }
            stream.write_all(bytes).await?;
            remaining -= bytes.len() as u64;
        }
        if remaining > 0 {
            return Err("a distribution file in the backup is incomplete".into());
        }
    }
    stream.reply(&None::<Entry>).await?;
    stream.read_reply::<()>().await?;
    Ok(())
}
