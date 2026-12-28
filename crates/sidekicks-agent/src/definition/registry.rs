//! One serial order for file changes, editor writes and the whole lists sent to subscribers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::agent::definition::refusal::AgentDefinitionUpdateRefusedDetails;
use sidekicks_contracts::agent::definition::{
    AgentDefinitionId, AgentDefinitionListEntry, AgentDefinitionOrigin, AgentDefinitionScope,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::record::Record;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::file::AgentFileWriteError;
use super::memory::memory_folder;
use super::store::{
    AgentDefinitionStore, AgentDefinitionStoreError, DefinitionOrigin, StoredDefinition,
};
use crate::errors::AgentDefinitionRefusal;
use crate::skill::SkillLibrary;
use crate::skill::refresh::{ReloadReply, watch_changes};
use crate::skill::visibility::Visibility;

mod files;
pub(crate) mod recovery;
pub(crate) mod scan;
pub(crate) mod source;
mod transfer;
pub(crate) mod write;

pub use transfer::export_library;

type Entries = Arc<Vec<AgentDefinitionListEntry>>;

#[derive(Debug, thiserror::Error)]
#[error("The registry stopped.")]
struct RegistryStopped(#[source] mpsc::error::SendError<ReloadReply>);

/// The saved agents on this machine, using the skill library's home and project watch.
pub struct DefinitionRegistry {
    store: AgentDefinitionStore,
    data_folder: PathBuf,
    library: Arc<SkillLibrary>,
    writes: Mutex<()>,
    entries: watch::Sender<Entries>,
    reloads: mpsc::Sender<ReloadReply>,
}

impl DefinitionRegistry {
    /// Reads the attached roots before serving edits. A lost notice triggers a complete rescan.
    pub async fn start(
        library: Arc<SkillLibrary>,
        pool: Arc<DatabaseReadPool>,
        writer: Arc<DatabaseWriter>,
        data_folder: PathBuf,
        stop: CancellationToken,
    ) -> Result<Arc<Self>, HandlerError> {
        let mut notices = library.observe_definitions();
        let changes = library.watch();
        let (reloads, requests) = mpsc::channel(1);
        let registry = Arc::new(Self {
            store: AgentDefinitionStore::new(pool, writer),
            data_folder,
            library,
            writes: Mutex::new(()),
            entries: watch::Sender::new(Arc::default()),
            reloads,
        });
        let weak = Arc::downgrade(&registry);
        registry
            .library
            .agents
            .set(weak.clone())
            .expect("The daemon starts the saved agent registry once");
        registry.refresh(None, &[]).await?;
        tokio::spawn(watch_changes(
            Arc::downgrade(&registry.library),
            changes,
            requests,
            stop.clone(),
        ));
        tokio::spawn(async move {
            loop {
                let (distribution, paths) = tokio::select! {
                    ()=stop.cancelled()=>break,
                    notice=notices.recv()=>match notice {
                        Ok(paths)=>paths,
                        Err(broadcast::error::RecvError::Lagged(_))=>(None,Vec::new()),
                        Err(broadcast::error::RecvError::Closed)=>break,
                    }
                };
                let Some(registry) = weak.upgrade() else {
                    break;
                };
                if let Err(error) = registry.refresh(distribution.as_ref(), &paths).await {
                    tracing::error!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "Could not refresh saved agents"
                    );
                }
            }
        });
        Ok(registry)
    }

    /// Follows complete, ordered snapshots, including the one already available.
    pub fn subscribe(&self) -> watch::Receiver<Entries> {
        self.entries.subscribe()
    }

    /// Rereads both libraries before asking the providers to reload their lists.
    pub async fn reload(&self) -> Result<(), HandlerError> {
        let (reply, result) = oneshot::channel();
        self.reloads
            .send(reply)
            .await
            .map_err(|error| internal(RegistryStopped(error)))?;
        result.await.map_err(internal)?
    }

    /// Apply settings to the last published files without a second scan or a database write.
    pub(crate) async fn refresh_visibility(&self) -> bool {
        let _guard = self.writes.lock().await;
        let visibility = self.library.visibility();
        self.entries.send_if_modified(|entries| {
            let mut updated = None;
            for (index, row) in entries.iter().enumerate() {
                let (disabled, exceptions) = visibility.agent_visibility(
                    row.place.as_ref(),
                    row.origin_provider.as_ref(),
                    row.project_id,
                    row.name.as_str(),
                );
                if row.disabled_in_provider != disabled || row.project_visibility != exceptions {
                    let rows = updated.get_or_insert_with(|| entries.as_ref().clone());
                    rows[index].disabled_in_provider = disabled;
                    rows[index].project_visibility = exceptions;
                }
            }
            let Some(rows) = updated else { return false };
            *entries = Arc::new(rows);
            true
        })
    }

    /// Pair the published names with the settled records of this project and distribution.
    /// No registry write can change a binding between the two reads.
    pub(super) async fn session_entries(
        &self,
        session_id: SessionId,
    ) -> Result<(Vec<StoredDefinition>, Entries), AgentDefinitionStoreError> {
        let _guard = self.writes.lock().await;
        let rows = AgentDefinitionStore::list(&self.store.pool, Some(session_id)).await?;
        Ok((rows, self.entries.borrow().clone()))
    }

    /// The current published copy, including its provider-specific call forms.
    pub(crate) fn published(
        &self,
        id: AgentDefinitionId,
    ) -> Result<AgentDefinitionListEntry, HandlerError> {
        self.entries
            .borrow()
            .iter()
            .find(|entry| entry.definition_id == id)
            .cloned()
            .ok_or_else(|| refused(AgentDefinitionRefusal::NotFound { definition_id: id }))
    }

    async fn publish(&self) -> Result<(), HandlerError> {
        let mut rows = AgentDefinitionStore::list(&self.store.pool, None)
            .await
            .map_err(store_error)?;
        let roots = self.roots().await?;
        let guests = self.library.guest_homes().await;
        let visibility = self.library.visibility();
        let mut names = transfer::DefinitionNames::from_rows(&rows);
        rows.retain(|row| {
            row.place
                .distribution
                .as_ref()
                .is_none_or(|place| guests.iter().any(|(p, _)| p == place))
                && (row.place.project_id.is_none()
                    || roots.iter().any(|root| {
                        root.place == row.place
                            && (row.is_orphaned || root.contains(&row.source_path))
                    }))
        });
        let mut forms = super::pack::call_forms(self.library.providers(), &rows);
        let entries = rows
            .into_iter()
            .map(|row| {
                let base = roots
                    .iter()
                    .find(|root| root.place == row.place)
                    .map_or(Path::new(""), |root| root.base.as_path());
                let copy_name = (!row.is_orphaned)
                    .then(|| names.copy_name(&row.place, &row.fields.name))
                    .transpose()?;
                let mut entry = self.entry(row, &visibility, base)?;
                entry.call_forms = forms.remove(&entry.definition_id).unwrap_or_default();
                entry.copy_name = copy_name;
                Ok::<_, HandlerError>(entry)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let changed = self.entries.send_if_modified(|current| {
            if **current == entries {
                return false;
            }
            *current = Arc::new(entries);
            true
        });
        if changed {
            self.library.refresh_packs();
        }
        Ok(())
    }

    fn entry(
        &self,
        row: StoredDefinition,
        visibility: &Visibility,
        base: &Path,
    ) -> Result<AgentDefinitionListEntry, HandlerError> {
        let memory_name = super::memory::memory_name(&row.place.origin, &row.fields.name);
        let (origin, origin_provider, plugin_name) = match row.place.origin {
            DefinitionOrigin::Ours => (AgentDefinitionOrigin::Ours, None, None),
            DefinitionOrigin::Provider(provider) => {
                (AgentDefinitionOrigin::Provider, Some(provider), None)
            }
            DefinitionOrigin::Plugin(plugin) => (
                AgentDefinitionOrigin::Plugin,
                None,
                Some(
                    sidekicks_contracts::agent::definition::ToolName::new(
                        plugin.as_str().to_owned(),
                    )
                    .map_err(internal)?,
                ),
            ),
        };
        let fields = row.fields;
        let (disabled_in_provider, project_visibility) = visibility.agent_visibility(
            row.place.distribution.as_ref(),
            origin_provider.as_ref(),
            row.place.project_id,
            fields.name.as_str(),
        );
        let memory_path = fields
            .memory_scope
            .map(|scope| {
                let root = row.place.project_id.map_or(Path::new(""), |_| base);
                if row.place.distribution.is_some()
                    && scope != sidekicks_contracts::agent::definition::AgentMemoryScope::User
                {
                    let relative =
                        memory_folder(&self.data_folder, Path::new(""), &memory_name, scope);
                    let relative = sidekicks_platforms::PathRules::NATIVE.posix_form(&relative);
                    if root.as_os_str().is_empty() {
                        return FilesystemPath::new(relative).map_err(internal);
                    }
                    return filesystem_path(&crate::wsl::child(
                        row.place.distribution.as_ref(),
                        root,
                        &relative,
                    ));
                }
                let path = memory_folder(&self.data_folder, root, &memory_name, scope);
                filesystem_path(&path)
            })
            .transpose()?;
        Ok(AgentDefinitionListEntry {
            definition_id: row.definition_id,
            call_forms: Record::default(),
            copy_name: None,
            name: fields.name,
            description: fields.description,
            icon: fields.icon,
            accent_hue: fields.accent_hue,
            bindings: fields.bindings,
            instructions: fields.instructions,
            goal: fields.goal,
            native_provider: fields.native.map(|native| native.access.provider_name),
            tool_allowlist: fields.tool_allowlist,
            turn_cap: fields.turn_cap,
            hooks: fields.hooks,
            memory_scope: fields.memory_scope,
            memory_path,
            created_at: row.created_at,
            updated_at: row.updated_at,
            origin,
            origin_provider,
            plugin_name,
            scope: if row.place.project_id.is_some() {
                AgentDefinitionScope::Project
            } else {
                AgentDefinitionScope::Global
            },
            project_id: row.place.project_id,
            source_path: filesystem_path(&row.source_path)?,
            place: row.place.distribution,
            orphaned: row.is_orphaned,
            disabled_in_provider,
            project_visibility,
            load_errors: row.load_errors,
        })
    }
}

fn filesystem_path(path: &Path) -> Result<FilesystemPath, HandlerError> {
    FilesystemPath::new(path.to_string_lossy().into_owned()).map_err(internal)
}

fn store_error(error: AgentDefinitionStoreError) -> HandlerError {
    match error {
        AgentDefinitionStoreError::Canceled => HandlerError::Canceled,
        AgentDefinitionStoreError::Refused(refusal) => refused(refusal),
        AgentDefinitionStoreError::Database(_) | AgentDefinitionStoreError::Pool(_) => {
            unreadable(error)
        }
        AgentDefinitionStoreError::Write(_)
        | AgentDefinitionStoreError::Json(_)
        | AgentDefinitionStoreError::DeleteFile { .. } => internal(error),
    }
}

fn file_error(error: AgentFileWriteError) -> HandlerError {
    unreadable(error.failure)
}

fn unreadable(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> HandlerError {
    let refusal = AgentDefinitionRefusal::Unreadable;
    DomainError::new(refusal.to_string(), refusal.code())
        .with_source(source)
        .into()
}

fn refused(refusal: AgentDefinitionRefusal) -> HandlerError {
    let failure = DomainError::new(refusal.to_string(), refusal.code());
    match refusal {
        AgentDefinitionRefusal::UpdateRefused {
            definition_id,
            reason,
        } => failure.with_detail(AgentDefinitionUpdateRefusedDetails {
            definition_id,
            reason,
        }),
        AgentDefinitionRefusal::NotFound { definition_id } => {
            failure.with_detail(serde_json::json!({"definitionId":definition_id}))
        }
        AgentDefinitionRefusal::NameConflict {
            name,
            existing_definition_id,
        } => failure.with_detail(
            serde_json::json!({"name":name,"existingDefinitionId":existing_definition_id}),
        ),
        AgentDefinitionRefusal::Unreadable => failure,
    }
    .into()
}

fn internal(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> HandlerError {
    HandlerError::Internal(error.into())
}
