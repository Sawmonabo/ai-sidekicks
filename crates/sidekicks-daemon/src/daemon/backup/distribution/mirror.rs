//! The shared distribution mirror. SQLite retains Linux names exactly, including names that
//! differ only in case. A transaction spans a run, and files are compared before requesting
//! their bytes. Neither a canceled run nor a failed transfer discards the previous copy.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use sidekicks_contracts::daemon::backup::{BACKUP_HOME_FILE_NAME, BackupKeptDistributionPart};
use sidekicks_contracts::place::{DistroName, Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{Spawner, check_no_nested_mounts, file_facts, real_path};
use sidekicks_provider::account::credential_home::StagedFolder;
use sidekicks_recovery::database_file::restore::{
    RestoreChange, RestoreFiles, RestoreLocations, check_restore_path,
};
use sidekicks_session::checkpoints::distribution::read_volume_folder_in;
use sidekicks_session::checkpoints::store::shadows::VolumeFolder;
use sidekicks_session::checkpoints::volume_folders::VolumeFolderState;
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::backup_mirror::{MirrorRoot, prepare_mirror_folder};
use sidekicks_store::data_folder::data_folder;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::stored_column::place_column;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{BackupSource, CHUNK_BYTES, Entry, Request, Root, Work, chunk_size, locations};
use crate::daemon::backup::roots::{MirrorSources, permits_restore};
use crate::daemon::backup::run::{BACKUP_FILE_MODE, BackupTrigger};
use crate::daemon::machine_settings::file::machine_settings_file_path;
use crate::daemon::process::DAEMON_STOP_DRAIN_BOUND;
use crate::daemon::wsl::offline::{OfflineRuntimes, read_installations};
use crate::provider_table::{PROVIDERS, descriptor_of};

type MirrorResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
type Parts = UniqueList<DistroName, 1, { usize::MAX }>;

const DIRECTORY: &str = "distributions";
const DATABASE: &str = "mirror.db";

const SCHEMA: &str = "
PRAGMA trusted_schema = OFF;
PRAGMA foreign_keys = ON;
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS parts (
    distro TEXT PRIMARY KEY NOT NULL,
    revision TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS roots (
    id INTEGER PRIMARY KEY,
    distro TEXT NOT NULL REFERENCES parts ON DELETE CASCADE,
    spec TEXT NOT NULL,
    UNIQUE(distro, spec)
) STRICT;
CREATE TABLE IF NOT EXISTS entries (
    id INTEGER PRIMARY KEY,
    root INTEGER NOT NULL REFERENCES roots ON DELETE CASCADE,
    path TEXT NOT NULL,
    metadata TEXT NOT NULL,
    UNIQUE(root, path)
) STRICT;
CREATE TABLE IF NOT EXISTS chunks (
    entry INTEGER NOT NULL REFERENCES entries ON DELETE CASCADE,
    number INTEGER NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY(entry, number)
) STRICT, WITHOUT ROWID;
CREATE TEMP TABLE kept_parts (distro TEXT PRIMARY KEY);
CREATE TEMP TABLE kept_roots (id INTEGER PRIMARY KEY);
CREATE TEMP TABLE kept_entries (id INTEGER PRIMARY KEY);
";

#[derive(Default)]
struct Part {
    revision: blake3::Hasher,
    sessions: u64,
    roots: Vec<CopyRoot>,
    unavailable: HashSet<String>,
}

struct CopyRoot {
    root: Root,
    volume: Option<VolumeFolder>,
    owner: Option<StagedFolder>,
}

impl Part {
    fn conversations(
        &mut self,
        provider: &str,
        account: Option<(&ProviderAccountId, StagedFolder)>,
    ) {
        if let Some(descriptor) = descriptor_of(provider) {
            for components in descriptor.account_home_conversation_folders {
                self.roots.push(CopyRoot {
                    root: Root::Conversations {
                        provider: provider.to_owned(),
                        account: account.map(|(id, _)| id.clone()),
                        components: components.iter().map(|part| (*part).to_owned()).collect(),
                    },
                    volume: None,
                    owner: account.map(|(_, owner)| owner),
                });
            }
        } else {
            self.unavailable.insert(provider.to_owned());
        }
    }
}

// The copied database defines the high-water mark. Changes made while the transfer is in
// progress therefore still schedule a later copy. Including the ids also detects purges.
fn session_parts(store: &Connection) -> rusqlite::Result<HashMap<WslPlace, Part>> {
    let mut parts = HashMap::<WslPlace, Part>::new();
    let mut query = store.prepare(
        "SELECT s.id, s.place, (SELECT max(sequence) FROM session_events WHERE session_id = s.id)
         FROM sessions s WHERE json_extract(s.place, '$.distro') IS NOT NULL ORDER BY s.id",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(Place::Wsl(place)) = place_column(row, 1)? {
            let part = parts.entry(place).or_default();
            part.sessions += 1;
            part.revision.update(row.get::<_, String>(0)?.as_bytes());
            part.revision.update(
                &row.get::<_, Option<i64>>(2)?
                    .unwrap_or_default()
                    .to_le_bytes(),
            );
        }
    }
    Ok(parts)
}

fn list_parts(
    store: &Connection,
    sources: &MirrorSources,
    trigger: BackupTrigger,
) -> MirrorResult<HashMap<WslPlace, Part>> {
    let mut parts = session_parts(store)?;
    for account in &sources.accounts {
        let id = ProviderAccountId::new(account.account_id.clone())
            .ok_or("a backup account has an invalid id")?;
        for place in account.distribution_homes.places() {
            if trigger == BackupTrigger::Now || parts.contains_key(place) {
                let owner = account
                    .distribution_homes
                    .selection(place)
                    .ok_or("a distribution home has no registered identity")?;
                parts
                    .entry(place.clone())
                    .or_default()
                    .conversations(&account.provider, Some((&id, owner)));
            }
        }
    }
    for (session, volume) in &sources.volumes {
        if let Some(Place::Wsl(place)) = &volume.place {
            parts
                .entry(place.clone())
                .or_default()
                .roots
                .push(CopyRoot {
                    root: Root::Clones(session.clone(), volume.volume_id.clone()),
                    volume: Some(volume.clone()),
                    owner: None,
                });
        }
    }
    for part in parts.values_mut() {
        part.roots.push(CopyRoot {
            root: Root::Workspaces,
            volume: None,
            owner: None,
        });
        for provider in PROVIDERS {
            if provider.switching_home_folder.is_some() {
                part.conversations(provider.id, None);
            }
        }
    }
    Ok(parts)
}

// SQLite can open journals next to the database and writes through hard links in place.
fn check_archive_files(folder: &Path) -> MirrorResult<()> {
    for file in std::fs::read_dir(folder)? {
        let file = file?;
        if !file.file_type()?.is_file() || file_facts(&file.path())?.link_count > 1 {
            return Err("the distribution mirror contains a directory or a linked file".into());
        }
    }
    Ok(())
}

/// Writes the generation's original home and updates the changed distributions in the mirror.
pub(in crate::daemon::backup) async fn backup(
    spawner: &Spawner,
    home: &Path,
    database: &Path,
    folder: &Path,
    sources: Arc<MirrorSources>,
    trigger: BackupTrigger,
    stop: &CancellationToken,
) -> io::Result<Option<Parts>> {
    let spawner = spawner.clone();
    let home = home.to_owned();
    let database = database.to_owned();
    let folder = folder.join(DIRECTORY);
    let stop = stop.clone();
    run_blocking(move || -> MirrorResult<_> {
        let generation = database.parent().expect("a backup is in its own folder");
        write_and_flush(
            &generation.join(BACKUP_HOME_FILE_NAME),
            &serde_json::to_vec(&home)?,
            BACKUP_FILE_MODE,
        )?;
        if !wsl::is_host(&spawner) {
            return Ok(None);
        }
        let store = open_database_reader(&database, 0)?;
        let parts = list_parts(&store, &sources, trigger)?;
        if parts.is_empty() && !folder.join(DATABASE).try_exists()? {
            return Ok(None);
        }
        prepare_mirror_folder(&folder)?;
        check_archive_files(&folder)?;
        let mut mirror = Connection::open(folder.join(DATABASE))?;
        mirror.execute_batch(SCHEMA)?;
        let transaction = mirror.transaction()?;
        let names = Handle::current().block_on(async {
            tokio::select! {
                biased;
                () = stop.cancelled() => None,
                result = update_parts(&spawner, &transaction, parts, trigger) => Some(result),
            }
        });
        let Some(names) = names else { return Ok(None) };
        let names = names?;
        // A purge may have removed the last session in a distribution. Its old manifest
        // still names the part, but the mirror must retain none of that session's files.
        transaction.execute("DELETE FROM roots WHERE distro NOT IN kept_parts", [])?;
        transaction.execute(
            "UPDATE parts SET revision = '' WHERE distro NOT IN kept_parts",
            [],
        )?;
        transaction.commit()?;
        Ok(Parts::new(names))
    })
    .await?
    .map_err(io::Error::other)
}

async fn update_parts(
    spawner: &Spawner,
    mirror: &Connection,
    parts: HashMap<WslPlace, Part>,
    trigger: BackupTrigger,
) -> MirrorResult<Vec<DistroName>> {
    let mut names = Vec::new();
    let mut available: Option<Vec<wsl::Distribution>> = None;
    for (place, part) in parts {
        let name = place.distro.as_str();
        mirror.execute("INSERT INTO kept_parts VALUES (?1)", [name])?;
        let previous: Option<String> = mirror
            .query_row(
                "SELECT revision FROM parts WHERE distro = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        let revision = part.revision.finalize().to_hex().to_string();
        if trigger != BackupTrigger::Now && previous.as_ref() == Some(&revision) {
            names.push(place.distro);
            continue;
        }
        if available.is_none() {
            available = Some(wsl::distributions(spawner).await?);
        }
        let distributions = available
            .as_ref()
            .expect("the first changed part lists the distributions");
        if !distributions
            .iter()
            .any(|item| item.place == place && item.version == 2)
        {
            if previous.is_some() {
                names.push(place.distro);
            }
            continue;
        }
        mirror.execute(
            "INSERT INTO parts VALUES (?1, ?2)
             ON CONFLICT(distro) DO UPDATE SET revision = excluded.revision",
            (name, revision),
        )?;
        if !part.unavailable.is_empty() {
            let mut existing = mirror.prepare("SELECT id, spec FROM roots WHERE distro = ?1")?;
            let mut rows = existing.query([name])?;
            while let Some(row) = rows.next()? {
                let spec: String = row.get(1)?;
                if let Root::Conversations { provider, .. } = serde_json::from_str(&spec)?
                    && part.unavailable.contains(&provider)
                {
                    mirror.execute(
                        "INSERT INTO kept_roots VALUES (?1)",
                        [row.get::<_, i64>(0)?],
                    )?;
                }
            }
        }
        for root in part.roots {
            update_root(spawner, mirror, &place, root).await?;
        }
        mirror.execute(
            "DELETE FROM roots WHERE distro = ?1 AND id NOT IN kept_roots",
            [name],
        )?;
        names.push(place.distro);
    }
    names.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
    Ok(names)
}

async fn update_root(
    spawner: &Spawner,
    mirror: &Connection,
    place: &WslPlace,
    source: CopyRoot,
) -> MirrorResult<()> {
    let CopyRoot {
        root,
        volume,
        owner,
    } = source;
    let name = place.distro.as_str();
    let spec = serde_json::to_string(&root)?;
    let source = match volume {
        Some(folder)
            if matches!(
                read_volume_folder_in(spawner, &folder).await?,
                VolumeFolderState::Mounted { is_present: true }
            ) =>
        {
            Some(folder)
        }
        _ => None,
    };
    let keep_if_missing = matches!(root, Root::Clones(..));
    let request = Request(Work::Read {
        root,
        volume: source,
        owner,
    });
    let mut stream = wsl::open(spawner, place, &request).await?;
    let status = stream.read_reply::<BackupSource>().await?;
    if !matches!(status, BackupSource::Present) {
        if keep_if_missing || matches!(status, BackupSource::OwnerMissing) {
            // An unavailable external volume or account keeps the last readable copy.
            mirror.execute(
                "INSERT INTO kept_roots SELECT id FROM roots WHERE distro = ?1 AND spec = ?2",
                (name, spec),
            )?;
        }
        return Ok(());
    }
    let id: i64 = mirror.query_row(
        "INSERT INTO roots (distro, spec) VALUES (?1, ?2)
         ON CONFLICT(distro, spec) DO UPDATE SET spec = excluded.spec RETURNING id",
        (name, spec),
        |row| row.get(0),
    )?;
    mirror.execute("INSERT INTO kept_roots VALUES (?1)", [id])?;
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut insert_entry = mirror.prepare_cached(
        "INSERT OR REPLACE INTO entries (root, path, metadata) VALUES (?1, ?2, ?3)",
    )?;
    let mut insert_chunk = mirror.prepare_cached("INSERT INTO chunks VALUES (?1, ?2, ?3)")?;
    while let Some(entry) = stream.read_reply::<Option<Entry>>().await? {
        let metadata = serde_json::to_string(&entry)?;
        let previous: Option<i64> = mirror
            .prepare_cached(
                "SELECT id FROM entries WHERE root = ?1 AND path = ?2 AND metadata = ?3",
            )?
            .query_row(params![id, entry.relative, metadata], |row| row.get(0))
            .optional()?;
        if entry.size.is_some() {
            stream.reply(&previous.is_none()).await?;
        }
        let entry_id = if let Some(previous) = previous {
            previous
        } else {
            insert_entry.execute(params![id, entry.relative, metadata])?;
            let entry_id = mirror.last_insert_rowid();
            let mut remaining = entry.size.unwrap_or_default();
            let mut number = 0_i64;
            while remaining > 0 {
                let count = chunk_size(remaining);
                stream.read_exact(&mut buffer[..count]).await?;
                insert_chunk.execute((entry_id, number, &buffer[..count]))?;
                remaining -= count as u64;
                number += 1;
            }
            entry_id
        };
        mirror
            .prepare_cached("INSERT INTO kept_entries VALUES (?1)")?
            .execute([entry_id])?;
    }
    mirror.execute(
        "DELETE FROM entries WHERE root = ?1 AND id NOT IN kept_entries",
        [id],
    )?;
    Ok(())
}

/// One distribution's privately staged copy. Only the guest interprets its destination.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(crate) struct StagedTree {
    place: WslPlace,
    root: Root,
    id: u64,
    // A retry only needs the guest's slot. No subsequent step reads the archive.
    #[serde(skip)]
    mirror_id: i64,
}

/// One offline restore reuses each distribution's channel through the commit or rollback.
#[derive(Default)]
pub(crate) struct Restore {
    runtime: Option<(Spawner, Arc<OfflineRuntimes>)>,
    archive: Option<Connection>,
}

impl Restore {
    async fn runtime(
        &mut self,
        home: &Path,
        isolated: bool,
    ) -> io::Result<(Spawner, Arc<OfflineRuntimes>)> {
        if let Some(runtime) = &self.runtime {
            return Ok(runtime.clone());
        }
        let spawner = Spawner::new(Handle::current())?;
        let data = data_folder(home);
        let installed = if wsl::CAN_HOST {
            let live = data.clone();
            // A damaged live database must not prevent recovery from a sound backup.
            tokio::task::spawn_blocking(move || read_installations(&live))
                .await?
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "could not read the current distribution installations during restore"
                    );
                    HashMap::new()
                })
        } else {
            HashMap::new()
        };
        let runtimes = OfflineRuntimes::configure(&spawner, &data, isolated, installed)?;
        self.runtime = Some((spawner.clone(), runtimes.clone()));
        Ok((spawner, runtimes))
    }
}

impl RestoreFiles for Restore {
    type Guest = StagedTree;

    fn permits(home: &Path, root: &MirrorRoot) -> bool {
        permits_restore(home, root)
    }

    async fn stage(&mut self, guests: &[StagedTree]) -> io::Result<()> {
        let Some(archive) = self.archive.take() else {
            return Ok(());
        };
        let (spawner, _) = self
            .runtime
            .as_ref()
            .expect("a checked distribution has a runtime");
        let spawner = spawner.clone();
        let guests = guests.to_vec();
        tokio::task::spawn_blocking(move || -> MirrorResult<()> {
            Handle::current().block_on(async {
                for tree in guests {
                    let request = Request(Work::Stage(tree.root, tree.id));
                    let mut stream = wsl::open(&spawner, &tree.place, &request).await?;
                    restore_tree(&archive, tree.mirror_id, &mut stream).await?;
                }
                Ok(())
            })
        })
        .await?
        .map_err(io::Error::other)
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
        let (spawner, _) = self.runtime(home, isolated).await?;
        for tree in guests {
            let request = Request(Work::Change(tree.root.clone(), tree.id, change));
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
        tokio::task::spawn_blocking(move || {
            crate::data_acts::erase::storage::check_restore_folders(&data, destinations)
        })
        .await??;
        let (guest, runtimes) = self.runtime(input.home, input.is_isolated).await?;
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
            .find(|root| root.place == settings_path);
        let settings_copy = settings.as_ref().map(|root| root.copy.clone());
        let (kept, relocated, present, archive) =
            tokio::task::spawn_blocking(move || -> MirrorResult<_> {
                let store =
                    Connection::open_with_flags(&staged, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                store.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON;")?;
                let mut kept = Vec::new();
                let mut present = Vec::new();
                let archive = if let Some(parts) = parts {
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
                    (kept, present) =
                        Handle::current().block_on(check_parts(&guest, &store, &mirror, &parts))?;
                    Some(mirror)
                } else {
                    None
                };
                let relocated = locations::restore(
                    &store,
                    &backup,
                    &home,
                    runtimes.installed_runtimes(),
                    settings_copy.as_deref(),
                    &staged,
                )?;
                Ok((kept, relocated, present, archive))
            })
            .await?
            .map_err(io::Error::other)?;
        *guests = present;
        self.archive = archive;
        if let (Some(settings), Some(path)) = (settings, relocated) {
            settings.copy = path;
        }
        Ok(kept)
    }
}

async fn check_parts(
    spawner: &Spawner,
    store: &Connection,
    mirror: &Connection,
    parts: &Parts,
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
        while let Some(row) = rows.next()? {
            let root: Root = serde_json::from_str(&row.get::<_, String>(1)?)?;
            if !seen.insert(serde_json::to_string(&root)?) {
                return Err("a distribution restore names a destination twice".into());
            }
            wsl::request::<()>(spawner, &place, &Request(Work::Check(root.clone()))).await?;
            present.push(StagedTree {
                place: place.clone(),
                root,
                id: getrandom::u64()?,
                mirror_id: row.get(0)?,
            });
        }
        if seen.is_empty() {
            wsl::request::<()>(spawner, &place, &Request(Work::Check(Root::Workspaces))).await?;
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
