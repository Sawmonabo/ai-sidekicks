//! Provider work carried by the distribution's server. Only the native daemon opens the store.
//! A child sees the distribution's environment and home and the mounted sign-in folder.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_ipc::caller_process::provider_services::{
    ProviderServiceConnectionId, ServiceDial, guest_services,
};
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{PathRules, PinnedUnixDomainStream, Spawner};
use tokio::io::AsyncReadExt as _;

use crate::account::credential_home::StagedFolder;
use crate::account::read_folder::{PrivateSocket, ReadFolderPurpose};
use crate::driver::{ProviderDescriptor, ProviderDescriptorLookup};

mod command;
pub mod file_edits;
mod home;
mod loopback;
mod process;
mod read_folder;
mod socket;
mod watch;
pub use read_folder::{GuestLaunchFolder, GuestLaunchSource, GuestSocket, RegisteredFolder};
pub(crate) use read_folder::{GuestReadCheck, GuestReadFolder};
pub use watch::watch_command;

pub use crate::command::channel::guest::guest_child_process;
pub(crate) use command::check_command;
pub use command::{CommandCheck, CommandReading, executable, inspect, read_build, run_installer};
pub use home::{
    DistributionHomes, GuestAccount, GuestAccountRequest, GuestHome, GuestRoots, GuestScope,
    GuestTarget, account_guest, prepare_home, session_distribution, session_guest,
};
pub use loopback::ProviderLoopback;
pub use process::{
    GuestChild, GuestCommand, GuestDispatch, GuestFile, GuestLaunchCheck, GuestLaunchInput,
    GuestStart, GuestVacancy, launch_checked, launch_tool, receive_child, serve_sandboxed_stdio,
};

/// Prepares the service's private working folder in the distribution.
pub type PrepareGuestFolder = fn(&Path) -> io::Result<PathBuf>;

/// The driver's calibration storage and local measurement endpoint.
#[derive(Clone, Copy)]
pub struct GuestCalibration {
    /// The top-level calibration folder declared in the provider's storage.
    pub folder: &'static str,
    /// Serve the endpoint until the caller finishes or the private stream closes.
    pub serve: fn(WslStream) -> futures::future::BoxFuture<'static, io::Result<()>>,
}

/// Serves one operation on a driver's session inboxes over a private distribution stream.
pub type GuestInboxes = fn(&Spawner, WslStream) -> futures::future::BoxFuture<'_, io::Result<()>>;

/// One operation on the provider channel. Secrets travel only on the open child stream.
#[derive(Serialize, Deserialize)]
pub enum Request {
    /// Read the provider's actual build and version through the distribution's search path.
    Inspect {
        /// The provider's registered descriptor.
        provider: ProviderId,
        /// The override on this distribution's own row.
        command: Option<String>,
        /// A watch only needs a version if this file changed.
        previous: Option<Box<crate::installation::CommandTarget>>,
        /// A previous help reading for this distribution. The guest rechecks its build.
        cloud: Option<Box<crate::installation::CheckedCloud>>,
    },
    /// Check for a runnable build without executing it or preparing a launch.
    CheckCommand {
        /// The provider whose command the session needs.
        provider: ProviderId,
        /// The override on this distribution's own row.
        command: Option<String>,
    },
    /// Observe the command only while its guest is already up.
    Watch {
        /// The driver whose command to watch.
        provider: ProviderId,
        /// The person's override.
        command: Option<String>,
        /// The files selected by this distribution's last command check.
        watch_paths: Vec<PathBuf>,
    },
    /// Run an installer or update command as the signed-in user.
    Install(GuestInstall),
    /// Import each installation's authorized notes into the corresponding app folders.
    ImportMemory {
        /// The registered account and selected storage roots.
        roots: GuestRoots,
        /// The owner of the account's local stores.
        provider: ProviderId,
        /// Personal stores and the scopes the driver selected.
        selection: crate::account::memory_import::ImportSelection,
    },
    /// Retire a pending guest mint after the native registry committed its identity.
    ConfirmHome {
        /// The storage used by the guest when it made the directory.
        roots: GuestRoots,
        /// The provider that owns this selection.
        provider: ProviderId,
    },
    /// Hold a new read folder on the distribution's own disk for the life of this stream.
    ReadFolder {
        /// The distribution's selected storage.
        roots: GuestRoots,
        /// Individual names under the data folder, before the guest's fresh UUID.
        parents: Vec<String>,
        /// Receive a single private hook declaration file before admitting launches.
        hooks: bool,
    },
    /// Hold a calibration run on the guest and recover earlier runs in its registered folder.
    CalibrationFolder {
        /// The distribution's selected storage.
        roots: GuestRoots,
        /// The registered driver that declares the calibration folder.
        provider: ProviderId,
    },
    /// Resolve an account's local home or a short-lived provider read.
    Prepare {
        /// The server's distribution, retained by the launch.
        place: WslPlace,
        /// Previously selected roots when this request continues a read.
        scope: GuestScope,
        /// The provider whose home conventions apply.
        provider: ProviderId,
        /// An account running in this place, absent for an unauthenticated probe.
        account: Option<(ProviderAccountId, Option<StagedFolder>)>,
    },
    /// Check the guest and mounted homes without creating either before a credential operation.
    CheckAccountHome {
        /// The distribution's storage when this home was selected.
        roots: GuestRoots,
        /// The driver naming the sign-in folder.
        provider: ProviderId,
        /// The account whose home must be under the distribution's own account root.
        account: ProviderAccountId,
    },
    /// Check a personal profile against private storage using this distribution's link rules.
    IsManagedProfile {
        /// The distribution's storage when this home was selected.
        roots: GuestRoots,
        /// The provider folder as seen by the Linux process.
        folder: PathBuf,
    },
    /// Resolve the actual executable after the driver applied its launch policy.
    Resolve {
        /// The distribution's storage when this home was selected.
        roots: GuestRoots,
        /// The provider whose installer paths are searched.
        provider: ProviderId,
        /// The command override, when one is set.
        command: Option<String>,
    },
    /// Reserve a short private socket on the stream of the next provider launch.
    PrivateSocket {
        /// The distribution selected by the service.
        roots: GuestRoots,
    },
    /// Spawn a provider child whose input, output and lifetime travel on this stream.
    Launch {
        /// The provider's chosen distribution roots.
        roots: GuestRoots,
        /// A mounted sign-in, independent of the guest configuration home.
        mounted: Option<(ProviderId, ProviderAccountId)>,
        /// A private configuration or database in the distribution.
        temporary: Option<GuestLaunchFolder>,
        /// Require the final empty frame after the guest spawner signals readiness.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        grant_at_dequeue: bool,
    },
    /// Spawn a standalone tool with no provider selection or secret.
    LaunchTool,
    /// Ask one live child to drain through its registered process pin.
    HangUpChild {
        /// The storage selected for this launch.
        roots: GuestRoots,
        /// The key issued on the original child stream.
        key: uuid::Uuid,
    },
    /// Measure a provider against its own test endpoint in the guest.
    Calibration {
        /// The driver supplying the endpoint.
        provider: ProviderId,
    },
    /// Inspect or sweep a sandbox's Git paths on this distribution's disk.
    GitFolder,
    /// Resolve one file request and stream the names it can change.
    FileEdits,
    /// A local command channel or a request to a wrapper it has admitted.
    Commands,
    /// A driver-owned listener, connection or process inbox in this distribution.
    Inboxes {
        /// The provider that knows the inbox protocol.
        provider: ProviderId,
    },
    /// Read the service socket while holding its provider's optional start lock.
    ServiceSocket {
        /// The distribution that owns this service's home.
        roots: GuestRoots,
        /// The guest socket to inspect.
        socket: PathBuf,
        /// The whole-file lock and maximum acquisition time for a start, absent on a redial.
        lock: Option<(PathBuf, std::time::Duration)>,
    },
    /// Own a local listener for a single authenticated provider endpoint.
    Listen,
    /// Carry one local connection to that endpoint.
    Accept {
        /// A listener created and still held by this server.
        port: u16,
    },
    /// Dial the service on the same distribution's Unix socket.
    Connect {
        /// The provider served on the authenticated channel.
        provider: ProviderId,
        /// The service's socket path inside the distribution.
        socket: PathBuf,
        /// The selected guest's storage roots.
        roots: GuestRoots,
        /// The guest process or existing connection that must own the listener.
        dial: ServiceDial<uuid::Uuid>,
    },
}

/// A provider's installer or updater, run with a fresh distribution login environment.
#[derive(Serialize, Deserialize)]
pub struct GuestInstall {
    /// The provider whose credential variables must stay out of the installer.
    pub provider: ProviderId,
    /// The exact selected command for an update. An initial installation has none.
    pub update: Option<Box<crate::installation::UpdateGuard>>,
    /// The provider's installer.
    pub program: String,
    /// Its literal arguments.
    pub arguments: Vec<String>,
    /// The provider's non-interactive installer variables and release guards.
    pub environment: Vec<(String, String)>,
}

impl Operation for Request {
    const SERVICE: &'static str = "provider";
}

/// Handles a request on the distribution's side. A failed request returns the local error.
pub async fn serve(
    spawner: &Spawner,
    arguments: Value,
    mut stream: WslStream,
    descriptors: ProviderDescriptorLookup,
    refresh: impl Future<Output = io::Result<()>> + Send,
) -> io::Result<()> {
    let descriptor = |provider: &ProviderId| {
        descriptors(provider.as_str())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown provider"))
    };
    let request = serde_json::from_value(arguments)?;
    let (request, socket) = if let Request::PrivateSocket { roots } = request {
        let folders = roots.checked(spawner).await?;
        let socket = PrivateSocket::create(&folders.data).await?;
        let launch = tokio::time::timeout(wsl::CALL_DEADLINE, async {
            stream.reply(socket.path()).await?;
            stream.read_reply::<Request>().await
        })
        .await??;
        if !matches!(launch, Request::Launch { .. }) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        (launch, Some(socket))
    } else {
        (request, None)
    };
    match request {
        Request::PrivateSocket { .. } => Err(io::ErrorKind::InvalidInput.into()),
        Request::Inspect {
            provider,
            command,
            previous,
            cloud,
        } => {
            let reading = command::read_command(
                spawner,
                descriptor(&provider)?,
                command,
                previous.as_deref(),
                cloud.map(|checked| *checked),
            )
            .await
            .unwrap_or_else(|error| CommandReading::Failed(error.to_string()));
            stream.reply(&reading).await
        }
        Request::CheckCommand { provider, command } => {
            let checked = command::runnable(spawner, descriptor(&provider)?, command).await?;
            stream.reply(&checked).await
        }
        Request::Watch {
            provider,
            command,
            watch_paths,
        } => {
            watch::observe(
                spawner,
                stream,
                descriptor(&provider)?,
                command,
                watch_paths,
            )
            .await
        }
        Request::Install(install) => {
            command::execute(
                spawner,
                stream,
                descriptor(&install.provider)?,
                install,
                refresh,
            )
            .await
        }
        Request::ImportMemory {
            roots,
            provider,
            selection,
        } => {
            let (id, selected) = roots.selected_account()?;
            let folders = roots.checked(spawner).await?.clone();
            let data = folders.data.clone();
            crate::account::memory_import::copy_guest(
                stream,
                data.clone(),
                folders.mounted_data.clone(),
                descriptor(&provider)?,
                selection,
                move || {
                    folders.verify()?;
                    crate::account::credential_home::verify_guest_home(&data, &id, selected)
                },
            )
            .await
        }
        Request::ConfirmHome { roots, provider } => {
            roots.confirm(spawner, &provider).await?;
            stream.reply(&()).await
        }
        Request::ReadFolder {
            roots,
            parents,
            hooks,
        } => {
            let names: Vec<_> = parents.iter().map(String::as_str).collect();
            let purpose = if hooks {
                ReadFolderPurpose::Hooks(&names)
            } else {
                ReadFolderPurpose::Read(&names)
            };
            read_folder::serve(spawner, stream, roots, purpose).await
        }
        Request::CalibrationFolder { roots, provider } => {
            let purpose = ReadFolderPurpose::Calibration(descriptor(&provider)?);
            read_folder::serve(spawner, stream, roots, purpose).await
        }
        Request::Prepare {
            place,
            scope,
            provider,
            account,
        } => {
            let home =
                home::resolve(spawner, place, scope, descriptor(&provider)?, account).await?;
            stream.reply(&home).await
        }
        Request::CheckAccountHome {
            roots,
            provider,
            account,
        } => {
            let provider = descriptor(&provider)?;
            let folders = roots.checked(spawner).await?.clone();
            tokio::task::spawn_blocking(move || {
                folders.verify()?;
                home::check_account_home(&folders, provider, &account)
            })
            .await??;
            stream.reply(&()).await
        }
        Request::IsManagedProfile { roots, folder } => {
            let data = &roots.checked(spawner).await?.data;
            let managed =
                crate::account::credential_home::is_managed_profile(data, &folder).await?;
            stream.reply(&managed).await
        }
        Request::Resolve {
            roots,
            provider,
            command,
        } => {
            let runtime = roots.checked(spawner).await?.clone();
            stream.reply(&()).await?;
            let environment = stream.read_reply().await?;
            let resolve = command::launch_build(
                spawner,
                runtime,
                descriptor(&provider)?,
                command,
                environment,
            );
            let resolved = tokio::select! {
                biased;
                closed = stream.read_u8() => return closed.map(|_| ()),
                resolved = resolve => resolved?,
            };
            stream.reply(&resolved).await
        }
        Request::Launch {
            roots,
            mounted,
            temporary,
            grant_at_dequeue,
        } => {
            let account = match mounted {
                Some((provider, account)) => Some((descriptor(&provider)?, account)),
                None => None,
            };
            let folders = roots.hold_for_launch(spawner, account, temporary).await?;
            process::serve(
                spawner,
                stream,
                Some(folders),
                None,
                socket,
                grant_at_dequeue,
            )
            .await
        }
        Request::LaunchTool => process::serve(spawner, stream, None, None, None, false).await,
        Request::HangUpChild { roots, key } => {
            roots.checked(spawner).await?;
            match guest_child_process(key) {
                Ok(child) => {
                    child.hang_up()?;
                }
                // Reaping removes the pin before the original stream sends the exit receipt.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            stream.reply(&()).await
        }
        Request::Calibration { provider } => {
            let calibration = descriptor(&provider)?
                .guest_calibration
                .ok_or(io::ErrorKind::Unsupported)?;
            (calibration.serve)(stream).await
        }
        Request::FileEdits => file_edits::serve(stream).await,
        Request::GitFolder => crate::git_folder::distribution::serve(stream).await,
        Request::Commands => crate::command::channel::guest::serve(spawner, stream).await,
        Request::Inboxes { provider } => {
            let serve = descriptor(&provider)?
                .guest_inboxes
                .ok_or(io::ErrorKind::Unsupported)?;
            serve(spawner, stream).await
        }
        Request::ServiceSocket {
            roots,
            socket,
            lock,
        } => {
            let folders = roots.hold_for_launch(spawner, None, None).await?;
            socket::inspect(spawner, &socket, lock, stream, folders).await
        }
        Request::Listen => loopback::listen(stream).await,
        Request::Accept { port } => loopback::accept(stream, port).await,
        Request::Connect {
            socket,
            provider,
            roots,
            dial,
        } => {
            let provider = descriptor(&provider)?;
            roots.checked(spawner).await?;
            let dial = dial.try_map_owner(guest_child_process)?;
            let connect = async {
                let service = if dial.waits_for_listener() {
                    PinnedUnixDomainStream::connect_when_listening(&socket).await?
                } else {
                    PinnedUnixDomainStream::connect(&socket).await?
                };
                guest_services()
                    .hold_serving(provider.provider_id(), service, dial)
                    .await
                    .map_err(io::Error::other)
            };
            let (mut service, hold) = tokio::select! {
                result = connect => result?,
                result = wait_for_end(&mut stream) => return result,
            };
            let _serving = wsl::hold_guest_request();
            stream.reply(&hold.id()).await?;
            tokio::io::copy_bidirectional(&mut stream, &mut service).await?;
            Ok(())
        }
    }
}

/// Checks for a listener without waiting for it to appear. A vacant socket inspected under
/// a lock returns the only stream that can continue that launch.
pub async fn inspect_socket(
    spawner: &Spawner,
    guest: &GuestHome,
    socket: &Path,
    lock: Option<(PathBuf, std::time::Duration)>,
) -> io::Result<(bool, Option<GuestVacancy>)> {
    let reserve = lock.is_some();
    let request = Request::ServiceSocket {
        roots: guest.roots(),
        socket: socket.to_owned(),
        lock,
    };
    let mut stream = GuestTarget::Selected(guest).open(spawner, &request).await?;
    let listening: bool = stream.read_reply().await?;
    let vacancy = if reserve && !listening {
        Some(GuestVacancy(stream, guest.selected_program()?.clone()))
    } else {
        None
    };
    Ok((listening, vacancy))
}

/// Send a hang-up only through an already running guest. The original child
/// stream remains responsible for the exit receipt, even if the signal raced exit.
pub async fn hang_up_child(
    spawner: &Spawner,
    guest: &GuestHome,
    key: uuid::Uuid,
) -> io::Result<()> {
    GuestTarget::Running(&guest.place)
        .request(
            spawner,
            &Request::HangUpChild {
                roots: guest.roots(),
                key,
            },
        )
        .await
}

/// Dials a Linux provider service through its local Unix socket. No TCP port is exposed.
pub async fn connect(
    spawner: &Spawner,
    guest: &GuestHome,
    provider: &ProviderDescriptor,
    socket: &Path,
    dial: ServiceDial<uuid::Uuid>,
) -> io::Result<(WslStream, ProviderServiceConnectionId)> {
    let request = Request::Connect {
        provider: provider.provider_id(),
        socket: socket.to_owned(),
        roots: guest.roots(),
        dial,
    };
    let mut stream = GuestTarget::Selected(guest).open(spawner, &request).await?;
    let id = stream.read_reply().await?;
    Ok((stream, id))
}

/// Read the distribution's home from its captured login environment.
/// Reject a missing or relative `HOME`, including when read on the Windows host.
pub fn user_home(environment: &[(String, String)]) -> io::Result<&Path> {
    PathRules::Posix
        .environment_value(environment, "HOME")
        .filter(|path| PathRules::Posix.is_absolute(path))
        .map(Path::new)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "no home in the login environment",
            )
        })
}

// A held resource is released by closing its stream. The owner sends no further data.
async fn wait_for_end(stream: &mut WslStream) -> io::Result<()> {
    let mut byte = [0];
    match stream.read(&mut byte).await? {
        0 => Ok(()),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
