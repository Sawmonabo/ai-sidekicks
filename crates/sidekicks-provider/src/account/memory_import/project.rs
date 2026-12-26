//! An attached project's shared notes, held for the lifetime of a provider's grant.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::inspector::{SessionMemoryEntry, SessionMemoryEntryKind};
use sidekicks_platforms::HeldFolder;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::working_folder::read_working_folder;
use sidekicks_workspace::wsl::distribution_place;

use super::{note_directory, project_notes};
use crate::driver::ProviderDescriptor;
use crate::driver::agent_run::memory::MEMORY_FILE;
use crate::wsl::GuestHome;

/// This particular folder in its original installation. Keep the service handle
/// even where the process receives a path through a distribution's drive mount.
pub struct ProjectNotes {
    project: ProjectId,
    data: PathBuf,
    host: PathBuf,
    folder: PathBuf,
    held: HeldFolder,
}

impl std::fmt::Debug for ProjectNotes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProjectNotes").finish_non_exhaustive()
    }
}

impl ProjectNotes {
    /// Open the destination selected by the active checkout. Reject links, mount
    /// changes and an index with another name before the provider can read it.
    pub async fn select(
        data: &Path,
        descriptor: &ProviderDescriptor,
        guest: Option<&GuestHome>,
        project: ProjectId,
    ) -> io::Result<Arc<Self>> {
        let host = project_notes(data, descriptor, guest.map(|guest| &guest.place), project);
        let folder = match guest {
            Some(guest) => guest.mounted_path(data, &host)?,
            None => host.clone(),
        };
        let data = data.to_owned();
        tokio::task::spawn_blocking(move || {
            let held = note_directory(&data, &host, true)?.ok_or(io::ErrorKind::NotFound)?;
            let notes = Self {
                project,
                data,
                host,
                folder,
                held,
            };
            notes.check_index()?;
            Ok(Arc::new(notes))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Recheck an ordinary session without starting any provider or distribution.
    /// Independent workflows use their own prepared workspace resolver instead.
    pub async fn attached(
        pool: &DatabaseReadPool,
        session: SessionId,
        working_folder: &Path,
        project: ProjectId,
        guest: Option<&GuestHome>,
    ) -> io::Result<bool> {
        let context = pool
            .read(ReadLength::Short, move |reader| {
                read_working_folder(reader, &session)
                    .map_err(Box::<dyn std::error::Error + Send + Sync>::from)
            })
            .await
            .map_err(io::Error::other)?;
        Ok(context.working_folder.as_deref() == Some(working_folder)
            && distribution_place(context.place.as_ref()) == guest.map(|guest| &guest.place)
            && context.repository.and_then(|repo| repo.project_id) == Some(project))
    }

    /// Recheck the active session and the selected folder before offering it to open.
    pub async fn current(
        self: &Arc<Self>,
        pool: &DatabaseReadPool,
        session: SessionId,
        folder: &Path,
        guest: Option<&GuestHome>,
    ) -> io::Result<bool> {
        if !Self::attached(pool, session, folder, self.project, guest).await? {
            return Ok(false);
        }
        self.verify().await?;
        Ok(true)
    }

    /// The spelling used in provider instructions and permissions.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Native rows cannot confer an Open action on a provider's shared app roots.
    /// Offer the exact project folder separately once the live grant is verified.
    pub fn exclude_reported(
        data: &Path,
        guest: Option<&GuestHome>,
        entries: &mut Vec<SessionMemoryEntry>,
    ) -> io::Result<()> {
        let root = sidekicks_store::data_folder::project_memory_folder(data);
        let mounted = guest
            .map(|guest| guest.mounted_path(data, &root))
            .transpose()?;
        entries.retain(|entry| {
            let path = Path::new(entry.path.as_str());
            !path.starts_with(&root)
                && mounted
                    .as_ref()
                    .is_none_or(|mounted| !path.starts_with(mounted))
        });
        Ok(())
    }

    /// Offer only the selected directory for opening. A native handshake can
    /// report this same path in its guest spelling before the inspector reads it.
    pub fn list(&self, entries: &mut Vec<SessionMemoryEntry>) -> io::Result<()> {
        let path = FilesystemPath::new(self.host.to_string_lossy().into_owned())
            .map_err(io::Error::other)?;
        entries.push(SessionMemoryEntry {
            path,
            kind: SessionMemoryEntryKind::Folder,
            shared_project: true,
        });
        Ok(())
    }

    /// Refuse a displaced grant on reuse, including a new link in an ancestor.
    pub async fn verify(self: &Arc<Self>) -> io::Result<()> {
        let notes = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let current = HeldFolder::open_stored(&notes.data, &notes.host)?;
            if current.identity()? != notes.held.identity()? {
                return Err(io::ErrorKind::InvalidData.into());
            }
            notes.check_index()
        })
        .await
        .map_err(io::Error::other)?
    }

    fn check_index(&self) -> io::Result<()> {
        self.held
            .open_isolated_file(&self.host, Path::new(MEMORY_FILE))?;
        self.held.require_named_entry(&self.host)
    }
}
