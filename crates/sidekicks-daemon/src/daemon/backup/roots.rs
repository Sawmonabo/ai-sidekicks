//! The places the mirror keeps, listed afresh at each run: the machine's settings file, the chats'
//! managed workspaces, the agent memory folder, the artifact store, whose payloads the restored
//! database names, every session's storage folder, with its checkpoint copies and capture folders,
//! each conversation folder its provider's descriptor names in every account home the app manages
//! and in each provider's switching home, the clones each session kept on another volume, copied
//! from that volume while it is mounted and restored as plain copies into the data folder, and each
//! workflow run's capture folders. No root is wider than what it keeps, since a restore removes
//! from a place whatever its copy lacks.

use std::collections::{BTreeSet, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_agent::definition::file::ours::own_agent_folder;
use sidekicks_agent::skill::OWN_ROOT;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::UuidTextForm;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::{HeldFolder, RegularFileOpen, file_facts_of, open_regular_file};
use sidekicks_provider::account::credential_home::marks::is_minted_id;
use sidekicks_provider::account::credential_home::{HomePresence, home_path};
use sidekicks_provider::account::homes::{
    AccountHome, account_home_conversation_folders, backup_account_homes, query_account_homes,
    switching_homes,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_recovery::database_file::restore::MACHINE_SETTINGS_ROOT;
use sidekicks_session::checkpoints::shadows::large_folder;
use sidekicks_session::checkpoints::store::shadows::{
    VolumeFolder, every_volume_folder, registered_clone_names,
};
use sidekicks_session::checkpoints::volume_folders::{
    VolumeFolderState, read_volume_folder, restored_clone_folder, restored_clones_folder,
};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::scheduler::budget::run_blocking;
use sidekicks_store::backup_mirror::{
    MIRROR_FOLDER_NAME, MIRROR_ROOTS_FILE_NAME, MirrorDirectory, MirrorRoot, MirrorRootError,
    prepare_mirror_folder,
};
use sidekicks_store::data_folder::{
    agent_memory_folder, data_folder, project_memory_folder, session_storage_root,
    workflow_run_folder,
};
use sidekicks_workflow::runs::deletion::live_run_captures;
use sidekicks_workspace::git::turn_snapshot::capture_folder::CAPTURES_SEGMENT;
use sidekicks_workspace::managed::service::managed_workspaces_folder;

use crate::daemon::artifact_methods::ARTIFACTS_FOLDER_NAME;
use crate::daemon::backup::run::MirrorRootsReader;
use crate::daemon::machine_settings::file::machine_settings_file_path;
use crate::provider_table::PROVIDERS;

/// A place the mirror would keep that is no root under the home folder.
#[derive(Debug, thiserror::Error)]
#[error("the kept place {} is refused", place.display())]
struct KeptPlaceRefused {
    place: PathBuf,
    #[source]
    source: MirrorRootError,
}

/// The account, volume and run selections in the copied database. Both the native
/// mirror and every guest copy use this selection through the whole run.
pub(crate) struct MirrorSources {
    mirror: PathBuf,
    runs: Vec<(WorkflowDefinitionId, WorkflowRunId)>,
    pub(super) accounts: Vec<AccountHome>,
    pub(super) volumes: Vec<RegisteredClones>,
}

/// One folder and the live clone names from the same database generation.
#[derive(Clone)]
pub(super) struct RegisteredClones {
    pub(super) folder: VolumeFolder,
    pub(super) names: Arc<BTreeSet<UuidTextForm>>,
}

impl MirrorSources {
    pub(super) fn read(
        data: &Path,
        database: &Path,
        store: &rusqlite::Connection,
    ) -> io::Result<Self> {
        let backups = database
            .parent()
            .and_then(Path::parent)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let accounts = query_account_homes(store).map_err(io::Error::other)?;
        let mut names = registered_clone_names(store).map_err(io::Error::other)?;
        let volumes = every_volume_folder(store)
            .map_err(io::Error::other)?
            .into_iter()
            .filter_map(|folder| {
                let names = Arc::new(names.remove(&folder.folder_id)?);
                Some(RegisteredClones { folder, names })
            })
            .collect();
        if !names.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(Self {
            mirror: backups.join(MIRROR_FOLDER_NAME),
            runs: live_run_captures(store).map_err(io::Error::other)?,
            accounts: backup_account_homes(data, accounts)?,
            volumes,
        })
    }
}

/// Lists, at each run, the places the mirror keeps under `home_folder` using
/// the generation's account and volume owners and each provider's declared
/// conversation folders. The listing fails when the accounts or the
/// folders cannot be read, when the folders' state reads do not finish, or with
/// [`io::ErrorKind::InvalidData`] naming a place that is not under `home_folder`.
pub(crate) fn mirror_roots_reader(
    home_folder: PathBuf,
    providers: Arc<ProviderRegistry>,
) -> MirrorRootsReader {
    Arc::new(move |sources| {
        let home_folder = home_folder.clone();
        let providers = Arc::clone(&providers);
        async move { read_mirror_roots(&home_folder, sources, providers).await }.boxed()
    })
}

fn fixed_places(home_folder: &Path) -> Vec<(String, PathBuf)> {
    let data_folder = data_folder(home_folder);
    vec![
        (
            MACHINE_SETTINGS_ROOT.to_owned(),
            machine_settings_file_path(home_folder),
        ),
        (
            "workspaces".to_owned(),
            managed_workspaces_folder(home_folder),
        ),
        ("agent-memory".to_owned(), agent_memory_folder(&data_folder)),
        (
            "project-memory".to_owned(),
            project_memory_folder(&data_folder),
        ),
        ("agents".to_owned(), own_agent_folder(home_folder)),
        ("skills".to_owned(), home_folder.join(OWN_ROOT)),
        (
            "artifacts".to_owned(),
            data_folder.join(ARTIFACTS_FOLDER_NAME),
        ),
        ("sessions".to_owned(), session_storage_root(&data_folder)),
    ]
}

/// Derives the home of a managed account. Its id must name one folder on either system.
pub(super) fn account_folder(data: &Path, account: &ProviderAccountId) -> Option<PathBuf> {
    is_minted_id(account).then(|| home_path(data, account))
}

/// The mirror can outlive an account or a run in a particular database generation. Derive
/// destinations from the same owners as the writer, without trusting stored paths.
pub(super) fn permits_restore(home: &Path, root: &MirrorRoot) -> bool {
    let place = root.place(home);
    let name = root.name();
    if fixed_places(home)
        .iter()
        .any(|(key, path)| key == name && *path == place)
    {
        return true;
    }
    let data = data_folder(home);
    let text_at = |depth| place.ancestors().nth(depth)?.file_name()?.to_str();
    if let (Some(definition), Some(run)) = (text_at(3), text_at(1))
        && let (Ok(definition), Ok(run)) = (
            WorkflowDefinitionId::new(definition),
            WorkflowRunId::new(run),
        )
        && name == format!("workflow-captures-{definition}-{run}")
    {
        return place == workflow_run_folder(&data, &definition, &run).join(CAPTURES_SEGMENT);
    }
    if let (Some(session), Some(volume)) = (text_at(1), text_at(0))
        && let Ok(session) = SessionId::new(session)
        && volume.len() == 64
        && volume
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && name == format!("restored-clones-{}-{volume}", session.text().as_str())
    {
        return place == restored_clones_folder(&data, &session).join(volume);
    }
    for provider in PROVIDERS {
        for parts in provider.account_home_conversation_folders {
            if parts.is_empty() {
                continue;
            }
            let mut folder = if let Some(account) = text_at(parts.len())
                && name == format!("account-{account}-{}", parts.join("-"))
                && let Some(id) = ProviderAccountId::new(account.to_owned())
                && let Some(folder) = account_folder(&data, &id)
            {
                folder
            } else if let Some(folder) = provider.switching_home_folder
                && name == format!("switching-{}-{}", provider.id, parts.join("-"))
            {
                data.join(folder)
            } else {
                continue;
            };
            folder.extend(parts.iter().copied());
            if place == folder {
                return true;
            }
        }
    }
    false
}

// An unavailable driver cannot select any folders. Retain the previous
// listing under its exact account id without opening the account itself.
fn keep_unavailable(
    mirror: &Path,
    home: &Path,
    unavailable: &HashSet<ProviderAccountId>,
    roots: &mut Vec<MirrorRoot>,
) -> io::Result<()> {
    prepare_mirror_folder(mirror)?;
    let file = match open_regular_file(mirror, Path::new(MIRROR_ROOTS_FILE_NAME))? {
        RegularFileOpen::Opened(file) if file_facts_of(&file)?.link_count == 1 => file,
        RegularFileOpen::Gone => return Ok(()),
        RegularFileOpen::Opened(_) | RegularFileOpen::Link | RegularFileOpen::SpecialFile => {
            return Err(io::ErrorKind::InvalidData.into());
        }
    };
    let data = data_folder(home);
    let previous: Vec<MirrorRoot> = serde_json::from_reader(io::BufReader::new(file))?;
    for root in previous {
        if root.name().starts_with("switching-")
            && root.place(home).starts_with(&data)
            && !roots.iter().any(|known| known.name() == root.name())
        {
            roots.push(root.kept_as_is());
            continue;
        }
        let Some(id) = root
            .name()
            .strip_prefix("account-")
            .and_then(|name| name.split_once('-'))
            .and_then(|(account, _)| ProviderAccountId::new(account.to_owned()))
        else {
            continue;
        };
        if unavailable.contains(&id) && root.place(home).starts_with(home_path(&data, &id)) {
            roots.push(root.kept_as_is());
        }
    }
    Ok(())
}

async fn read_mirror_roots(
    home_folder: &Path,
    sources: Arc<MirrorSources>,
    providers: Arc<ProviderRegistry>,
) -> io::Result<Vec<MirrorRoot>> {
    let data_folder = data_folder(home_folder);
    let places = fixed_places(home_folder);
    let inventory = Arc::clone(&sources);
    let data = data_folder.clone();
    let home = home_folder.to_owned();
    let mut roots = run_blocking(move || {
        let root = |name, place: PathBuf| {
            MirrorRoot::under_home(name, &home, &place).map_err(|source| refused(place, source))
        };
        let mut roots = places
            .into_iter()
            .map(|(name, place)| {
                let sessions = place == session_storage_root(&data);
                let location = root(name, place)?;
                Ok(if sessions {
                    location.session_clones(large_folder(Path::new("")))
                } else {
                    location
                })
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut unavailable = HashSet::new();
        for account in &inventory.accounts {
            let id = ProviderAccountId::new(account.account_id.clone())
                .filter(is_minted_id)
                .ok_or(io::ErrorKind::InvalidData)?;
            let provider =
                ProviderId::new(account.provider.clone()).ok_or(io::ErrorKind::InvalidData)?;
            let Ok(descriptor) = providers.descriptor(&provider) else {
                unavailable.insert(id);
                continue;
            };
            let owner = account.credential_home();
            let presence = owner.presence(&data, &id, Some(descriptor))?;
            for (components, folder) in account_home_conversation_folders(descriptor, &account.home)
            {
                let name = format!("account-{}-{}", account.account_id, components.join("-"));
                let location = root(name, folder.clone())?;
                roots.push(if presence == HomePresence::Missing {
                    location.kept_as_is()
                } else {
                    let selected =
                        MirrorDirectory::select(&data, &folder)?.ok_or(io::ErrorKind::NotFound)?;
                    selected.require_owner(&account.home, owner.identity()?.configuration())?;
                    location.selected(selected)
                });
            }
            if owner.presence(&data, &id, Some(descriptor))? != presence {
                return Err(io::Error::other("the account changed during backup"));
            }
        }
        for switching in switching_homes(&providers, &data) {
            let provider =
                ProviderId::new(switching.provider).expect("a registered provider has a valid id");
            let descriptor = providers.descriptor(&provider).map_err(io::Error::other)?;
            for (components, folder) in
                account_home_conversation_folders(descriptor, &switching.home)
            {
                let name = format!("switching-{}-{}", descriptor.id, components.join("-"));
                let location = root(name, folder.clone())?;
                roots.push(match MirrorDirectory::select(&data, &folder)? {
                    Some(selected) => location.selected(selected),
                    None => location.kept_as_is(),
                });
            }
        }
        keep_unavailable(&inventory.mirror, &home, &unavailable, &mut roots)?;
        Ok::<_, io::Error>(roots)
    })
    .await
    .map_err(io::Error::other)??;
    let volume_home = home_folder.to_owned();
    let workflows = Arc::clone(&sources);
    let volume_data = data_folder.clone();
    let volume_folders = run_blocking(move || {
        sources
            .volumes
            .iter()
            // Guest volumes are streamed with their distribution. Never stat Linux paths here.
            .filter(|entry| !matches!(entry.folder.place, Some(Place::Wsl(_))))
            .map(|entry| {
                volume_clone_root(
                    &volume_home,
                    &volume_data,
                    &entry.folder,
                    Arc::clone(&entry.names),
                    read_volume_folder(&entry.folder),
                )
            })
            .collect::<io::Result<Vec<_>>>()
    })
    .await
    .map_err(io::Error::other)??;
    roots.extend(volume_folders);
    let workflows_home = home_folder.to_path_buf();
    let workflows_data_folder = data_folder.clone();
    let workflow_roots = run_blocking(move || {
        workflow_capture_roots(&workflows_home, &workflows_data_folder, &workflows.runs)
    })
    .await
    .map_err(io::Error::other)??;
    roots.extend(workflow_roots);
    Ok(roots)
}

// One root per workflow run's folder in `data_folder` that holds a captures folder, named for its
// workflow and its run, its place that captures folder alone, since the run's folder and the
// workflows' folder also hold the run's working files and each version's packages. Blocking.
fn workflow_capture_roots(
    home: &Path,
    data_folder: &Path,
    runs: &[(WorkflowDefinitionId, WorkflowRunId)],
) -> io::Result<Vec<MirrorRoot>> {
    let mut roots = Vec::new();
    for (definition, run) in runs {
        let captures = workflow_run_folder(data_folder, definition, run).join(CAPTURES_SEGMENT);
        if HeldFolder::open_stored(data_folder, &captures)
            .none_if_missing()?
            .is_none()
        {
            continue;
        }
        let name = format!("workflow-captures-{definition}-{run}");
        let root = MirrorRoot::under_home(name, home, &captures)
            .map_err(|source| refused(captures, source))?;
        roots.push(root);
    }
    Ok(roots)
}

// The listing's failure for `place`, which `source` refused as a root.
fn refused(place: PathBuf, source: MirrorRootError) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        KeptPlaceRefused { place, source },
    )
}

/// Prefer the registered disk. A mounted source checks restored copies only
/// for missing names. A changed owner or unreadable entry fails.
pub(super) fn clone_source(
    data: &Path,
    restored: &Path,
    volume: &VolumeFolder,
    names: Arc<BTreeSet<UuidTextForm>>,
    state: (VolumeFolderState, Option<HeldFolder>),
) -> io::Result<Option<MirrorDirectory>> {
    match state {
        (VolumeFolderState::Mounted { is_present: true }, Some(held)) => {
            let path = Path::new(volume.folder.as_str());
            let source = MirrorDirectory::volume_clones(path, &volume.volume_id, &held)?;
            Ok(Some(
                source.registered_clones(names, Some((data, restored))),
            ))
        }
        (
            VolumeFolderState::Mounted { is_present: false }
            | VolumeFolderState::Absent
            | VolumeFolderState::OtherUser,
            None,
        ) => Ok(MirrorDirectory::restored_clones(data, restored)?
            .map(|source| source.registered_clones(names, None))),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

fn volume_clone_root(
    home: &Path,
    data_folder: &Path,
    volume_folder: &VolumeFolder,
    names: Arc<BTreeSet<UuidTextForm>>,
    state: io::Result<(VolumeFolderState, Option<HeldFolder>)>,
) -> io::Result<MirrorRoot> {
    let session_id = &volume_folder.session_id;
    let place = restored_clone_folder(
        data_folder,
        session_id,
        &volume_folder.volume_id,
        volume_folder.folder_id,
    );
    let folder_name = place
        .file_name()
        .and_then(OsStr::to_str)
        .expect("a restored clone folder ends in its registration's hex name");
    let name = format!(
        "restored-clones-{}-{folder_name}",
        session_id.text().as_str()
    );
    let root = MirrorRoot::under_home(name, home, &place)
        .map_err(|source| refused(place.clone(), source))?;
    match state.and_then(|state| {
        clone_source(
            data_folder,
            &place,
            volume_folder,
            Arc::clone(&names),
            state,
        )
    }) {
        Ok(Some(directory)) if directory.path() == place => Ok(root.selected(directory)),
        Ok(Some(directory)) => Ok(root.copied_from(directory)),
        Ok(None) => Ok(root.retaining_clones(names)),
        Err(error) => {
            tracing::warn!(
                folder = volume_folder.folder.as_str(),
                error = &error as &(dyn Error + 'static),
                "a session's volume folder could not be read, so its registered copies are kept"
            );
            Ok(root.retaining_clones(names))
        }
    }
}

#[cfg(test)]
mod tests;
