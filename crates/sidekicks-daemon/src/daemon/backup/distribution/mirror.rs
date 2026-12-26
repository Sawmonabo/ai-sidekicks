//! The shared distribution mirror. SQLite retains Linux names exactly, including names that
//! differ only in case. A transaction spans a run, and files are compared before requesting
//! their bytes. Neither a canceled run nor a failed transfer discards the previous copy.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension as _, params};
use sidekicks_contracts::daemon::backup::BACKUP_DATABASE_FILE_NAME;
use sidekicks_contracts::place::{DistroName, Place, WslPlace};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_platforms::wsl;
use sidekicks_platforms::{Spawner, file_facts};
use sidekicks_provider::account::credential_home::StagedFolder;
pub(super) use sidekicks_recovery::database_file::restore::source::{
    DISTRIBUTION_DATABASE as DATABASE, DISTRIBUTION_FOLDER as DIRECTORY,
};
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::backup_mirror::prepare_mirror_folder;
use sidekicks_store::database::connection::setup::open_database_reader;
use sidekicks_store::database::stored_column::place_column;
use tokio::io::AsyncReadExt as _;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{BackupSource, CHUNK_BYTES, Entry, Request, Root, Work, chunk_size};
use crate::daemon::backup::roots::{MirrorSources, RegisteredClones};
use crate::daemon::backup::run::BackupTrigger;
use crate::daemon::backup::run::publication::CheckedCopy;
use crate::provider_table::{PROVIDERS, descriptor_of};

pub(super) type MirrorResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
pub(super) type Parts = UniqueList<DistroName, 1, { usize::MAX }>;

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
pub(super) struct Part {
    revision: blake3::Hasher,
    pub(super) sessions: u64,
    roots: Vec<CopyRoot>,
    unavailable: HashSet<String>,
}

struct CopyRoot {
    root: Root,
    volume: Option<RegisteredClones>,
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
pub(super) fn session_parts(store: &Connection) -> rusqlite::Result<HashMap<WslPlace, Part>> {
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
    for registration in &sources.volumes {
        let volume = &registration.folder;
        if let Some(Place::Wsl(place)) = &volume.place {
            let part = parts.entry(place.clone()).or_default();
            // Registration commits before the session event reporting the command.
            part.revision
                .update(volume.folder_id.text().as_str().as_bytes());
            for id in registration.names.iter() {
                part.revision.update(id.text().as_str().as_bytes());
            }
            part.roots.push(CopyRoot {
                root: Root::clones(volume),
                volume: Some(registration.clone()),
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
pub(super) fn check_archive_files(folder: &Path) -> MirrorResult<()> {
    for file in std::fs::read_dir(folder)? {
        let file = file?;
        if !file.file_type()?.is_file() || file_facts(&file.path())?.link_count > 1 {
            return Err("the distribution mirror contains a directory or a linked file".into());
        }
    }
    Ok(())
}

/// Update the changed distributions while retaining the generation's lock.
pub(in crate::daemon::backup) async fn backup(
    spawner: &Spawner,
    checked: Arc<CheckedCopy>,
    sources: Arc<MirrorSources>,
    trigger: BackupTrigger,
    stop: &CancellationToken,
) -> io::Result<Option<Parts>> {
    let spawner = spawner.clone();
    let stop = stop.clone();
    run_blocking(move || -> MirrorResult<_> {
        checked.verify()?;
        let database = checked.active.folder.join(BACKUP_DATABASE_FILE_NAME);
        let folder = checked.active.destination().join(DIRECTORY);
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
        checked.verify()?;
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
        let installed = distributions
            .iter()
            .any(|item| item.place == place && item.version == 2);
        if !installed && previous.is_none() {
            continue;
        }
        if !installed || !part.unavailable.is_empty() {
            // Even offline, the copied database proves which registrations survived
            // a purge. Preserve the other trees until the guest can read them.
            let clones: HashMap<_, _> = part
                .roots
                .iter()
                .filter_map(|source| Some((&source.root, source.volume.as_ref()?.names.as_ref())))
                .collect();
            let mut existing = mirror.prepare("SELECT id, spec FROM roots WHERE distro = ?1")?;
            let mut rows = existing.query([name])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                let root: Root = serde_json::from_str(&row.get::<_, String>(1)?)?;
                let keep = match &root {
                    Root::Clones(..) => match clones.get(&root) {
                        Some(names) if !installed => retain_entries(mirror, name, id, Some(names))?,
                        _ => false,
                    },
                    Root::Conversations { provider, .. } => {
                        !installed || part.unavailable.contains(provider)
                    }
                    Root::Workspaces => !installed,
                };
                if keep {
                    mirror.execute("INSERT INTO kept_roots VALUES (?1)", [id])?;
                }
            }
        }
        if installed {
            mirror.execute(
                "INSERT INTO parts VALUES (?1, ?2)
                 ON CONFLICT(distro) DO UPDATE SET revision = excluded.revision",
                (name, revision),
            )?;
            for root in part.roots {
                update_root(spawner, mirror, &place, root).await?;
            }
        }
        let removed = mirror.execute(
            "DELETE FROM roots WHERE distro = ?1 AND id NOT IN kept_roots",
            [name],
        )?;
        if !installed && removed != 0 {
            mirror.execute("UPDATE parts SET revision = '' WHERE distro = ?1", [name])?;
        }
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
    let names = volume
        .as_ref()
        .map(|registration| Arc::clone(&registration.names));
    let request = Request(Work::Read {
        root,
        volume: volume.map(|registration| registration.folder),
        owner,
    });
    let mut stream = wsl::open(spawner, place, &request).await?;
    if let Some(names) = &names {
        // Each frame is bounded independently of the number of shadows.
        let mut chunk = Vec::with_capacity(1024);
        for id in names.iter() {
            chunk.push(*id);
            if chunk.len() == 1024 {
                stream.reply(&chunk).await?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            stream.reply(&chunk).await?;
        }
        stream.reply(&[] as &[UuidTextForm]).await?;
    }
    let status = stream.read_reply::<BackupSource>().await?;
    let present = matches!(status, BackupSource::Present);
    if !present && names.is_none() {
        if matches!(status, BackupSource::OwnerMissing) {
            // An unavailable account keeps the last readable copy.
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
    let mut buffer = vec![0; CHUNK_BYTES];
    let mut insert_entry = mirror.prepare_cached(
        "INSERT OR REPLACE INTO entries (root, path, metadata) VALUES (?1, ?2, ?3)",
    )?;
    let mut insert_chunk = mirror.prepare_cached("INSERT INTO chunks VALUES (?1, ?2, ?3)")?;
    while present && let Some(entry) = stream.read_reply::<Option<Entry>>().await? {
        if let Some(names) = &names {
            let shadow = UuidTextForm::new(&entry.relative)?;
            if entry.size.is_none()
                || shadow.text().as_str() != entry.relative
                || !names.contains(&shadow)
            {
                return Err("the distribution returned an unregistered clone".into());
            }
        }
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
        if names.is_none() {
            mirror
                .prepare_cached("INSERT INTO kept_entries VALUES (?1)")?
                .execute([entry_id])?;
        }
    }
    if retain_entries(mirror, name, id, names.as_deref())? {
        mirror.execute("INSERT INTO kept_roots VALUES (?1)", [id])?;
    }
    Ok(())
}

// Ordinary roots use the completed guest listing. For clones, even offline, the
// copied database names every file to keep, including any prior replica needed
// while its original disk is away.
fn retain_entries(
    mirror: &Connection,
    distro: &str,
    id: i64,
    names: Option<&BTreeSet<UuidTextForm>>,
) -> MirrorResult<bool> {
    if let Some(names) = names {
        let mut keep = mirror.prepare_cached(
            "INSERT INTO kept_entries
             SELECT id FROM entries WHERE root = ?1 AND path = ?2",
        )?;
        let mut covered = 0;
        for shadow in names {
            covered += keep.execute((id, shadow.text().as_str()))?;
        }
        if covered < names.len() {
            mirror.execute("UPDATE parts SET revision = '' WHERE distro = ?1", [distro])?;
        }
        if covered == 0 {
            return Ok(false);
        }
    }
    mirror.execute(
        "DELETE FROM entries WHERE root = ?1 AND id NOT IN kept_entries",
        [id],
    )?;
    Ok(true)
}
