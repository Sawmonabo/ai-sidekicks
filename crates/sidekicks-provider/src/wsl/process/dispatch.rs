//! The host sends a command only to the selected guest. A complete final frame
//! authorizes launch, optionally after a check at the guest spawner.

use std::future::{pending, poll_fn, ready};
use std::io;
use std::time::Duration;

use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::Spawner;
use sidekicks_platforms::wsl::WslStream;

use super::{
    GuestChild, GuestCommand, GuestDispatch, GuestLaunchCheck, GuestStart, GuestVacancy,
    LaunchReply, attach_child,
};
use crate::account::credential_home::home_account;
use crate::driver::mcp_server::resources::McpServerOpening;
use crate::wsl::command::GuestExecutable;
use crate::wsl::{GuestHome, GuestLaunchSource, GuestTarget, Request};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// What the guest must receive before it can launch this provider.
pub enum GuestLaunchInput<'a> {
    /// The command needs no inherited secret.
    NoSecret,
    /// Pass the named token to the provider through an inherited pipe.
    Secret(&'a str, &'a SecretString),
    /// Hold the final empty frame until the host checks the target at dequeue.
    GrantAtDequeue,
}

enum LaunchTarget<'a> {
    Provider(&'a GuestExecutable),
    Tool(Option<&'a McpServerOpening>),
}

impl GuestVacancy {
    /// Launches only through the stream that observed the vacancy.
    pub async fn launch(
        self,
        command: GuestCommand,
        progress: Option<&mut (dyn FnMut(GuestDispatch) + Send)>,
        cancelled: impl Future<Output = ()>,
    ) -> io::Result<(GuestChild, GuestStart)> {
        let child = launch_on_stream(
            self.0,
            LaunchTarget::Provider(&self.1),
            command,
            GuestLaunchInput::NoSecret,
            GuestLaunchCheck {
                progress,
                ..GuestLaunchCheck::default()
            },
            ready(Ok(())),
            cancelled,
        )
        .await?;
        let started = GuestStart(child.release_start_lock.clone());
        Ok((child, started))
    }
}

impl GuestStart {
    /// Allows other clients to start once this service is ready.
    pub fn confirm(self) {
        self.0.cancel();
    }
}

/// Starts a configured tool on the distribution's search path. A withdrawn grant
/// cannot send the command or complete its launch after a wait for the guest.
pub async fn launch_tool(
    spawner: &Spawner,
    place: &WslPlace,
    command: GuestCommand,
    opening: Option<&McpServerOpening>,
) -> io::Result<GuestChild> {
    let cancelled = async {
        match opening {
            Some(opening) => opening.cancelled_or_expired().await,
            None => pending().await,
        }
    };
    tokio::pin!(cancelled);
    let stream = tokio::select! {
        biased;
        () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
        stream = GuestTarget::Current(place).open(spawner, &Request::LaunchTool) => stream?,
    };
    launch_on_stream(
        stream,
        LaunchTarget::Tool(opening),
        command,
        GuestLaunchInput::NoSecret,
        GuestLaunchCheck::default(),
        ready(Ok(())),
        cancelled,
    )
    .await
}

/// Verify the guest home, executable and account before dispatch. Pass tokens privately
/// to an inherited pipe. Cancellation wins until the last frame, then wait for the receipt.
pub async fn launch_checked<'a>(
    source: impl Into<GuestLaunchSource<'a>>,
    home: &GuestHome,
    command: GuestCommand,
    input: GuestLaunchInput<'_>,
    check: GuestLaunchCheck<'_>,
    before_dispatch: impl Future<Output = io::Result<()>>,
    cancelled: impl Future<Output = ()>,
) -> io::Result<GuestChild> {
    let selected = home.selected_program()?;
    let mounted = match check.account {
        Some((provider, folders)) => Some((
            provider.provider_id(),
            home_account(&folders.configuration_folder)?,
        )),
        None => None,
    };
    if let Some(folder) = check.temporary
        && home.host_path(folder.path()) != folder.host_path()
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let request = Request::Launch {
        roots: home.roots(),
        mounted,
        temporary: check.temporary.map(Into::into),
        grant_at_dequeue: matches!(input, GuestLaunchInput::GrantAtDequeue),
    };
    tokio::pin!(cancelled);
    let stream = tokio::select! {
        biased;
        () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
        result = source.into().open(home, &request) => result?,
    };
    tokio::pin!(before_dispatch);
    launch_on_stream(
        stream,
        LaunchTarget::Provider(selected),
        command,
        input,
        check,
        before_dispatch,
        cancelled,
    )
    .await
}

async fn launch_on_stream(
    mut stream: WslStream,
    target: LaunchTarget<'_>,
    command: GuestCommand,
    input: GuestLaunchInput<'_>,
    mut check: GuestLaunchCheck<'_>,
    before_dispatch: impl Future<Output = io::Result<()>>,
    cancelled: impl Future<Output = ()>,
) -> io::Result<GuestChild> {
    tokio::time::timeout(LAUNCH_TIMEOUT, async {
        tokio::pin!(cancelled);
        let (selected, opening) = match target {
            LaunchTarget::Provider(selected) => (Some(selected), None),
            LaunchTarget::Tool(opening) => (None, opening),
        };
        let frames = async {
            let prepare = async {
                // Confirm the original roots and selected program before sending
                // the environment, settings or sign-in data.
                if let Some(selected) = selected {
                    if !selected.matches(&command) {
                        return Err(io::ErrorKind::InvalidInput.into());
                    }
                    stream.reply(selected).await?;
                    stream.read_reply::<()>().await?;
                }
                if let Some(temporary) = check.temporary {
                    temporary.verify().await?;
                }
                if let Some((_, account)) = check.account {
                    account.verify().await.map_err(io::Error::from)?;
                }
                if matches!(input, GuestLaunchInput::GrantAtDequeue) {
                    stream.reply(&command).await?;
                    stream.read_reply::<()>().await?;
                    before_dispatch.await
                } else {
                    before_dispatch.await?;
                    stream.reply(&command).await
                }
            };
            tokio::select! {
                biased;
                () = &mut cancelled => return Err(io::ErrorKind::Interrupted.into()),
                result = prepare => result?,
            }
            let secret = match input {
                GuestLaunchInput::Secret(variable, value) => {
                    Some((variable, value.expose_secret()))
                }
                GuestLaunchInput::NoSecret | GuestLaunchInput::GrantAtDequeue => None,
            };
            if let Some(opening) = opening {
                opening.check().map_err(io::Error::other)?;
            }
            tokio::select! {
                biased;
                () = &mut cancelled => Err(io::ErrorKind::Interrupted.into()),
                result = stream.reply(&secret) => result,
            }
        };
        if let Some(opening) = opening {
            // A stream can stall halfway through either frame. Recheck ownership
            // before the first byte and each time the transport becomes writable.
            tokio::pin!(frames);
            let mut checking = None;
            poll_fn(|context| {
                let check = checking.get_or_insert_with(|| Box::pin(opening.verify()));
                std::task::ready!(check.as_mut().poll(context)).map_err(io::Error::other)?;
                checking = None;
                frames.as_mut().poll(context)
            })
            .await?;
        } else {
            frames.await?;
        }
        // The guest requires the entire final frame, including an explicit absent secret.
        // Record its handoff before the next wait, even if the caller then times out.
        if let Some(progress) = &mut check.progress {
            progress(GuestDispatch::Sent);
        }
        match stream.read_reply().await? {
            LaunchReply::Started(process_id, key) => Ok(attach_child(stream, process_id, key)),
            LaunchReply::Refused(reason) => {
                if let Some(progress) = check.progress {
                    progress(GuestDispatch::Refused);
                }
                Err(io::Error::other(reason))
            }
        }
    })
    .await?
}
