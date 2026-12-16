//! A watch batch touches only the files it names. A removed directory or lost feed
//! reconciles the corresponding subtree, without making directories in a checkout.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::agent::definition::ProviderLoadError;
use sidekicks_contracts::name_fold::fold_name;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::registry::HandlerError;

use super::{DefinitionRegistry, internal, store_error};
use crate::definition::file::ours::own_agent_folder;
use crate::definition::file::{AgentFileRecord, load_failure};
use crate::definition::store::{
    AgentDefinitionStore, DefinitionOrigin, DefinitionPlace, StoredDefinition,
};
use crate::wsl::{self, Descriptors, Work};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;

const DUPLICATE_NAME: &str = "Another sidekick in this folder has the same name.";

struct Revision {
    place: DefinitionPlace,
    path: PathBuf,
    fields: AgentFileRecord,
    errors: Vec<ProviderLoadError>,
    old: Option<StoredDefinition>,
}

/// Files of one format at one origin and scope.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Root {
    pub(super) folder: PathBuf,
    pub(super) place: DefinitionPlace,
    extension: String,
}

impl Root {
    pub(super) fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.folder)
            && path
                .extension()
                .is_some_and(|ext| ext == self.extension.as_str())
    }

    async fn collect(&self, changed: &[PathBuf]) -> Result<Vec<PathBuf>, HandlerError> {
        let mut pending =
            if changed.is_empty() || changed.iter().any(|path| self.folder.starts_with(path)) {
                vec![self.folder.clone()]
            } else {
                changed
                    .iter()
                    .filter(|path| path.starts_with(&self.folder))
                    .cloned()
                    .collect()
            };
        let mut files = Vec::new();
        while let Some(path) = pending.pop() {
            let metadata = match tokio::fs::symlink_metadata(&path).await {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(internal(error)),
            };
            if metadata.is_dir() {
                let mut entries = tokio::fs::read_dir(&path).await.map_err(internal)?;
                while let Some(entry) = entries.next_entry().await.map_err(internal)? {
                    pending.push(entry.path());
                }
            } else if self.contains(&path) && (metadata.is_file() || metadata.is_symlink()) {
                files.push(path);
            }
        }
        files.sort();
        files.dedup();
        Ok(files)
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Collect {
    root: Root,
    changed: Vec<PathBuf>,
}

impl Work for Collect {
    const KIND: wsl::Kind = wsl::Kind::Definitions;
    type Output = Vec<PathBuf>;

    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        self.root.collect(&self.changed).await
    }
}

impl DefinitionRegistry {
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

    pub(crate) async fn refresh(
        &self,
        distribution: Option<&WslPlace>,
        changed: &[PathBuf],
    ) -> Result<(), HandlerError> {
        let _guard = self.writes.lock().await;
        let roots = self.roots().await?;
        self.refresh_at(distribution, changed, &roots).await?;
        if distribution.is_none() && changed.is_empty() {
            for (place, _) in self.library.guest_homes().await {
                if let Err(error) = self.refresh_at(Some(&place), &[], &roots).await {
                    tracing::warn!(%error,distro=place.distro.as_str(),"Failed to refresh saved agents");
                }
            }
        }
        self.publish().await
    }

    async fn refresh_at(
        &self,
        distribution: Option<&WslPlace>,
        changed: &[PathBuf],
        roots: &[Root],
    ) -> Result<(), HandlerError> {
        if distribution.is_some()
            && !roots
                .iter()
                .any(|r| r.place.distribution.as_ref() == distribution)
        {
            return Ok(());
        }
        let rows = AgentDefinitionStore::list(&self.store.pool, None)
            .await
            .map_err(store_error)?;
        let mut attached = BTreeMap::new();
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
            if changed.is_empty() || changed.iter().any(|path| row.source_path.starts_with(path)) {
                attached.insert(row.source_path.clone(), row);
            } else if row.load_errors.as_slice().is_empty() {
                occupied.insert((row.place, fold_name(row.fields.name.as_str())));
            } else if row
                .load_errors
                .as_slice()
                .first()
                .is_some_and(|error| error.reason.as_str() == DUPLICATE_NAME)
            {
                // A name held by a file that just moved may now be free.
                revisions.push(Revision {
                    place: row.place.clone(),
                    path: row.source_path.clone(),
                    fields: row.fields.clone(),
                    errors: Vec::new(),
                    old: Some(row),
                });
            }
        }
        for root in roots
            .iter()
            .filter(|root| root.place.distribution.as_ref() == distribution)
        {
            if !changed.is_empty()
                && !changed
                    .iter()
                    .any(|path| path.starts_with(&root.folder) || root.folder.starts_with(path))
            {
                continue;
            }
            let collect = Collect {
                root: root.clone(),
                changed: changed.to_owned(),
            };
            for path in wsl::execute(&self.library.spawner, distribution, vec![], collect).await? {
                let old = attached.remove(&path);
                revisions.push(self.revise(root.place.clone(), path, old, None).await?);
            }
        }
        for plugin in self.library.plugin_roots(distribution).await.iter() {
            for path in &plugin.agents {
                if !changed.is_empty() && !changed.iter().any(|prefix| path.starts_with(prefix)) {
                    continue;
                }
                let old = attached.remove(path);
                let place = DefinitionPlace {
                    distribution: distribution.cloned(),
                    origin: DefinitionOrigin::Plugin(plugin.name.clone()),
                    project_id: None,
                };
                revisions.push(
                    self.revise(place, path.clone(), old, Some(&plugin.provider))
                        .await?,
                );
            }
        }
        let mut changes = Vec::new();
        for (path, row) in attached {
            match row.place.origin {
                DefinitionOrigin::Provider(_) => {
                    changes.push(AgentDefinitionStore::orphan(row.definition_id, &path));
                }
                DefinitionOrigin::Ours | DefinitionOrigin::Plugin(_) => {
                    changes.push(AgentDefinitionStore::remove(&row));
                }
            }
        }
        // Keep the previous readable file first. Mark a colliding file for repair without
        // preventing the daemon from starting or hiding the other definitions.
        revisions.sort_by_key(|revision| {
            !revision.old.as_ref().is_some_and(|row| {
                row.load_errors.as_slice().is_empty() && row.fields.name == revision.fields.name
            })
        });
        let mut writes = Vec::new();
        for Revision {
            place,
            path,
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
            if let Some(old) = old {
                if old.fields == fields && old.load_errors.as_slice() == errors {
                    continue;
                }
                // Release every changed name inside this transaction before assigning any.
                // Two externally edited files can exchange names in the same batch.
                changes.push(AgentDefinitionStore::orphan(old.definition_id, &path));
                writes.push(
                    AgentDefinitionStore::revision(old.definition_id, &fields, &errors, false)
                        .map_err(store_error)?
                        .1,
                );
            } else {
                writes.push(
                    AgentDefinitionStore::insert(place, &path, fields, &errors)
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
        place: DefinitionPlace,
        path: PathBuf,
        old: Option<StoredDefinition>,
        plugin_provider: Option<&ProviderId>,
    ) -> Result<Revision, HandlerError> {
        let result = self
            .read_fields(
                &path,
                &place,
                plugin_provider,
                old.as_ref().map(|row| &row.fields),
            )
            .await;
        let (fields, errors) = match result {
            Ok(fields) => (fields, Vec::new()),
            Err(errors) => {
                let fields = if let Some(old) = &old {
                    old.fields.clone()
                } else {
                    let Some(failure) = errors.first() else {
                        return Err(internal("A file failed without a provider."));
                    };
                    Self::failed_fields(&path, &failure.provider)?
                };
                (fields, errors)
            }
        };
        Ok(Revision {
            place,
            path,
            fields,
            errors,
            old,
        })
    }
}
