//! A read folder stays owned by the distribution until the host closes its stream.

use std::collections::{HashMap, hash_map::Entry};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use serde::{Deserialize, Serialize};
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::{CALL_DEADLINE, WslStream};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use super::{GuestHome, GuestRoots, GuestTarget, Request};
use crate::account::read_folder::{
    ReadFolder, ReadFolderPurpose, ReadFolderSelection, ReadFolderSite, is_read_id,
};

/// Which folder the host checked before dispatching the command.
#[derive(Serialize, Deserialize)]
pub enum GuestLaunchFolder {
    /// A retained home with its own identity checks.
    Directory(PathBuf),
    /// A temporary home, database or calibration held by its original guest stream.
    Registered(PathBuf),
}

impl From<&ReadFolderSelection> for GuestLaunchFolder {
    fn from(selected: &ReadFolderSelection) -> Self {
        let path = selected.path().to_owned();
        if selected.guest_owned() {
            Self::Registered(path)
        } else {
            Self::Directory(path)
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Action {
    Verify,
    CloseLaunchAdmission,
    Remove,
}

// Losing a frame invalidates the whole exchange. Selections borrow the channel
// only for a check and cannot keep the guest folder alive after the read.
type Channel = AsyncMutex<Option<WslStream>>;

/// The host's only way to release a guest folder.
pub(crate) struct GuestReadFolder(Arc<Channel>);

/// The original stream, borrowed for a check or for closing launch admission.
pub(crate) struct GuestReadCheck(Weak<Channel>);

impl GuestReadCheck {
    /// Require an affirmative check on the original stream within its call bound.
    pub(crate) async fn verify(&self) -> io::Result<()> {
        self.request(Action::Verify).await
    }

    /// A busy folder can be checked again without reopening admission.
    pub(crate) async fn close_launch_admission(&self) -> io::Result<()> {
        self.request(Action::CloseLaunchAdmission).await
    }

    async fn request(&self, action: Action) -> io::Result<()> {
        let channel = self.0.upgrade().ok_or(io::ErrorKind::NotConnected)?;
        let deadline = Instant::now() + CALL_DEADLINE;
        let mut slot = timeout_at(deadline, channel.lock_owned()).await?;
        // A caller's shorter stop deadline can cut this wait. Once admitted,
        // finish the bounded exchange before a retry touches the same stream.
        tokio::spawn(async move {
            timeout_at(deadline, async {
                let mut stream = slot.take().ok_or(io::ErrorKind::NotConnected)?;
                stream.reply(&action).await?;
                let confirmed = stream.read_reply::<bool>().await?;
                *slot = Some(stream);
                if !confirmed {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                Ok::<_, io::Error>(())
            })
            .await?
        })
        .await?
    }
}

impl GuestReadFolder {
    /// Pin the original entry in the guest and, only for active requests, on the host.
    pub(crate) async fn open(
        spawner: &Spawner,
        guest: &GuestHome,
        purpose: ReadFolderPurpose<'_>,
    ) -> io::Result<(ReadFolderSelection, Self)> {
        let parents = purpose.parents()?;
        let roots = guest.roots();
        let request = match purpose {
            ReadFolderPurpose::Read(names) | ReadFolderPurpose::Hooks(names) => {
                Request::ReadFolder {
                    roots,
                    parents: names.iter().map(|name| (*name).to_owned()).collect(),
                    hooks: matches!(purpose, ReadFolderPurpose::Hooks(_)),
                }
            }
            ReadFolderPurpose::Calibration(provider) => Request::CalibrationFolder {
                roots,
                provider: provider.provider_id(),
            },
        };
        let target = GuestTarget::Selected(guest);
        if matches!(purpose, ReadFolderPurpose::Hooks(_)) && !target.running_only() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut stream = target.open(spawner, &request).await?;
        timeout(CALL_DEADLINE, async {
            let id: Uuid = stream.read_reply().await?;
            if !is_read_id(id) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let channel = Arc::new(Channel::default());
            let check = GuestReadCheck(Arc::downgrade(&channel));
            let selected = ReadFolderSelection::project(guest, &parents, id, check).await?;
            stream.reply(&()).await?;
            stream.read_reply::<()>().await?;
            if !target.running_only() {
                selected.verify_host_entry().await?;
            }
            *channel.lock().await = Some(stream);
            Ok((selected, Self(channel)))
        })
        .await?
    }

    /// Only the guest can open and verify a private hook file. Wait for registration
    /// before handing the original stream to the launch checks.
    pub(crate) async fn prepare_hooks(&mut self, declarations: &[u8]) -> io::Result<()> {
        timeout(CALL_DEADLINE, async {
            let mut slot = self.0.lock().await;
            let mut stream = slot.take().ok_or(io::ErrorKind::NotConnected)?;
            stream.reply_bytes(declarations).await?;
            stream.read_reply::<()>().await?;
            *slot = Some(stream);
            Ok(())
        })
        .await?
    }

    /// Send only the bounded catalog. The guest owns both names and confirms the
    /// original entries after this side has pinned their projection.
    pub(crate) async fn prepare_calibration(
        &mut self,
        selected: ReadFolderSelection,
        catalog: &str,
    ) -> io::Result<ReadFolderSelection> {
        let prepared = timeout(CALL_DEADLINE, async {
            let mut slot = self.0.lock().await;
            let mut stream = slot.take().ok_or(io::ErrorKind::NotConnected)?;
            stream.reply_bytes(catalog.as_bytes()).await?;
            stream.read_reply::<()>().await?;
            let prepared = selected.project_calibration().await?;
            stream.reply(&()).await?;
            stream.read_reply::<()>().await?;
            *slot = Some(stream);
            Ok::<_, io::Error>(prepared)
        })
        .await??;
        prepared.verify().await?;
        Ok(prepared)
    }

    /// Refuse a missing or negative cleanup receipt on this stream.
    pub(crate) async fn remove(self) -> io::Result<()> {
        let removed = timeout(CALL_DEADLINE, async {
            let mut stream = self
                .0
                .lock()
                .await
                .take()
                .ok_or(io::ErrorKind::NotConnected)?;
            stream.reply(&Action::Remove).await?;
            stream.read_reply::<bool>().await
        })
        .await?
        .map_err(|error| error.kind())?;
        if !removed {
            return Err(io::Error::other(
                "the guest could not remove the read folder",
            ));
        }
        Ok(())
    }
}

// The path includes the UUID minted by this server. Only a live folder stream
// registers a run. The table neither owns the directory nor can recreate it.
static READS: LazyLock<Mutex<HashMap<PathBuf, Weak<RegisteredFolder>>>> =
    LazyLock::new(Mutex::default);

/// A running child keeps this original selection and cleanup owner until reap.
pub struct RegisteredFolder {
    selected: ReadFolderSelection,
    folder: Option<ReadFolder>,
    unreaped: AtomicUsize,
}

impl Drop for RegisteredFolder {
    fn drop(&mut self) {
        if *self.unreaped.get_mut() != 0
            && let Some(folder) = self.folder.take()
        {
            folder.leave_unremoved();
        }
    }
}

struct Registration(PathBuf);

impl Registration {
    fn new(run: &Arc<RegisteredFolder>) -> io::Result<Self> {
        let path = run.selected.path().to_owned();
        let mut runs = lock(&READS);
        let Entry::Vacant(slot) = runs.entry(path.clone()) else {
            return Err(io::ErrorKind::AlreadyExists.into());
        };
        slot.insert(Arc::downgrade(run));
        Ok(Self(path))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&READS).remove(&self.0);
    }
}

impl RegisteredFolder {
    /// A spawn error can follow creation of the OS child. Require actual reap
    /// evidence from this point before allowing deletion.
    pub(super) fn dispatch(&self) {
        self.unreaped.fetch_add(1, Ordering::AcqRel);
    }

    /// The child tree was reaped or the spawn was definitively refused.
    pub(super) fn reaped(&self) {
        self.unreaped.fetch_sub(1, Ordering::AcqRel);
    }

    fn require_reaped(&self) -> io::Result<()> {
        if self.unreaped.load(Ordering::Acquire) != 0 {
            return Err(io::Error::other(
                "a read folder's child exit is unconfirmed",
            ));
        }
        Ok(())
    }

    /// The guest's original selection. Hold the registration through a child file read.
    pub fn selection(&self) -> &ReadFolderSelection {
        &self.selected
    }

    /// Verify the original directory, mounts and any preparation inputs on a blocking
    /// worker. Refuse a closed or displaced guest stream, even during another check.
    pub fn verify(path: &Path) -> io::Result<Arc<Self>> {
        let run = lock(&READS)
            .get(path)
            .and_then(Weak::upgrade)
            .ok_or(io::ErrorKind::NotConnected)?;
        if run.selected.path().as_os_str() != path.as_os_str() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        run.selected.verify_entry()?;
        if !lock(&READS)
            .get(path)
            .is_some_and(|current| current.ptr_eq(&Arc::downgrade(&run)))
        {
            return Err(io::ErrorKind::NotConnected.into());
        }
        Ok(run)
    }
}

/// Keep the Linux owner through the handshake and the read. Every early exit drops it.
pub(super) async fn serve(
    spawner: &Spawner,
    mut stream: WslStream,
    roots: GuestRoots,
    purpose: ReadFolderPurpose<'_>,
) -> io::Result<()> {
    let data = &roots.checked(spawner).await?.data;
    let (folder, id) = ReadFolder::create_local(data, purpose, ReadFolderSite::Guest).await?;
    timeout(CALL_DEADLINE, async {
        stream.reply(&id).await?;
        stream.read_reply::<()>().await?;
        folder.verify().await.map_err(io::Error::other)
    })
    .await??;
    let selected = if matches!(purpose, ReadFolderPurpose::Hooks(_)) {
        timeout(CALL_DEADLINE, async {
            stream.reply(&()).await?;
            let declarations = stream.read_bytes_reply().await?;
            folder.selection().prepare_hooks(declarations.into()).await
        })
        .await??
    } else if matches!(purpose, ReadFolderPurpose::Calibration(_)) {
        timeout(CALL_DEADLINE, async {
            stream.reply(&()).await?;
            let bytes = stream.read_bytes_reply().await?;
            let catalog = String::from_utf8(bytes.into()).map_err(io::Error::other)?;
            let selected = folder.selection().prepare_calibration(catalog).await?;
            stream.reply(&()).await?;
            stream.read_reply::<()>().await?;
            selected.verify().await?;
            Ok::<_, io::Error>(selected)
        })
        .await??
    } else {
        folder.selection()
    };
    let mut run = Arc::new(RegisteredFolder {
        selected,
        folder: Some(folder),
        unreaped: AtomicUsize::new(0),
    });
    let mut registration = Some(Registration::new(&run)?);
    timeout(CALL_DEADLINE, stream.reply(&())).await??;
    loop {
        let confirmed = match stream.read_reply().await? {
            Action::Verify => {
                run.selected.verify().await?;
                true
            }
            Action::CloseLaunchAdmission => {
                drop(registration.take());
                // No new spawner can upgrade the weak handle after unregistration.
                if Arc::get_mut(&mut run).is_some() {
                    run.require_reaped()?;
                    true
                } else {
                    false
                }
            }
            Action::Remove => break,
        };
        timeout(CALL_DEADLINE, stream.reply(&confirmed)).await??;
    }
    drop(registration);
    let Ok(mut run) = Arc::try_unwrap(run) else {
        // A spawner or child still holds the directory. Its release owns cleanup.
        return stream.reply(&false).await;
    };
    run.require_reaped()?;
    let folder = run.folder.take().expect("the registration owns its folder");
    drop(run);
    let removed = folder.try_remove().await.is_ok();
    stream.reply(&removed).await
}

/// A socket on the selected guest, reserved by the very stream that will launch its child.
pub struct GuestSocket {
    home: GuestHome,
    path: PathBuf,
    stream: WslStream,
}

impl GuestSocket {
    /// Ask only the already running guest. A lost selection or stalled reply fails the launch.
    pub async fn reserve(spawner: &Spawner, home: &GuestHome) -> io::Result<Self> {
        let request = Request::PrivateSocket {
            roots: home.roots(),
        };
        let mut stream = GuestTarget::Running(&home.place)
            .open(spawner, &request)
            .await?;
        let path = timeout(CALL_DEADLINE, stream.read_reply()).await??;
        Ok(Self {
            home: home.clone(),
            path,
            stream,
        })
    }

    /// The address in the guest's path spelling, used for both launch and dial.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A provider command on a selected guest or its already reserved launch stream.
pub enum GuestLaunchSource<'a> {
    /// Resolve the channel under the original launch policy.
    Spawner(&'a Spawner),
    /// Only this guest stream owns the selected socket.
    Reserved(Box<GuestSocket>),
}

impl<'a> From<&'a Spawner> for GuestLaunchSource<'a> {
    fn from(spawner: &'a Spawner) -> Self {
        Self::Spawner(spawner)
    }
}

impl GuestLaunchSource<'_> {
    pub(super) async fn open(self, home: &GuestHome, request: &Request) -> io::Result<WslStream> {
        match self {
            Self::Spawner(spawner) => GuestTarget::Selected(home).open(spawner, request).await,
            Self::Reserved(mut socket) => {
                if &socket.home != home {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                timeout(CALL_DEADLINE, socket.stream.reply(request)).await??;
                Ok(socket.stream)
            }
        }
    }
}
