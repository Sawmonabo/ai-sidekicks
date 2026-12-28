//! One private socket directory, owned by the process that launches the child.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sidekicks_platforms::{
    HeldFolder, check_mount_path, check_private_run_folder, check_unix_domain_socket_path,
    short_socket_parent,
};
use sidekicks_std::file::run_on_blocking_thread;

use super::{Cleanup, Entry, OwnedFolder, ReadFolder, ReadFolderSelection, Selection};

/// The provider creates its own immediate parent below this private directory.
/// An unconfirmed dispatch must leave the original directory untouched.
pub struct PrivateSocket {
    path: PathBuf,
    root: HeldFolder,
    folder: Option<ReadFolder>,
    pending: AtomicBool,
}

impl PrivateSocket {
    /// Select a new short directory on the child's disk. Refuse an invalid socket
    /// address, an occupied name or an unsafe parent.
    pub async fn create(data: &Path) -> io::Result<Arc<Self>> {
        let data = data.to_owned();
        run_on_blocking_thread(move || {
            let name = format!("{:016x}", getrandom::u64().map_err(io::Error::other)?);
            short_socket_parent(&data, name.as_ref(), Self::create_in)
        })
        .await
        .map_err(io::Error::from)
    }

    fn create_in(root: &Path, name: &OsStr) -> io::Result<Arc<Self>> {
        let target = root.join(name);
        let path = target.join("c").join("s");
        check_unix_domain_socket_path(&path).map_err(io::Error::other)?;
        let parent = HeldFolder::open(root)?;
        let held = parent.create_held_private_child(root, name)?;
        let selected = ReadFolderSelection(
            Arc::new(Selection {
                path: target.clone(),
                host_path: target,
                entry: Entry::Local(held),
                existing: None,
            }),
            None,
        );
        let folder = ReadFolder {
            owned: Some(OwnedFolder {
                selected,
                cleanup: Cleanup::Local(None),
            }),
        };
        check_private_run_folder(folder.path()).map_err(io::Error::other)?;
        Ok(Arc::new(Self {
            path,
            root: parent,
            folder: Some(folder),
            pending: AtomicBool::new(false),
        }))
    }

    /// The complete address to bind and dial on this disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Check on the spawner just before dispatch. Refuse a changed or occupied entry.
    pub fn dispatch(&self) -> io::Result<()> {
        let folder = self.folder.as_ref().expect("the launch owns its socket");
        self.root
            .require_named_entry(folder.path().parent().expect("a temporary root"))?;
        // The system temporary root can itself be a mount. Only the private child
        // and its contents must be free of mounts.
        check_mount_path(folder.path(), folder.path())?;
        folder.selection().verify_entry()?;
        check_private_run_folder(folder.path()).map_err(io::Error::other)?;
        let parent = self.path.parent().expect("the socket has a parent");
        match std::fs::symlink_metadata(parent) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        }
        self.pending.store(true, Ordering::Release);
        Ok(())
    }

    /// The owner confirmed there is no child left using the address. The last
    /// drop hands the held directory to `ReadFolder`'s blocking cleanup worker.
    pub fn confirm_end(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

impl Drop for PrivateSocket {
    fn drop(&mut self) {
        if *self.pending.get_mut()
            && let Some(folder) = self.folder.take()
        {
            folder.leave_unremoved();
        }
    }
}
