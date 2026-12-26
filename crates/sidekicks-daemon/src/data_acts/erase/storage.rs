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
    PathRules, check_no_nested_mounts, entry_identity, real_path, remove_atomic_write_leftovers,
    remove_tree,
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
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_std::file::real_location::real_location;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::credential_store::ITEMS_FILE_NAME;
use sidekicks_store::data_folder::{
    WORKFLOWS_FOLDER_NAME, agent_memory_folder, program_link_folder, project_memory_folder,
    service_log_folder, session_packs_folder, session_storage_root, tools_folder,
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
use crate::daemon::wsl::offline::{query_installations, read_installations};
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
pub(super) async fn prepare(data: &Path) -> io::Result<()> {
    let folder = data.to_owned();
    tokio::task::spawn_blocking(move || check_storage(&folder, &folder_names())).await?
}

/// Checks storage again after the service's last write, before removing anything in a guest.
pub(super) async fn after_stop(data: &Path) -> io::Result<Vec<String>> {
    let data = data.to_owned();
    tokio::task::spawn_blocking(move || {
        let folders = folder_names();
        check_storage(&data, &folders)?;
        Ok(folders)
    })
    .await?
}

fn check_storage(data: &Path, folders: &[String]) -> io::Result<()> {
    if !entry_identity(data)?.is_folder {
        return Err(io::Error::other(
            "the service data folder is a link or a file",
        ));
    }
    crate::data_acts::provider_accounts::validate_account_homes(data)?;
    let real = real_path(data)?;
    let reader = open_account_database(data)?;
    let installations = reader
        .as_ref()
        .map(query_installations)
        .transpose()?
        .unwrap_or_default();
    check_backup_settings(data, &real, folders, &installations)?;
    if let Some(connection) = &reader {
        check_project_folders(data, &real, folders, connection, &installations)?;
    }
    check_folder_contents(data, managed_paths(data, folders))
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

/// Deletes only owned entries. The desktop clears its own data on seeing the notice.
pub(super) fn delete(data: &Path, folders: &[String]) -> Result<(), DataFolderLeft> {
    let mut entries = Vec::new();
    for path in managed_paths(data, folders) {
        if let Err(source) = remove_tree(&path) {
            entries.push(DataFolderEntryLeft { path, source });
        }
    }
    let files = file_paths(data);
    for source in remove_atomic_write_leftovers(data, |target| files.contains(&data.join(target))) {
        entries.push(DataFolderEntryLeft {
            path: data.to_owned(),
            source,
        });
    }
    for path in files {
        if let Err(source) = fs::remove_file(&path).none_if_missing() {
            entries.push(DataFolderEntryLeft { path, source });
        }
    }
    if entries.is_empty() {
        let path = data.join(DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME);
        if let Err(error) = write_and_flush(&path, b"", 0o600) {
            entries.push(DataFolderEntryLeft {
                path,
                source: io::Error::other(error),
            });
        }
    }
    if entries.is_empty() {
        Ok(())
    } else {
        Err(DataFolderLeft { entries })
    }
}
