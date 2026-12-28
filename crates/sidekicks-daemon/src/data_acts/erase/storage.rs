//! The service owns specific entries. Projects, worktrees, backups and any other contents
//! of the data folder survive an erase, as does the lock that protects it across restarts.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use sidekicks_agent::definition::file::ours::own_agent_folder;
use sidekicks_agent::skill::OWN_ROOT;
use sidekicks_agent::tools::listener::port_file_path;
use sidekicks_contracts::daemon::data::{
    DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME, DAEMON_PROCESS_ID_FILE_NAME,
};
use sidekicks_contracts::daemon::secrets_place::SECRETS_PLACE_RECORD_FILE_NAME;
use sidekicks_contracts::machine::settings::MACHINE_SETTINGS_FILE_PATH_SEGMENTS;
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_platforms::wsl::{DistributionPath, InstalledRuntime};
use sidekicks_platforms::{
    FileFacts, PathRules, RegularFileChange, ReplacementMode, check_no_nested_mounts,
    entry_identity, file_facts_of, real_path,
};
use sidekicks_provider::account::credential_home::ACCOUNT_HOMES_FOLDER_NAME;
use sidekicks_provider::account::credential_home::marks::{
    MINTED_MARKS_FOLDER_NAME, REMOVED_MARKS_FOLDER_NAME,
};
use sidekicks_provider::command::channel::command_channel_root;
use sidekicks_provider::scratch_folder::{DATA_SCRATCH_FOLDER_NAME, provider_scratch_folder};
use sidekicks_provider::tool_call_arguments::tool_call_arguments_folder;
use sidekicks_recovery::database_file::aside_copy::ASIDE_FOLDER_NAME;
use sidekicks_recovery::database_file::{database_files, restore::restore_staging_folder};
use sidekicks_session::checkpoints::volume_folders::RESTORED_CLONES_SEGMENT;
use sidekicks_shell::orphan::ORPHAN_REGISTRY_FILE_NAME;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::credential_store::ITEMS_FILE_NAME;
use sidekicks_store::data_folder::lock::DataFolderLock;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};
use sidekicks_store::data_folder::transfer::MOVE_MARKER;
use sidekicks_store::data_folder::{
    TRANSFERS_FOLDER_NAME, WORKFLOWS_FOLDER_NAME, agent_memory_folder, program_link_folder,
    project_memory_folder, service_log_folder, session_packs_folder, session_storage_root,
    tools_folder,
};
use sidekicks_store::database::connection::writer_open::{
    DAEMON_DATABASE_FILE_NAME, SEARCH_INDEX_FOLDER_NAME,
};
use sidekicks_store::database::stored_column::place_column;
use sidekicks_workspace::git::GIT_ENTRY_NAME;
use sidekicks_workspace::managed::service::MANAGED_WORKSPACES_FOLDER_NAME;
use sidekicks_workspace::managed::watermark::managed_writes_watermark_path;
use sidekicks_workspace::schema::MountOrigin;
use walkdir::WalkDir;

use super::{DataFolderEntryLeft, DataFolderLeft};
use crate::daemon::artifact_methods::ARTIFACTS_FOLDER_NAME;
use crate::daemon::backup::run::BACKUP_LOCK_FILE_NAME;
use crate::daemon::crash::monitor::CRASH_DUMPS_FOLDER_NAME;
use crate::daemon::crash::reports::REPORT_KEY_FILE_NAME;
use crate::daemon::machine_settings::file::{
    BROKEN_FILE_EXTENSION, LAST_GOOD_COPY_EXTENSION, parse_settings_file,
};
use crate::daemon::process::providers::pricing::PRICE_LIST_FOLDER_NAME;
use crate::daemon::service_log::CRASH_REPORTS_FOLDER_NAME;
use crate::daemon::wsl::offline::{OfflineRuntimes, query_installations, read_installations};
use crate::data_acts::export::RUNNING_EXPORT_RECORD_FILE_NAME;
use crate::data_acts::provider_accounts::open_account_database;
use crate::observability::diagnostic_buckets::recorders::DIAGNOSTICS_FOLDER_NAME;
use crate::provider_table::PROVIDERS;

// All paths here are built from service constants, never from input or the database.
fn folder_names() -> Vec<String> {
    let root = Path::new("");
    let mut folders = [
        agent_memory_folder(root),
        project_memory_folder(root),
        service_log_folder(root),
        session_storage_root(root),
        session_packs_folder(root),
        tools_folder(root),
        program_link_folder(root),
        own_agent_folder(root),
        PathBuf::from(OWN_ROOT),
        command_channel_root(root),
        tool_call_arguments_folder(root),
    ]
    .iter()
    .map(|path| entry_name(path))
    .collect::<Vec<_>>();
    folders.extend(
        [
            ACCOUNT_HOMES_FOLDER_NAME,
            MANAGED_WORKSPACES_FOLDER_NAME,
            MINTED_MARKS_FOLDER_NAME,
            REMOVED_MARKS_FOLDER_NAME,
            DATA_SCRATCH_FOLDER_NAME,
            ASIDE_FOLDER_NAME,
            SEARCH_INDEX_FOLDER_NAME,
            ARTIFACTS_FOLDER_NAME,
            RESTORED_CLONES_SEGMENT,
            TRANSFERS_FOLDER_NAME,
            WORKFLOWS_FOLDER_NAME,
            CRASH_REPORTS_FOLDER_NAME,
            CRASH_DUMPS_FOLDER_NAME,
            PRICE_LIST_FOLDER_NAME,
            DIAGNOSTICS_FOLDER_NAME,
            "browser",
            "preview-staging",
            "cache",
            "python",
            "run",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    for provider in PROVIDERS {
        folders.extend(
            provider
                .storage_folders
                .iter()
                .copied()
                .chain(provider.switching_home_folder)
                .map(str::to_owned),
        );
    }
    folders.sort_unstable();
    folders.dedup();
    folders
}

fn entry_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .expect("a service storage name")
        .to_owned()
}

fn file_paths(data: &Path) -> Vec<PathBuf> {
    let database = data.join(DAEMON_DATABASE_FILE_NAME);
    let settings = data.join(MACHINE_SETTINGS_FILE_PATH_SEGMENTS[1]);
    let mut files = vec![
        port_file_path(data),
        data.join(entry_name(&managed_writes_watermark_path(Path::new("")))),
        data.join(ORPHAN_REGISTRY_FILE_NAME),
        data.join(RUNNING_EXPORT_RECORD_FILE_NAME),
        data.join(REPORT_KEY_FILE_NAME),
        data.join(DAEMON_PROCESS_ID_FILE_NAME),
        settings.with_added_extension(BROKEN_FILE_EXTENSION),
        settings.with_added_extension(LAST_GOOD_COPY_EXTENSION),
        settings,
    ];
    files.extend(database_files(&database));
    // An interrupted erase must not lose evidence before the database.
    files.push(data.join(MOVE_MARKER));
    files
}

/// Refuses a backup inside service storage, including one reached through a folder link.
pub(crate) fn check_backup_folder(data: &Path, folder: &Path) -> io::Result<()> {
    let mut names = folder_names();
    names.push(entry_name(&restore_staging_folder(data)));
    names.extend(file_paths(data).iter().map(|path| entry_name(path)));
    // The credential store removes these under its own hold before storage cleanup.
    names.extend([ITEMS_FILE_NAME, SECRETS_PLACE_RECORD_FILE_NAME].map(str::to_owned));
    let destination = real_location(folder)?;
    let guest_storage = match sidekicks_platforms::distribution_of(&destination) {
        Some(guest) => overlaps_guest_storage(&read_installations(data)?, &guest, &names),
        None => false,
    };
    if guest_storage
        || overlaps_storage(data, folder, &names)
        || overlaps_storage(&real_location(data)?, &destination, &names)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "choose a backup folder outside the service's managed files",
        ));
    }
    Ok(())
}

fn overlaps_guest_storage(
    installations: &HashMap<WslPlace, InstalledRuntime>,
    guest: &DistributionPath,
    names: &[String],
) -> bool {
    installations.iter().any(|(place, runtime)| {
        place.distro.as_str().eq_ignore_ascii_case(&guest.distro)
            && in_guest_storage(&runtime.home, &guest.linux_path, names)
    })
}

fn in_guest_storage(home: &str, path: &str, names: &[String]) -> bool {
    let data = sidekicks_platforms::wsl::data_path(home);
    path == data
        || path
            .strip_prefix(&data)
            .and_then(|suffix| suffix.strip_prefix('/'))
            .and_then(|suffix| suffix.split('/').next())
            .is_some_and(|name| name == "private" || names.iter().any(|folder| folder == name))
}

fn overlaps_storage(data: &Path, folder: &Path, names: &[String]) -> bool {
    let scratch = provider_scratch_folder(data);
    PathRules::NATIVE.comparable_components(data) == PathRules::NATIVE.comparable_components(folder)
        || in_storage(data, folder, names)
        || folder == scratch
        || PathRules::NATIVE.is_within(&scratch, folder)
}

fn in_storage(data: &Path, folder: &Path, names: &[String]) -> bool {
    let path = PathRules::NATIVE.comparable_components(folder);
    let root = PathRules::NATIVE.comparable_components(data);
    path.starts_with(&root)
        && path.get(root.len()).is_some_and(|entry| {
            names.iter().any(|name| {
                PathRules::NATIVE
                    .comparable_components(Path::new(name))
                    .first()
                    == Some(entry)
            })
        })
}

/// Check ownership before sign-out. Only the desktop can acknowledge a previous erase.
pub(super) async fn prepare(root: &RemovalRoot) -> io::Result<()> {
    let root = root.clone();
    tokio::task::spawn_blocking(move || {
        let folders = folder_names();
        check_storage(&root, &folders, HashMap::new())?;
        root.verify()
    })
    .await?
}

/// Hold the exact inventory and the data lock while the guest releases its mount.
pub(super) struct EraseStorage {
    /// The same lock passed from the running service or offline command.
    pub(super) lock: DataFolderLock,
    /// The names shared with guest cleanup.
    pub(super) folders: Vec<String>,
    /// The checked inventory including any offline launches.
    pub(super) installations: HashMap<WslPlace, InstalledRuntime>,
    trees: Vec<StoredTree>,
    files: Vec<SelectedFile>,
}

struct SelectedFile {
    path: PathBuf,
    original: Option<(fs::File, FileFacts)>,
}

/// Select the last state after all service writers have closed. The worker owns the lock
/// even when its waiter leaves. Never rediscover a guest from a later database.
pub(super) async fn after_stop(
    lock: DataFolderLock,
    offline: Option<&OfflineRuntimes>,
) -> io::Result<EraseStorage> {
    let launched = offline
        .map(OfflineRuntimes::installed_runtimes)
        .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let root = lock.root();
        let folders = folder_names();
        // Bind the database and settings before consulting them. SQLite can create
        // companion files during a read, so select those after the reader closes.
        let database = root.path().join(DAEMON_DATABASE_FILE_NAME);
        let settings = root.path().join(MACHINE_SETTINGS_FILE_PATH_SEGMENTS[1]);
        let mut inputs = [
            database,
            settings.with_added_extension(LAST_GOOD_COPY_EXTENSION),
            settings,
        ]
        .into_iter()
        .map(|path| SelectedFile::select(root, path))
        .collect::<io::Result<Vec<_>>>()?;
        let (trees, installations) = check_storage(root, &folders, launched)?;
        let mut files = Vec::new();
        for path in file_paths(root.path()) {
            let file = if let Some(index) = inputs.iter().position(|file| file.path == path) {
                let file = inputs.swap_remove(index);
                file.verify(root)?;
                file
            } else {
                SelectedFile::select(root, path)?
            };
            files.push(file);
        }
        root.verify()?;
        Ok(EraseStorage {
            lock,
            folders,
            installations,
            trees,
            files,
        })
    })
    .await?
}

fn check_storage(
    root: &RemovalRoot,
    folders: &[String],
    mut installations: HashMap<WslPlace, InstalledRuntime>,
) -> io::Result<(Vec<StoredTree>, HashMap<WslPlace, InstalledRuntime>)> {
    root.verify()?;
    let data = root.path();
    let mut trees = Vec::new();
    for path in managed_paths(data, folders) {
        let tree = if path.starts_with(data) {
            root.select(&path)?
        } else {
            // A per-login scratch directory can live outside the data folder.
            let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let Some(runtime) = RemovalRoot::open(parent).none_if_missing()? else {
                continue;
            };
            runtime.select(&path)?
        };
        trees.push(tree);
    }
    root.verify()?;
    crate::data_acts::provider_accounts::validate_account_homes(data)?;
    let real = real_path(data)?;
    let reader = open_account_database(data)?;
    if let Some(connection) = &reader {
        for (place, installed) in query_installations(connection)? {
            if let Some(launched) = installations.get(&place) {
                if launched.home != installed.home {
                    return Err(io::Error::other(
                        "the distribution's storage changed during erase",
                    ));
                }
            } else {
                installations.insert(place, installed);
            }
        }
    }
    check_backup_settings(data, &real, folders, &installations)?;
    if let Some(connection) = &reader {
        check_project_folders(data, &real, folders, connection, &installations)?;
    }
    drop(reader);
    check_selected(root, &trees)?;
    Ok((trees, installations))
}

fn check_selected(root: &RemovalRoot, trees: &[StoredTree]) -> io::Result<()> {
    root.verify()?;
    for tree in trees {
        tree.verify()?;
    }
    check_folder_contents(
        root.path(),
        trees.iter().map(|tree| tree.path().to_owned()).collect(),
    )?;
    for tree in trees {
        tree.verify()?;
    }
    root.verify()
}

fn check_backup_settings(
    data: &Path,
    real: &Path,
    folders: &[String],
    installations: &HashMap<WslPlace, InstalledRuntime>,
) -> io::Result<()> {
    let settings = data.join(MACHINE_SETTINGS_FILE_PATH_SEGMENTS[1]);
    for copy in [
        &settings,
        &settings.with_added_extension(LAST_GOOD_COPY_EXTENSION),
    ] {
        let Some(entry) = entry_identity(copy).none_if_missing()? else {
            continue;
        };
        if !entry.metadata.is_file() {
            return Err(io::Error::other(
                "the machine settings path is not a regular file",
            ));
        }
        match parse_settings_file(&fs::read(copy)?) {
            Ok(settings) => {
                if let Some(backup) = settings.backup.folder {
                    let folder = Path::new(backup.as_str());
                    if overlaps_storage(data, folder, folders)
                        || overlaps_storage(real, folder, folders)
                        || sidekicks_platforms::distribution_of(folder).is_some_and(|guest| {
                            overlaps_guest_storage(installations, &guest, folders)
                        })
                    {
                        return Err(io::Error::other(
                            "move the backup destination out of service storage first",
                        ));
                    }
                }
                break;
            }
            Err(cause) => tracing::warn!(
                ?cause,
                "checking backup locks because machine settings were unreadable"
            ),
        }
    }
    Ok(())
}

/// Checks the managed roots about to be replaced. A corrupt active database must still be
/// recoverable, so the on-disk checks also run when its project registry cannot be read.
pub(crate) fn check_restore_folders(
    data: &Path,
    destinations: Vec<PathBuf>,
    reader: Option<&Connection>,
    installations: &HashMap<WslPlace, InstalledRuntime>,
) -> io::Result<()> {
    let real = real_path(data)?;
    let mut folders = Vec::new();
    for path in &destinations {
        let relative = path.strip_prefix(data).map_err(io::Error::other)?;
        let first = relative
            .iter()
            .next()
            .ok_or_else(|| io::Error::other("cannot replace the data folder"))?;
        let name = entry_name(Path::new(first));
        if !folders.contains(&name) {
            folders.push(name);
        }
    }
    check_backup_settings(data, &real, &folders, installations)?;
    if let Some(connection) = reader
        && let Err(error) = check_project_folders(data, &real, &folders, connection, installations)
    {
        let damaged = error.get_ref().is_some_and(|cause| {
            sidekicks_store::database::damage::is_database_damage_error(cause)
        });
        if !damaged {
            return Err(error);
        }
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "checking restore destinations without the damaged project registry"
        );
    }
    check_folder_contents(data, destinations)
}

/// A backup selection must never displace an unrelated repository or other backup destination.
pub(crate) fn check_folder_contents(data: &Path, paths: Vec<PathBuf>) -> io::Result<()> {
    let workspaces = data.join(MANAGED_WORKSPACES_FOLDER_NAME);
    for path in paths {
        if let Some(entry) = entry_identity(&path).none_if_missing()?
            && entry.is_folder
        {
            check_no_nested_mounts(&real_path(&path)?)?;
            // The lock file stays beside completed backups even after the destination changes.
            for child in WalkDir::new(&path).follow_root_links(false) {
                let child = match child {
                    Err(error)
                        if error
                            .io_error()
                            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
                    {
                        continue;
                    }
                    child => child?,
                };
                if child.file_name() == BACKUP_LOCK_FILE_NAME {
                    return Err(io::Error::other(format!(
                        "move the backups out of {} before replacing service data",
                        path.display()
                    )));
                }
                if child.file_name() == GIT_ENTRY_NAME && path != workspaces {
                    return Err(io::Error::other(format!(
                        "move the checkout at {} out of service storage before erasing",
                        child.path().display()
                    )));
                }
                if path == workspaces
                    && child.depth() == 1
                    && child
                        .file_name()
                        .to_str()
                        .is_none_or(|name| SessionId::new(name).is_err())
                {
                    return Err(io::Error::other(format!(
                        "the workspace entry {} does not belong to a session",
                        child.path().display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn check_project_folders(
    data: &Path,
    real: &Path,
    folders: &[String],
    connection: &Connection,
    installations: &HashMap<WslPlace, InstalledRuntime>,
) -> io::Result<()> {
    let mut query = connection
        .prepare(
            "SELECT place, folder_path FROM projects
             UNION ALL SELECT place, canonical_root FROM repo_mounts WHERE origin = ?1
             UNION ALL SELECT m.place, w.fs_root FROM worktrees w
               JOIN repo_mounts m ON m.id = w.repo_mount_id WHERE m.origin = ?1",
        )
        .map_err(io::Error::other)?;
    let rows = query
        .query_map([<&'static str>::from(MountOrigin::Attached)], |row| {
            Ok((place_column(row, 0)?, row.get::<_, String>(1)?))
        })
        .map_err(io::Error::other)?;
    for row in rows {
        let (place, path) = row.map_err(io::Error::other)?;
        let managed = match place {
            Some(Place::Wsl(place)) => installations
                .get(&place)
                .is_some_and(|runtime| in_guest_storage(&runtime.home, &path, folders)),
            _ => {
                overlaps_storage(data, Path::new(&path), folders)
                    || overlaps_storage(real, Path::new(&path), folders)
            }
        };
        if managed {
            return Err(io::Error::other(format!(
                "move the project or worktree at {path} out of service storage first"
            )));
        }
    }
    Ok(())
}

fn managed_paths(data: &Path, folders: &[String]) -> Vec<PathBuf> {
    let mut paths: Vec<_> = folders.iter().map(|name| data.join(name)).collect();
    let scratch = provider_scratch_folder(data);
    if !scratch.starts_with(data) {
        paths.push(scratch);
    }
    paths
}

impl SelectedFile {
    fn select(root: &RemovalRoot, path: PathBuf) -> io::Result<Self> {
        let name = path.strip_prefix(root.path()).map_err(io::Error::other)?;
        let original = root.held()?.open_isolated_file(root.path(), name)?;
        Ok(Self { path, original })
    }

    fn verify(&self, root: &RemovalRoot) -> io::Result<()> {
        let name = self
            .path
            .strip_prefix(root.path())
            .map_err(io::Error::other)?;
        let current = root.held()?.open_isolated_file(root.path(), name)?;
        if self.original.as_ref().map(|(_, facts)| *facts) != current.map(|(_, facts)| facts) {
            return Err(io::Error::other("a service file changed during erase"));
        }
        Ok(())
    }

    fn remove(&self, root: &RemovalRoot) -> io::Result<()> {
        self.verify(root)?;
        let Some((file, facts)) = &self.original else {
            return Ok(());
        };
        let name = self
            .path
            .strip_prefix(root.path())
            .map_err(io::Error::other)?;
        let removed = root
            .held()?
            .remove_regular_file_while(root.path(), name, file, || {
                root.verify()?;
                Ok(file_facts_of(file)? == *facts)
            })?;
        if !removed {
            return Err(io::Error::other("a service file changed before removal"));
        }
        Ok(())
    }
}

// A previous notice can still await desktop acknowledgment. Never replace another
// kind of entry or publish the notice in a new directory at the old path.
fn notify_desktop(root: &RemovalRoot) -> io::Result<()> {
    let data = root.path();
    let name = Path::new(DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME);
    let held = root.held()?;
    let published = held.write_regular_file_while(
        data,
        name,
        ReplacementMode::Exact(0o600),
        |_| Ok(()),
        || {
            root.verify()?;
            match held.open_isolated_file(data, name)? {
                None => Ok(RegularFileChange::Create),
                Some((_, existing)) if existing.size == 0 => Ok(RegularFileChange::Replace),
                Some(_) => Err(io::ErrorKind::InvalidData.into()),
            }
        },
    )?;
    if !published {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    held.flush(data)
}

/// Delete only the selected service entries. Keep the database for a retry if a
/// guest wait exposed changed storage. The desktop clears its data on seeing the notice.
pub(super) fn delete(selection: EraseStorage) -> Result<(), DataFolderLeft> {
    let root = selection.lock.root();
    let data = root.path();
    let mut entries = Vec::new();
    let cleanup = || -> io::Result<()> {
        check_selected(root, &selection.trees)?;
        for file in &selection.files {
            file.verify(root)?;
        }
        for tree in selection.trees {
            root.verify()?;
            let path = tree.path().to_owned();
            if let Err(source) = tree.remove() {
                entries.push(DataFolderEntryLeft { path, source });
            }
        }
        for source in root.held()?.remove_atomic_write_leftovers(data, |target| {
            selection
                .files
                .iter()
                .any(|file| file.path == data.join(target))
        }) {
            entries.push(DataFolderEntryLeft {
                path: data.to_owned(),
                source,
            });
        }
        for file in selection.files {
            if !entries.is_empty() {
                break;
            }
            root.verify()?;
            if let Err(source) = file.remove(root) {
                entries.push(DataFolderEntryLeft {
                    path: file.path,
                    source,
                });
            }
        }
        if entries.is_empty() {
            notify_desktop(root)?;
        }
        root.verify()
    };
    if let Err(source) = cleanup() {
        entries.push(DataFolderEntryLeft {
            path: data.to_owned(),
            source,
        });
    }
    if entries.is_empty() {
        Ok(())
    } else {
        Err(DataFolderLeft { entries })
    }
}
