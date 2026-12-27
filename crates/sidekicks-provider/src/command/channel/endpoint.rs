//! A conversation's command channel in the place that runs its shell. The provider's
//! executable, wrapper and askpass must all be inspected by that same kernel.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    FolderArrivalWatch, PathRules, PinnedProcess, Spawner, ToolMemoryCap, limit_tool_memory,
};

use super::guest::{Call, GuestChannel, Launch, Operation};
use super::prefix::{GuestLaunch, GuestPolicy};
use super::stop::{CommandParties, StoppedCommandParties};
use super::{CommandChannel, DaemonRequest, PartyId, REQUESTS_FOLDER};
use crate::wsl::Request;

/// Where a channel admits wrappers and inspects its processes.
#[derive(Clone)]
pub struct CommandEndpoint(Owner);

#[derive(Clone)]
enum Owner {
    Native(Arc<CommandChannel>),
    Distribution(Arc<GuestChannel>),
}

/// The watch made before the provider runs its first command.
pub struct CommandWatch(pub(super) Watch);

pub(super) enum Watch {
    Local(FolderArrivalWatch),
    Guest(WslStream),
}

/// The processes pinned before the provider is told to stop a command.
pub struct CommandStop(Pins);

enum Pins {
    Local(Arc<CommandChannel>, CommandParties),
    Guest(WslStream),
}

impl From<Arc<CommandChannel>> for CommandEndpoint {
    fn from(value: Arc<CommandChannel>) -> Self {
        Self(Owner::Native(value))
    }
}

impl From<FolderArrivalWatch> for CommandWatch {
    fn from(value: FolderArrivalWatch) -> Self {
        Self(Watch::Local(value))
    }
}

impl CommandEndpoint {
    /// Opens the channel in a distribution. Only the server supplies the program paths and the
    /// channel root. Dropping the watch ends admission and removes its folder. An
    /// existing executor requires a live guest and its original registration.
    /// Fails on a lost registration, transport error or channel creation failure.
    pub async fn open_guest(
        spawner: &Spawner,
        place: &sidekicks_contracts::place::WslPlace,
        session: sidekicks_contracts::session::id::SessionId,
        name: uuid::Uuid,
        launch: GuestLaunch,
    ) -> io::Result<(Self, CommandWatch)> {
        let mut stream = if matches!(launch, GuestLaunch::Executor(_)) {
            wsl::observe(spawner, place, &Request::Commands)
                .await?
                .ok_or(io::ErrorKind::NotConnected)?
        } else {
            wsl::open(spawner, place, &Request::Commands).await?
        };
        stream
            .reply(&Call::Open {
                session,
                name,
                launch,
            })
            .await?;
        let launch = stream.read_reply::<Launch>().await?;
        let channel = GuestChannel {
            spawner: spawner.clone(),
            place: place.clone(),
            launch,
            policy: GuestPolicy::default(),
        };
        Ok((
            Self(Owner::Distribution(Arc::new(channel))),
            CommandWatch(Watch::Guest(stream)),
        ))
    }

    /// Programs in this distribution, or the native pair supplied by the driver.
    pub fn programs<'a>(&'a self, wrapper: &'a Path, askpass: &'a Path) -> (&'a Path, &'a Path) {
        match &self.0 {
            Owner::Native(_) => (wrapper, askpass),
            Owner::Distribution(guest) => (&guest.launch.wrapper, &guest.launch.askpass),
        }
    }

    /// The local path in the provider's own spelling.
    pub fn folder(&self) -> &Path {
        match &self.0 {
            Owner::Native(channel) => channel.folder(),
            Owner::Distribution(guest) => &guest.launch.folder,
        }
    }

    /// The subfolder the sandbox protects from writes by the provider's commands.
    pub fn requests_folder(&self) -> PathBuf {
        let path = self.folder().join(REQUESTS_FOLDER);
        if self.guest().is_some() {
            PathRules::NATIVE.posix_form(&path).into()
        } else {
            path
        }
    }

    /// The variables that point the provider's shell at its own command channel.
    pub fn environment(&self) -> Vec<(&'static str, OsString)> {
        match &self.0 {
            Owner::Native(channel) => channel.environment(),
            Owner::Distribution(guest) => vec![
                (
                    super::COMMAND_CHANNEL_VARIABLE,
                    guest.launch.folder.clone().into_os_string(),
                ),
                (
                    super::COMMAND_CHANNEL_KEY_VARIABLE,
                    guest.launch.key.clone().into(),
                ),
            ],
        }
    }

    /// Binds a native child to the channel it was launched with.
    pub fn bind(&self, process: PinnedProcess) {
        if let Owner::Native(channel) = &self.0 {
            channel.bind(process);
        }
    }

    /// Binds a guest child while the server still holds the pin from its launch.
    pub async fn bind_guest(&self, key: uuid::Uuid) -> io::Result<()> {
        if self.rebind_guest(key).await? {
            Ok(())
        } else {
            Err(io::ErrorKind::NotConnected.into())
        }
    }

    /// Returns false only if the distribution has lost the old channel. A missing
    /// child pin or a failed transport is an error, never permission to replace a watch.
    pub async fn rebind_guest(&self, key: uuid::Uuid) -> io::Result<bool> {
        let guest = self.guest().ok_or(io::ErrorKind::InvalidInput)?;
        guest.open(Operation::Bind(key)).await?.read_reply().await
    }

    /// The process a local test's launch is bound to.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bound_process_id(&self) -> Option<u32> {
        self.local()?.bound_process_id()
    }

    /// Holds every admitted process in a command tree across the provider's own stop.
    pub async fn prepare_stop(&self, party: PartyId) -> io::Result<Option<CommandStop>> {
        Ok(match &self.0 {
            Owner::Native(channel) => channel
                .read_command_parties(party)
                .map(|parties| CommandStop(Pins::Local(Arc::clone(channel), parties))),
            Owner::Distribution(guest) => {
                let mut stream = guest.open(Operation::Hold(party)).await?;
                stream
                    .read_reply::<bool>()
                    .await?
                    .then_some(CommandStop(Pins::Guest(stream)))
            }
        })
    }

    pub(super) fn local(&self) -> Option<&CommandChannel> {
        match &self.0 {
            Owner::Native(channel) => Some(channel),
            Owner::Distribution(_) => None,
        }
    }

    pub(super) fn guest(&self) -> Option<&GuestChannel> {
        match &self.0 {
            Owner::Native(_) => None,
            Owner::Distribution(guest) => Some(guest),
        }
    }

    /// Uses the kernel that admitted the wrapper, including when the service runs elsewhere.
    pub(super) async fn limit_memory(
        &self,
        party: PartyId,
        bytes: u64,
    ) -> io::Result<ToolMemoryCap> {
        match &self.0 {
            Owner::Native(channel) => {
                let wrapper = channel
                    .party_process(party)
                    .ok_or(io::ErrorKind::NotFound)?;
                limit_tool_memory(wrapper, bytes).await
            }
            Owner::Distribution(guest) => {
                let mut stream = guest.open(Operation::LimitMemory(party, bytes)).await?;
                let group = stream.read_reply().await?;
                Ok(ToolMemoryCap {
                    group,
                    stopped: Box::pin(async move { stream.read_reply().await }),
                })
            }
        }
    }

    pub(super) async fn forget_party(&self, party: PartyId) {
        match &self.0 {
            Owner::Native(channel) => channel.forget_party(party).await,
            Owner::Distribution(guest) => {
                if let Err(error) = guest.request(Operation::Forget(party)).await {
                    tracing::warn!(%error, "a guest command party could not be retired");
                }
            }
        }
    }

    pub(super) async fn send_request(
        &self,
        party: PartyId,
        request: &DaemonRequest,
    ) -> io::Result<()> {
        match &self.0 {
            Owner::Native(channel) => channel.send_request(party, request).await,
            Owner::Distribution(guest) => {
                guest.request(Operation::Send(party, request.clone())).await
            }
        }
    }

    /// Removes a local channel, or waits for the distribution to retire its watch.
    pub async fn close(&self) -> io::Result<()> {
        match &self.0 {
            Owner::Native(channel) => channel.close().await,
            Owner::Distribution(guest) => {
                guest
                    .request(Operation::Close(guest.launch.opened.clone()))
                    .await
            }
        }
    }
}

impl CommandStop {
    /// Stops the pinned tree and returns its process wait once every stop has been sent.
    pub async fn stop(self, wait: Duration) -> io::Result<StoppedCommandParties> {
        match self.0 {
            Pins::Local(channel, parties) => channel.stop_command_parties(parties, wait).await,
            Pins::Guest(mut stream) => {
                stream.reply(&wait).await?;
                stream.read_reply::<()>().await?;
                Ok(StoppedCommandParties::watch_guest(stream))
            }
        }
    }
}
