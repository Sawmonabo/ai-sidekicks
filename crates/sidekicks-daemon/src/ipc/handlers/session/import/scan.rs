//! Discover the projects this press needs, then copy only under that same set of approvals.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::{DistroName, Place, PlacedPath, WslPlace};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::import::{
    PROVIDER_IMPORT_LIST_MAX, PROVIDER_IMPORT_REASON_MAX_LEN, ProviderImportFailure,
    ProviderImportId, ProviderImportOutcome, SessionImportPreviewResponse,
    SessionImportStartRequest,
};
use sidekicks_contracts::repo::folders::RepoMountAttachRequest;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::error::bound_provider_words;
use sidekicks_provider::driver::import::{ConversationSource, StoredConversation};
use sidekicks_provider::runtime_binding::store::read_resume_handles_of_provider;
use sidekicks_session::create::import::{ImportLeads, SessionImport};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::project::service::{
    AttachmentPreview, ProjectAttachment, project_name_of,
};
use tokio_util::sync::CancellationToken;

use super::{ImportReadError, SessionImports, internal};

type Reason = FreeFormText<PROVIDER_IMPORT_REASON_MAX_LEN>;
type Target = Result<(PathBuf, AttachmentPreview), Reason>;

pub(super) struct ImportScan {
    pub(super) preview: SessionImportPreviewResponse,
    conversations: Vec<StoredConversation>,
    folders: HashMap<PathBuf, Target>,
    already_here: usize,
    unreadable: Vec<PlacedPath>,
    _service_hold: Option<Box<dyn Send + Sync>>,
}

impl SessionImports {
    pub(super) async fn scan(&self, provider: &ProviderId) -> Result<ImportScan, HandlerError> {
        let driver = self.providers.lookup(provider)?;
        let reader = driver.conversation_reader().ok_or_else(|| {
            HandlerError::Internal("This provider has no local conversations".into())
        })?;
        let mut listing = reader.list_conversations().await.map_err(internal)?;
        let handles = listing
            .conversations
            .iter()
            .map(|conversation| conversation.provider_session_id.clone())
            .collect::<Vec<_>>();
        let listed_provider = provider.clone();
        let mut known = self
            .reads
            .read(ReadLength::Long, move |connection| {
                let mut known =
                    read_resume_handles_of_provider(connection, &listed_provider, &handles)?;
                let mut statement = connection.prepare_cached(
                    "SELECT provider_session_id FROM session_imports WHERE provider_name = ?1
                 UNION ALL SELECT conversation_id FROM left_conversations WHERE provider_name = ?1",
                )?;
                let rows = statement
                    .query_map([listed_provider.as_str()], |row| row.get::<_, String>(0))?;
                for row in rows {
                    known.insert(row?);
                }
                Ok::<_, ImportReadError>(known)
            })
            .await
            .map_err(internal)?;
        let total = listing.conversations.len();
        listing
            .conversations
            .retain(|entry| known.insert(entry.provider_session_id.clone()));
        let already_here = total - listing.conversations.len();
        let mut folders = HashMap::new();
        let mut repositories = HashSet::new();
        let mut approvals = BTreeSet::new();
        for conversation in &listing.conversations {
            let folder = &conversation.directory;
            if folders.contains_key(folder) {
                continue;
            }
            let target = self.resolve_target(folder).await;
            if let Ok((_, AttachmentPreview::New(resolved))) = &target {
                let key = repository_key(resolved);
                repositories.insert(key.clone());
                approvals.insert((key, resolved.canonical_root.clone()));
            }
            folders.insert(folder.clone(), target);
        }
        let mut digest = blake3::Hasher::new();
        digest.update(provider.as_str().as_bytes());
        for ((distro, repository), root) in approvals {
            digest.update(&[0]);
            if let Some(distro) = distro {
                digest.update(distro.as_bytes());
            }
            for path in [repository, root] {
                digest.update(&[0]);
                digest.update(path.as_os_str().as_encoded_bytes());
            }
        }
        let preview_id = ProviderImportId::new(digest.finalize().to_hex().to_string())
            .expect("a digest fits an import id");
        let unreadable = listing
            .unreadable
            .iter()
            .map(|path| wire_path(path))
            .collect::<Result<_, HandlerError>>()?;
        Ok(ImportScan {
            preview: SessionImportPreviewResponse {
                provider: provider.clone(),
                projects_to_attach: SafeInt::from_usize(repositories.len()),
                preview_id,
            },
            conversations: listing.conversations,
            folders,
            already_here,
            unreadable,
            _service_hold: listing.service_hold,
        })
    }

    async fn resolve_target(&self, directory: &Path) -> Target {
        let folder = wire_path(directory).map_err(|error| reason(&error))?;
        self.projects
            .preview_attachment(&RepoMountAttachRequest {
                local_path: folder.path,
                place: folder.place,
            })
            .await
            .map_err(|error| reason(&error))
    }

    pub(super) async fn run(
        &self,
        request: SessionImportStartRequest,
        import_id: &ProviderImportId,
        stop: &CancellationToken,
    ) -> ProviderImportOutcome {
        let provider = &request.provider;
        let scanned = tokio::select! {
            () = stop.cancelled() => return ProviderImportOutcome::Stopped {},
            result = self.scan(provider) => result,
        };
        let scan = match scanned {
            Ok(scan) => scan,
            Err(error) => return refused(&error),
        };
        if scan.preview.preview_id != request.preview_id {
            return refused(&"The project folders changed. Review them again before importing.");
        }
        let already_here = SafeInt::from_usize(scan.already_here);
        let Some(unreadable_files) = BoundedVec::new(scan.unreadable) else {
            return refused(&"Too many files could not be read to list them all.");
        };
        if scan.conversations.is_empty() {
            return ProviderImportOutcome::NothingNew {
                already_here,
                unreadable_files,
            };
        }
        let total = SafeInt::from_usize(scan.conversations.len());
        let mut failures = Vec::new();
        let mut projects: HashMap<_, ProjectAttachment> = HashMap::new();
        let mut attached_projects = Vec::new();
        let mut leads = ImportLeads::default();
        let mut imported = 0;
        for (index, conversation) in scan.conversations.into_iter().enumerate() {
            if stop.is_cancelled() {
                return ProviderImportOutcome::Stopped {};
            }
            let source = match wire_path(&conversation.file) {
                Ok(path) => path,
                Err(error) => return refused(&error),
            };
            let target = &scan.folders[&conversation.directory];
            let project = match target {
                Ok((directory, AttachmentPreview::New(folder))) => {
                    let key = repository_key(folder);
                    let project = if let Some(existing) = projects.get(&key) {
                        Ok(existing.clone())
                    } else {
                        self.projects
                            .attach_or_find_resolved(folder)
                            .await
                            .inspect(|project| {
                                let name = project_name_of(Path::new(
                                    project.mount.canonical_root.as_str(),
                                ));
                                attached_projects.push(
                                    FreeFormText::new(name.as_str().to_owned())
                                        .expect("project names fit the import line"),
                                );
                                projects.insert(key, project.clone());
                            })
                            .map_err(|error| reason(&error))
                    };
                    project.map(|project| (project, directory))
                }
                Ok((directory, AttachmentPreview::Existing(project))) => {
                    Ok((project.clone(), directory))
                }
                Err(reason) => Err(reason.clone()),
            };
            let result = match project {
                Ok((project, directory)) => self
                    .creation
                    .import_conversation(
                        SessionImport {
                            provider: provider.clone(),
                            provider_session_id: conversation.provider_session_id,
                            source: ConversationSource::Local(conversation.file),
                            source_place: source
                                .place
                                .clone()
                                .map(Place::Wsl)
                                .or_else(sidekicks_workspace::wsl::native_place),
                            project_id: project.project_id,
                            repo_mount_id: project.mount.repo_mount_id,
                            directory: directory.clone(),
                            title: conversation.title,
                        },
                        &mut leads,
                    )
                    .await
                    .map_err(|error| reason(&error)),
                Err(reason) => Err(reason),
            };
            match result {
                Ok(_) => imported += 1,
                Err(reason) => failures.push(ProviderImportFailure {
                    source: source.path,
                    place: source.place,
                    reason,
                }),
            }
            self.report(provider, import_id, index + 1);
        }
        if failures.len() > PROVIDER_IMPORT_LIST_MAX
            || attached_projects.len() > PROVIDER_IMPORT_LIST_MAX
        {
            return refused(
                &"The import finished with too many files or projects to list them all.",
            );
        }
        ProviderImportOutcome::Finished {
            imported: SafeInt::from_usize(imported),
            total,
            already_here,
            failures: BoundedVec::new(failures).expect("checked failure count"),
            unreadable_files,
            attached_projects: BoundedVec::new(attached_projects).expect("checked project count"),
        }
    }
}

fn repository_key(
    folder: &sidekicks_workspace::repo::mount::service::ResolvedFolder,
) -> (Option<String>, PathBuf) {
    let distro = sidekicks_workspace::wsl::distribution_place(folder.place.as_ref())
        .map(|place| place.distro.as_str().to_owned());
    (distro, folder.repository_key().to_owned())
}

fn wire_path(path: &Path) -> Result<PlacedPath, HandlerError> {
    if sidekicks_platforms::PathRules::NATIVE.has_drive_letters()
        && let Some(path) = sidekicks_platforms::distribution_of(path)
    {
        return Ok(PlacedPath {
            path: FilesystemPath::new(path.linux_path).map_err(internal)?,
            place: Some(WslPlace {
                distro: DistroName::new(path.distro).map_err(internal)?,
            }),
        });
    }
    Ok(PlacedPath {
        path: FilesystemPath::new(path.to_string_lossy().into_owned()).map_err(internal)?,
        place: None,
    })
}

fn reason(error: &impl std::fmt::Display) -> Reason {
    bound_provider_words(&scrub_credentials(&error.to_string()))
        .unwrap_or_else(|| FreeFormText::new("Couldn’t import".to_owned()).expect("short reason"))
}

pub(super) fn refused(error: &impl std::fmt::Display) -> ProviderImportOutcome {
    ProviderImportOutcome::Refused {
        reason: reason(error),
    }
}
