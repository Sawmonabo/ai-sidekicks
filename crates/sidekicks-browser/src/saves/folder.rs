//! Each staging entry is private. Only a completed save survives the incoming generation.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_artifact::ingest::service::temporary::{SelectedAttachment, TemporaryUploads};
use sidekicks_contracts::preview::page::PreviewPageId;
use sidekicks_contracts::preview::staging::PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{HeldFolder, create_missing_private_folders, volume_free_bytes};
use sidekicks_std::file::clone_or_copy::{CopyPolicy, CopyRoot};
use tokio_util::sync::CancellationToken;

use super::Staging;
use crate::cdp::Result;
use crate::pages::Refusal;

/// Scope of a live page. A download may keep its own copy after the target closes.
#[derive(Clone)]
pub(crate) struct Area {
    /// Staging root shared by the current browser generation.
    pub(crate) staging: Staging,
    /// Owning session, absent for a sign-in page.
    pub(crate) session: Option<SessionId>,
    /// Owner of the staging folder when the page has no session.
    pub(crate) page: PreviewPageId,
    pub(super) ended: CancellationToken,
}

impl Area {
    pub(super) fn folder(&self) -> PathBuf {
        self.staging.folder().join(self.session.map_or_else(
            || self.page.as_str().to_owned(),
            |id| id.text().as_str().to_owned(),
        ))
    }

    /// Allocate scratch space under this generation. Blocks on the file system.
    pub(crate) fn scratch(&self) -> Result<Scratch> {
        if self.ended.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        let folder = self.folder();
        let item = Scratch::new(self.staging.folder(), &folder)?;
        if self.ended.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        Ok(item)
    }
}

/// A directory with an unguessable name. Until committed it belongs to the operation.
pub(crate) struct Scratch {
    /// Private directory for this operation's files.
    pub(crate) path: PathBuf,
    held: Option<HeldFolder>,
}

impl Scratch {
    pub(super) fn new(root: &Path, parent: &Path) -> Result<Self> {
        create_missing_private_folders(parent)?;
        let folder = HeldFolder::open_stored(root, parent)?;
        let id = mint_uuid_v7().to_string();
        let held = folder.create_held_private_child(parent, id.as_ref())?;
        Ok(Self {
            path: parent.join(id),
            held: Some(held),
        })
    }

    /// Hand cleanup over to the session or sign-in scope.
    pub(crate) fn keep(mut self) {
        self.held.take();
    }

    /// Bind the active chooser to this exact scratch folder on the blocking pool.
    pub(crate) fn uploads(&self) -> io::Result<TemporaryUploads> {
        TemporaryUploads::new(
            &self.path,
            self.held.as_ref().expect("scratch folder is held"),
        )
    }

    /// Snapshot the opened file into a fresh destination with no replacement.
    pub(crate) fn copy(
        &self,
        source_root: &Path,
        source: &Path,
        target: &Path,
        expected: Option<(&SelectedAttachment, &CancellationToken)>,
    ) -> Result<u64> {
        let held = self.held.as_ref().expect("scratch folder is held");
        held.require_named_entry(&self.path)?;
        let destination = CopyRoot::open(&self.path)?;
        held.require_named_entry(&self.path)?;
        let source_folder = CopyRoot::open(source_root)?;
        let input = source_folder.source(source)?;
        let size = input.facts().size;
        if let Some((selected, _)) = expected
            && sidekicks_platforms::file_facts_of(&selected.open()?)? != input.facts()
        {
            return Err(Refusal::FilePath.into());
        }
        self.room(size)?;
        let published =
            input.clone_or_copy(&destination, target, CopyPolicy::Private, || self.room(0))?;
        let facts = published.into_readable_facts(&destination)?;
        if let Some((selected, canceled)) = expected {
            let folder = target.parent().ok_or(Refusal::FilePath)?;
            let name = Path::new(target.file_name().ok_or(Refusal::FilePath)?);
            let (file, actual) = destination
                .folder(folder)?
                .open_isolated_file(folder, name)?
                .ok_or(Refusal::FilePath)?;
            if actual != facts {
                return Err(Refusal::FilePath.into());
            }
            selected
                .hash()
                .verified(file, selected.size(), || canceled.is_cancelled())?;
            if destination.source(target)?.facts() != facts {
                return Err(Refusal::FilePath.into());
            }
        }
        held.require_named_entry(&self.path)?;
        Ok(facts.size)
    }

    /// All staging writes leave the same disk reserve.
    pub(crate) fn room(&self, bytes: u64) -> io::Result<()> {
        if volume_free_bytes(&self.path)?.saturating_sub(bytes)
            < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES
        {
            return Err(io::ErrorKind::StorageFull.into());
        }
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let Some(held) = self.held.take() else { return };
        let path = std::mem::take(&mut self.path);
        let remove = move || {
            if let Err(error) = held.remove_tree(&path, None)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "Couldn't remove temporary Preview files"
                );
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn_blocking(remove);
        } else {
            remove();
        }
    }
}
