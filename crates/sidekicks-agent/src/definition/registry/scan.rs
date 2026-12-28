//! A watch batch touches only the files it names. A removed directory or lost feed
//! reconciles the corresponding subtree, without making directories in a checkout.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::agent::definition::ProviderLoadError;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::True;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::PathRules;

use super::{DefinitionRegistry, internal, store_error};
use crate::definition::file::ours::own_agent_folder;
use crate::definition::file::{AgentFileRecord, load_failure};
use crate::definition::store::{
    AgentDefinitionStore, DefinitionOrigin, DefinitionPlace, StoredDefinition,
};
use crate::wsl::{self, Descriptors, Work};

const DUPLICATE_NAME: &str = "Another sidekick in this folder has the same name.";

pub(in crate::definition) fn duplicate_name(row: &StoredDefinition) -> bool {
    row.load_errors
        .as_slice()
        .first()
        .is_some_and(|error| error.reason.as_str() == DUPLICATE_NAME)
}

struct ScannedFile {
    place: DefinitionPlace,
    path: PathBuf,
    source_revision: Option<String>,
    fields: AgentFileRecord,
    errors: Vec<ProviderLoadError>,
    old: Option<StoredDefinition>,
}

impl ScannedFile {
    // Keep a readable holder of this folded name ahead of a new contender.
    // Repair fields retained from an unreadable file never reserve a name.
    fn keeps_name(&self) -> bool {
        self.errors.is_empty()
            && self.old.as_ref().is_some_and(|old| {
                old.load_errors.as_slice().is_empty()
                    && (old.fields.name == self.fields.name
                        || fold_name(old.fields.name.as_str())
                            == fold_name(self.fields.name.as_str()))
            })
    }
}

/// Use the desktop's UTF-16 order for every file selection. Break ties between
/// lossy names by their original spelling so enumeration order never decides.
pub(super) fn path_order(left: &Path, right: &Path) -> Ordering {
    left.to_string_lossy()
        .encode_utf16()
        .cmp(right.to_string_lossy().encode_utf16())
        .then_with(|| left.as_os_str().cmp(right.as_os_str()))
}

/// Files of one format at one origin and scope.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Root {
    pub(super) base: PathBuf,
    pub(super) folder: PathBuf,
    pub(super) place: DefinitionPlace,
    extension: String,
}

// Windows Path components split a guest file named `a\b.md` at its literal
// backslash. Only slash separates names in the guest.
fn under(path: &Path, prefix: &Path, guest: bool) -> bool {
    if !guest {
        return path.starts_with(prefix);
    }
    path.to_str()
        .zip(prefix.to_str())
        .is_some_and(|(path, prefix)| {
            path.strip_prefix(prefix.trim_end_matches('/'))
                .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
        })
}

// Compare guest spelling literally, including backslashes. For native paths
// use the platform's component comparison before admitting any alias.
pub(super) fn withheld(path: &Path, blocked: &[PathBuf], guest: bool) -> bool {
    if blocked.is_empty() {
        return false;
    }
    if guest {
        return blocked.iter().any(|prefix| under(path, prefix, true));
    }
    let components = PathRules::NATIVE.comparable_components(path);
    blocked
        .iter()
        .any(|prefix| components.starts_with(&PathRules::NATIVE.comparable_components(prefix)))
}

pub(super) fn file_leaf<'a>(path: &'a Path, place: &DefinitionPlace) -> &'a str {
    if place.distribution.is_some() {
        path.to_str()
            .and_then(|text| text.rsplit('/').next())
            .unwrap_or_default()
    } else {
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
    }
}

pub(super) fn parent_folder(path: &Path, guest: bool) -> Option<&Path> {
    if guest {
        path.to_str()?
            .rsplit_once('/')
            .map(|(base, _)| Path::new(base))
    } else {
        path.parent()
    }
}

impl Root {
    /// Watchers and pickers may use different native separators. Keep the
    /// registry root's spelling and append only ordinary names below it. Guest
    /// paths already use the guest's spelling, including literal backslashes.
    pub(super) fn listed_path(&self, path: &Path) -> Option<PathBuf> {
        if self.place.distribution.is_some() {
            let text = path.to_str()?;
            if !under(path, &self.folder, true)
                || text.starts_with("//")
                || text
                    .trim_start_matches('/')
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
            {
                return None;
            }
            return Some(path.to_owned());
        }
        let mut listed = self.folder.clone();
        for component in path.strip_prefix(&self.folder).ok()?.components() {
            let std::path::Component::Normal(name) = component else {
                return None;
            };
            // A drive prefix can appear as a normal component in a longer path.
            if Path::new(name).file_name() != Some(name) {
                return None;
            }
            listed.push(name);
        }
        Some(listed)
    }

    pub(super) fn contains(&self, path: &Path) -> bool {
        self.listed_path(path).is_some()
            && file_leaf(path, &self.place)
                .rsplit_once('.')
                .is_some_and(|(stem, ext)| !stem.is_empty() && ext == self.extension)
    }

    async fn collect(
        &self,
        changed: &[PathBuf],
        blocked: &[PathBuf],
    ) -> Result<Collected, HandlerError> {
        let mut pending =
            if changed.is_empty() || changed.iter().any(|path| self.folder.starts_with(path)) {
                vec![self.folder.clone()]
            } else {
                changed
                    .iter()
                    .filter_map(|path| self.listed_path(path))
                    .collect()
            };
        let mut files = Vec::new();
        let mut unavailable = Vec::new();
        while let Some(path) = pending.pop() {
            // A replaced entry may now be a directory. Exclude it and the
            // private backup before attempting to traverse either.
            if withheld(&path, blocked, self.place.distribution.is_some()) {
                continue;
            }
            let affected = || blocked.iter().any(|source| source.starts_with(&path));
            let metadata = match tokio::fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) if affected() => {
                    unavailable.push(path);
                    continue;
                }
                Err(error) => return Err(internal(error)),
            };
            if metadata.is_dir() {
                let mut entries = match tokio::fs::read_dir(&path).await {
                    Ok(entries) => entries,
                    Err(_) if affected() => {
                        unavailable.push(path);
                        continue;
                    }
                    Err(error) => return Err(internal(error)),
                };
                while let Some(entry) = entries.next_entry().await.map_err(internal)? {
                    if let Some(child) = self.listed_path(&entry.path()) {
                        pending.push(child);
                    }
                }
            } else if self.contains(&path) && (metadata.is_file() || metadata.is_symlink()) {
                files.push(path);
            }
        }
        files.sort_by(|left, right| path_order(left, right));
        files.dedup_by(|left, right| left.as_os_str() == right.as_os_str());
        Ok(Collected { files, unavailable })
    }
}

/// The files to reread and the folders where earlier records still need individual checks.
#[derive(Serialize, Deserialize)]
pub(crate) struct Collected {
    files: Vec<PathBuf>,
    unavailable: Vec<PathBuf>,
}

/// Select changed files below one root, excluding paths held for recovery.
#[derive(Serialize, Deserialize)]
pub(crate) struct Collect {
    root: Root,
    changed: Vec<PathBuf>,
    blocked: Vec<PathBuf>,
}

impl Work for Collect {
    const KIND: wsl::Kind = wsl::Kind::Definitions;
    type Output = Collected;

    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        self.root.collect(&self.changed, &self.blocked).await
    }
}

impl DefinitionRegistry {
    /// A readable file can be refused as a standalone role yet still supply the
    /// metadata of a declaration. Recheck only a failed load at its recorded revision.
    pub(in crate::definition) async fn check_role_source(
        &self,
        row: &StoredDefinition,
    ) -> Result<(), HandlerError> {
        let text = self.selected_text(row).await?;
        // A role declaration can supply fields absent from a discovered file.
        let _: sidekicks_provider::driver::native_helpers::AgentRoleFile<String, Option<String>> =
            toml_edit::de::from_str(&text).map_err(|error| {
                // A TOML diagnostic can include the private source line.
                tracing::debug!(span = ?error.span(), "Invalid planning role");
                internal("The planning session's role file could not be read.")
            })?;
        Ok(())
    }

    /// Read a private declaration only from its recorded revision on the selected mount.
    /// Fail if the source or its registration changed since selection.
    pub(in crate::definition) async fn selected_text(
        &self,
        row: &StoredDefinition,
    ) -> Result<String, HandlerError> {
        let unreadable = || internal("The selected sidekick file changed or could not be read.");
        let revision = row.source_revision.as_ref().ok_or_else(unreadable)?;
        let root = self
            .current_root(&row.place, Some(&row.source_path), Some(row.definition_id))
            .await?;
        self.read_source(&root.base, &root.folder, &row.source_path, &row.place)
            .await?
            .filter(|source| source.revision == *revision)
            .and_then(|source| source.text)
            .ok_or_else(unreadable)
    }

    pub(super) async fn roots(&self) -> Result<Vec<Root>, HandlerError> {
        let mut roots = Vec::new();
        let mut add = |base: &Path,
                       project_id: Option<ProjectId>,
                       distribution: Option<&WslPlace>|
         -> Result<(), HandlerError> {
            if project_id.is_some() || distribution.is_none() {
                let folder = if distribution.is_some() {
                    wsl::child(
                        distribution,
                        base,
                        &own_agent_folder(Path::new(""))
                            .to_string_lossy()
                            .replace('\\', "/"),
                    )
                } else {
                    own_agent_folder(base)
                };
                roots.push(Root {
                    base: base.to_owned(),
                    folder,
                    place: DefinitionPlace {
                        distribution: distribution.cloned(),
                        origin: DefinitionOrigin::Ours,
                        project_id,
                    },
                    extension: "md".to_owned(),
                });
            }
            for (provider, _) in self.library.providers().drivers() {
                let descriptor = self.library.providers().descriptor(provider)?;
                for relative in descriptor.agent_roots {
                    roots.push(Root {
                        base: base.to_owned(),
                        folder: wsl::child(distribution, base, relative),
                        place: DefinitionPlace {
                            distribution: distribution.cloned(),
                            origin: DefinitionOrigin::Provider(provider.clone()),
                            project_id,
                        },
                        extension: descriptor.agent_file_extension.to_owned(),
                    });
                }
            }
            Ok(())
        };
        add(self.library.home(), None, None)?;
        let guests = self.library.guest_homes().await;
        for (place, home) in &guests {
            add(home, None, Some(place))?;
        }
        let projects = self.library.projects();
        for project in projects.read_attached_roots().await.map_err(internal)? {
            let distribution = sidekicks_workspace::wsl::distribution_place(project.place.as_ref());
            if distribution.is_none_or(|place| guests.iter().any(|(p, _)| p == place))
                && !projects
                    .folder_health()
                    .is_folder_gone(project.repo_mount_id)
            {
                add(
                    &project.canonical_root,
                    Some(project.project_id),
                    distribution,
                )?;
            }
        }
        Ok(roots)
    }

    /// Reconcile changes and publish one snapshot. Fail on a read or write error.
    /// A full host scan retries guest roots independently.
    pub(crate) async fn refresh(
        &self,
        distribution: Option<&WslPlace>,
        changed: &[PathBuf],
    ) -> Result<(), HandlerError> {
        let _guard = self.writes.lock().await;
        let roots = self.roots().await?;
        self.refresh_at(distribution, changed, &roots, None).await?;
        if distribution.is_none() && changed.is_empty() {
            for (place, _) in self.library.guest_homes().await {
                if let Err(error) = self.refresh_at(Some(&place), &[], &roots, None).await {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        distro = place.distro.as_str(),
                        "Failed to refresh saved agents"
                    );
                }
            }
        }
        self.publish().await
    }

    pub(super) async fn released_name(
        &self,
        place: &DefinitionPlace,
        path: &Path,
        name: &str,
    ) -> Result<(), HandlerError> {
        let roots = self.roots().await?;
        self.refresh_at(
            place.distribution.as_ref(),
            &[path.to_owned()],
            &roots,
            Some((place, fold_name(name))),
        )
        .await
    }

    async fn refresh_at(
        &self,
        distribution: Option<&WslPlace>,
        changed: &[PathBuf],
        roots: &[Root],
        freed: Option<(&DefinitionPlace, String)>,
    ) -> Result<(), HandlerError> {
        if distribution.is_some()
            && !roots
                .iter()
                .any(|r| r.place.distribution.as_ref() == distribution)
        {
            return Ok(());
        }
        let blocked = self.recover(distribution, roots).await?;
        let rows = AgentDefinitionStore::for_scan(&self.store.pool)
            .await
            .map_err(store_error)?;
        // When a watched change may free a name, reread its contenders before
        // allowing any of them to run. A previous duplicate can itself have changed.
        let guest = distribution.is_some();
        let mut changed = changed.to_owned();
        if !changed.is_empty() {
            let mut released = rows
                .iter()
                .filter(|row| {
                    !row.is_orphaned
                        && row.place.distribution.as_ref() == distribution
                        && row.load_errors.as_slice().is_empty()
                        && changed
                            .iter()
                            .any(|path| under(&row.source_path, path, guest))
                })
                .map(|row| (&row.place, fold_name(row.fields.name.as_str())))
                .collect::<HashSet<_>>();
            released.extend(freed);
            for row in &rows {
                if !row.is_orphaned
                    && duplicate_name(row)
                    && released.contains(&(&row.place, fold_name(row.fields.name.as_str())))
                {
                    changed.push(row.source_path.clone());
                }
            }
        }
        let mut attached = HashMap::new();
        let mut occupied = HashSet::new();
        let mut revisions = Vec::new();
        for row in rows {
            if row.is_orphaned || row.place.distribution.as_ref() != distribution {
                continue;
            }
            let plugin = matches!(row.place.origin, DefinitionOrigin::Plugin(_));
            if !plugin && !roots.iter().any(|root| root.place == row.place) {
                // A detached project or missing volume says nothing about a file's deletion.
                continue;
            }
            if !withheld(&row.source_path, &blocked, guest)
                && (changed.is_empty()
                    || changed
                        .iter()
                        .any(|path| under(&row.source_path, path, guest)))
            {
                attached.insert(
                    (row.place.clone(), row.source_path.as_os_str().to_owned()),
                    row,
                );
            } else if row.load_errors.as_slice().is_empty() {
                occupied.insert((row.place, fold_name(row.fields.name.as_str())));
            }
        }
        for root in roots
            .iter()
            .filter(|root| root.place.distribution.as_ref() == distribution)
        {
            if !changed.is_empty()
                && !changed.iter().any(|path| {
                    under(path, &root.folder, guest) || under(&root.folder, path, guest)
                })
            {
                continue;
            }
            let collect = Collect {
                root: root.clone(),
                changed: changed.clone(),
                blocked: blocked.clone(),
            };
            let Collected {
                mut files,
                unavailable,
            } = wsl::execute(&self.library.spawner, distribution, vec![], collect).await?;
            // An unreadable directory containing an unresolved source is not
            // evidence of deletion. Read its known siblings individually.
            if !unavailable.is_empty() {
                files.extend(
                    attached
                        .values()
                        .filter(|row| {
                            row.place == root.place
                                && unavailable
                                    .iter()
                                    .any(|prefix| under(&row.source_path, prefix, guest))
                        })
                        .map(|row| row.source_path.clone()),
                );
                files.sort_by(|left, right| path_order(left, right));
                files.dedup_by(|left, right| left.as_os_str() == right.as_os_str());
            }
            for path in files {
                if withheld(&path, &blocked, guest) {
                    continue;
                }
                let old = attached.remove(&(root.place.clone(), path.as_os_str().to_owned()));
                revisions.push(
                    self.revise(
                        &root.base,
                        &root.folder,
                        root.place.clone(),
                        path,
                        old,
                        None,
                    )
                    .await?,
                );
            }
        }
        for plugin in &self.library.plugin_roots(distribution).await {
            for path in &plugin.agents {
                if withheld(path, &blocked, guest)
                    || (!changed.is_empty()
                        && !changed.iter().any(|prefix| under(path, prefix, guest)))
                {
                    continue;
                }
                let place = DefinitionPlace {
                    distribution: distribution.cloned(),
                    origin: DefinitionOrigin::Plugin(plugin.name.clone()),
                    project_id: None,
                };
                let old = attached.remove(&(place.clone(), path.as_os_str().to_owned()));
                let folder =
                    parent_folder(path, guest).ok_or_else(|| internal("Missing plugin folder"))?;
                revisions.push(
                    self.revise(
                        folder,
                        folder,
                        place,
                        path.clone(),
                        old,
                        Some(&plugin.provider),
                    )
                    .await?,
                );
            }
        }
        let mut changes = Vec::new();
        for row in attached.into_values() {
            match row.place.origin {
                DefinitionOrigin::Provider(_) => {
                    changes.push(AgentDefinitionStore::orphan(
                        row.definition_id,
                        &row.source_path,
                    ));
                }
                DefinitionOrigin::Ours | DefinitionOrigin::Plugin(_) => {
                    changes.push(AgentDefinitionStore::remove(&row));
                }
            }
        }
        // Keep the previous readable file first. Mark a colliding file for repair without
        // preventing the daemon from starting or hiding the other definitions.
        revisions.sort_by(|left, right| {
            right
                .errors
                .is_empty()
                .cmp(&left.errors.is_empty())
                .then_with(|| right.keeps_name().cmp(&left.keeps_name()))
                .then_with(|| path_order(&left.path, &right.path))
        });
        let mut writes = Vec::new();
        for ScannedFile {
            place,
            path,
            source_revision,
            fields,
            mut errors,
            old,
        } in revisions
        {
            if errors.is_empty()
                && !occupied.insert((place.clone(), fold_name(fields.name.as_str())))
            {
                errors = match &place.origin {
                    DefinitionOrigin::Provider(provider) => {
                        vec![load_failure(provider, DUPLICATE_NAME)]
                    }
                    DefinitionOrigin::Ours | DefinitionOrigin::Plugin(_) => self
                        .providers()
                        .iter()
                        .map(|id| load_failure(id, DUPLICATE_NAME))
                        .collect(),
                };
            }
            // A rejected file supplies no runnable configuration. Retain its provider's reason
            // and the fields needed for repair, even if another driver becomes available later.
            for error in &mut errors {
                error.source_unavailable = Some(True::default());
            }
            if let Some(old) = old {
                if old.fields == fields
                    && old.load_errors.as_slice() == errors
                    && old.source_revision == source_revision
                {
                    continue;
                }
                // Release every changed name inside this transaction before assigning any.
                // Two externally edited files can exchange names in the same batch.
                changes.push(AgentDefinitionStore::orphan(old.definition_id, &path));
                writes.push(
                    AgentDefinitionStore::revision(
                        &old,
                        &fields,
                        &errors,
                        false,
                        source_revision.as_deref(),
                    )
                    .map_err(store_error)?
                    .1,
                );
            } else {
                writes.push(
                    AgentDefinitionStore::insert(place, &path, source_revision, fields, &errors)
                        .map_err(store_error)?
                        .1,
                );
            }
        }
        changes.extend(writes);
        if let Some(place) = distribution
            && !sidekicks_platforms::wsl::running_distributions(&self.library.spawner)
                .borrow()
                .contains(place)
        {
            return Err(internal(
                "The distribution stopped before the scan completed.",
            ));
        }
        if !changes.is_empty() {
            self.store.writer.write(changes).await.map_err(internal)?;
        }
        Ok(())
    }

    async fn revise(
        &self,
        base: &Path,
        folder: &Path,
        place: DefinitionPlace,
        path: PathBuf,
        old: Option<StoredDefinition>,
        plugin_provider: Option<&ProviderId>,
    ) -> Result<ScannedFile, HandlerError> {
        let (source_revision, text) = match self.read_source(base, folder, &path, &place).await {
            Ok(Some(source)) => (
                Some(source.revision),
                source
                    .text
                    .ok_or_else(|| internal("Agent file is not UTF-8")),
            ),
            Ok(None) => (None, Err(internal("Agent file missing"))),
            Err(error) => (None, Err(error)),
        };
        let result = self.read_fields(
            text.as_deref(),
            &path,
            &place,
            plugin_provider,
            old.as_ref().map(|row| &row.fields),
        );
        let (fields, errors) = match result {
            Ok(fields) => (fields, Vec::new()),
            Err(errors) => {
                let fields = if let Some(old) = &old {
                    old.fields.clone()
                } else {
                    let Some(failure) = errors.first() else {
                        return Err(internal("A file failed without a provider."));
                    };
                    Self::failed_fields(&path, &place, &failure.provider)?
                };
                (fields, errors)
            }
        };
        Ok(ScannedFile {
            place,
            path,
            source_revision,
            fields,
            errors,
            old,
        })
    }
}
