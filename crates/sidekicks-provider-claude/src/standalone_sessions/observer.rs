//! The session list follows each distinct configuration home once. Registry
//! changes invalidate activity. Only Claude's own list can supply that activity.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::future::BoxFuture;
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::directory::{ConversationStatus, SessionActivity};
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    StandaloneTerminalActivity, StandaloneTerminalSession,
};
use sidekicks_provider::driver::session_messages::{WriterSnapshot, conversation_reference};
use sidekicks_provider::wsl::{GuestTarget, account_guest};
use sidekicks_std::file::run_on_blocking_thread;

use super::distribution::terminal_homes;
use super::{ListPurpose, read_standalone_sessions};
use crate::DESCRIPTOR;
use crate::inbox::distribution::GuestTerminal;
use crate::inbox::guest::TerminalOperation;
use crate::lifecycle::{ClaudeDriver, internal};
use crate::live_sessions::{RegistryMember, RegistryWatch};

type Publish = dyn Fn(WriterSnapshot) + Send + Sync;

enum Changes {
    Native(Box<RegistryWatch>),
    Distribution(WslStream),
}

impl Changes {
    async fn open(home: &Path, guest: Option<&GuestTerminal>) -> io::Result<Self> {
        match guest {
            Some(guest) => Ok(Self::Distribution(
                guest
                    .open(TerminalOperation::WatchWriters(home.to_owned()))
                    .await?,
            )),
            None => Ok(Self::Native(Box::new(
                RegistryWatch::open(home.to_owned()).await?,
            ))),
        }
    }

    async fn next(&mut self) -> io::Result<Vec<RegistryMember>> {
        match self {
            Self::Native(watch) => watch.next().await,
            Self::Distribution(stream) => stream.read_reply().await,
        }
    }
}

/// Arm before asking Claude for activity. A standalone terminal has no app
/// binding that would otherwise keep its configuration home under observation.
pub(super) async fn terminal_change(
    home: &Path,
    guest: Option<&GuestTerminal>,
    native: String,
) -> io::Result<BoxFuture<'static, ()>> {
    let selected = move |members: &mut Vec<RegistryMember>| {
        members.retain(|member| member.native.as_ref() == Some(&native));
    };
    let mut watch = Changes::open(home, guest).await?;
    let mut previous = watch.next().await?;
    selected(&mut previous);
    Ok(Box::pin(async move {
        loop {
            match watch.next().await {
                Ok(mut current) => {
                    selected(&mut current);
                    if current != previous {
                        return;
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "could not follow terminal activity for a receipt");
                    std::future::pending::<()>().await;
                    return;
                }
            }
        }
    }))
}

impl ClaudeDriver {
    /// Changes of guest or installation discard the old selection. A guest that
    /// has stopped can only be opened again by an explicit action elsewhere.
    pub(super) async fn follow_writers(
        self: Arc<Self>,
        place: Option<WslPlace>,
        home: PathBuf,
        publish: Arc<Publish>,
    ) {
        let mut running = wsl::running_distributions(&self.sources.spawner);
        let mut installations = self.sources.ports.installation_changes.subscribe();
        loop {
            running.mark_unchanged();
            let disconnected = place
                .as_ref()
                .and_then(|place| wsl::server_disconnect(&self.sources.spawner, place));
            let connected = place.is_none() || disconnected.is_some();
            let observe = async {
                if let Err(error) = self
                    .watch_home(place.as_ref(), &home, connected, &*publish)
                    .await
                {
                    tracing::warn!(%error, "could not observe Claude conversation ownership");
                    publish(WriterSnapshot::Unverified);
                }
            };
            let restart = async {
                tokio::select! {
                    changed = installations.changed() => changed.is_ok(),
                    changed = async {
                        if let Some(disconnected) = disconnected {
                            disconnected.cancelled().await;
                            true
                        } else {
                            loop {
                                if running.changed().await.is_err() { break false; }
                                if place.as_ref().is_some_and(|place|wsl::is_live(&self.sources.spawner,place)) { break true; }
                            }
                        }
                    }, if place.is_some() => changed,
                }
            };
            tokio::pin!(restart);
            let again = tokio::select! {
                again = &mut restart => again,
                () = observe => restart.await,
            };
            if !again {
                return;
            }
        }
    }

    async fn watch_home(
        &self,
        place: Option<&WslPlace>,
        home: &Path,
        connected: bool,
        publish: &Publish,
    ) -> Result<(), DriverError> {
        let sources = &self.sources;
        let mut guest = if let Some(place) = place {
            if !connected {
                let inventory = wsl::distributions(&sources.spawner)
                    .await
                    .map_err(internal)?;
                let stopped = inventory
                    .iter()
                    .any(|entry| entry.place == *place && !entry.is_running);
                publish(if stopped {
                    WriterSnapshot::Stopped
                } else {
                    WriterSnapshot::Unverified
                });
                return Ok(());
            }
            Some(
                account_guest(
                    &sources.spawner,
                    &sources.command_search,
                    &DESCRIPTOR,
                    GuestTarget::Running(place),
                    None,
                )
                .await?,
            )
        } else {
            None
        };
        let owner = sources
            .check_conversation_home(home, guest.as_deref())
            .await?;
        let selected = owner.retain(&sources.data_folder, guest.as_mut()).await?;
        let terminal = guest.map(|home| GuestTerminal {
            home,
            spawner: sources.spawner.clone(),
        });
        let mut changes = Changes::open(home, terminal.as_ref())
            .await
            .map_err(internal)?;
        let mut previous = None;
        loop {
            let mut members = changes.next().await.map_err(internal)?;
            if let Some(selected) = &selected {
                let selected = selected.clone();
                run_on_blocking_thread(move || selected.verify_entry())
                    .await
                    .map_err(internal)?;
            }
            let started = self.launcher.live_process_ids(place);
            members.retain(|member| !started.contains(&member.pid));
            if previous.as_ref() == Some(&members) {
                continue;
            }
            let mut snapshot = HashMap::new();
            let mut writers = HashMap::new();
            for member in &members {
                let Some(native) = member.native.as_deref().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let reference =
                    conversation_reference(&DESCRIPTOR.provider_id(), place, home, native);
                let writer = if writers.insert(reference, member.pid).is_some() {
                    ConversationWriter::Unverified
                } else {
                    ConversationWriter::External
                };
                snapshot.insert(
                    reference,
                    ConversationStatus {
                        writer,
                        activity: None,
                    },
                );
            }
            // A terminal can exit before the desktop's current work finishes.
            // Only this process can carry context from before that overlap.
            if !writers.is_empty()
                && let Some(parts) = self.composed_parts()
            {
                for live in parts.slots().live_sessions() {
                    let legs = &live.spawn_bound_legs;
                    if let Some(folder) = legs.config_folder()
                        && writers.contains_key(&conversation_reference(
                            &DESCRIPTOR.provider_id(),
                            legs.guest.as_ref().map(|guest| &guest.place),
                            &folder,
                            &live.provider_session_id,
                        ))
                    {
                        live.overlapped_terminal.store(true, Ordering::Release);
                    }
                }
            }
            let unread = members
                .iter()
                .any(|entry| entry.native.as_ref().is_none_or(String::is_empty));
            previous = Some(members);
            if unread {
                publish(WriterSnapshot::Unverified);
                continue;
            }
            // Publish the hold before queuing behind another list or waiting for
            // a CLI reply. A failure to report activity cannot unlock this writer.
            publish(WriterSnapshot::Running(snapshot.clone()));
            if snapshot.is_empty() {
                continue;
            }
            let listed = match self.activity_in(place, home).await {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!(%error, "could not read Claude terminal activity");
                    continue;
                }
            };
            for entry in listed {
                let Some(status) = snapshot.get_mut(&entry.reference) else {
                    continue;
                };
                if status.writer != ConversationWriter::External
                    || entry.process_id.as_ref() != writers.get(&entry.reference)
                {
                    continue;
                }
                status.activity = match entry.activity {
                    StandaloneTerminalActivity::Working => Some(SessionActivity::Running),
                    StandaloneTerminalActivity::WaitingOnPerson { .. } => {
                        Some(SessionActivity::Waiting)
                    }
                    StandaloneTerminalActivity::Idle => Some(SessionActivity::Idle),
                    StandaloneTerminalActivity::Reported { .. } => None,
                };
            }
            publish(WriterSnapshot::Running(snapshot));
        }
    }

    async fn activity_in(
        &self,
        place: Option<&WslPlace>,
        folder: &Path,
    ) -> Result<Vec<StandaloneTerminalSession>, DriverError> {
        let _one_read = self.standalone_list.lock().await;
        let home = terminal_homes(&self.sources)
            .await?
            .into_iter()
            .find(|home| home.place() == place && home.config_folder() == folder)
            .ok_or_else(|| {
                internal(io::Error::other(
                    "Claude's original configuration is unavailable",
                ))
            })?;
        read_standalone_sessions(
            &self.sources,
            &[home],
            &self.launcher,
            ListPurpose::Activity,
        )
        .await
    }
}
