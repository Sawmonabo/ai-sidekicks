//! The wrapper channel of a session on the relay's executor.

use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{HeldFolder, PathRules};
use sidekicks_provider::command::channel::endpoint::{CommandEndpoint, CommandWatch};
use sidekicks_provider::command::channel::follower::CommandChannelFollower;
use sidekicks_provider::command::channel::records::LineCapture;
use sidekicks_provider::command::channel::{CommandChannel, REQUESTS_FOLDER, command_channel_root};
use sidekicks_provider::command::running_set::RunningCommandSets;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::executor::{CodexExecutor, ExecutorProcess};
use super::{CodexExecRelay, SessionChannel};

/// The paths shared by the conversation's profiles and its selected relay.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CodexChannelFolders {
    /// The wrapper and askpass publish records here.
    pub(crate) folder: PathBuf,
    /// Only the channel owner writes requests here.
    pub(crate) requests: PathBuf,
}

impl CodexChannelFolders {
    /// Spell both paths on the executor's machine, including the last separator.
    pub(crate) fn new(folder: PathBuf, guest: bool) -> Arc<Self> {
        let requests = folder.join(REQUESTS_FOLDER);
        if guest {
            Arc::new(Self {
                folder: PathRules::NATIVE.posix_form(&folder).into(),
                requests: PathRules::NATIVE.posix_form(&requests).into(),
            })
        } else {
            Arc::new(Self { folder, requests })
        }
    }
}

/// The service selects the grant before launch and opens it lazily on the first command.
pub(super) struct ChannelReservation {
    folders: Arc<CodexChannelFolders>,
    previous: Mutex<Option<Arc<SessionChannel>>>,
    // Until Launch arrives there is no directory identity for cleanup. A later
    // service launch must give its profiles a fresh name, even on a hard guest exit.
    unconfirmed_guest_open: Mutex<Option<u64>>,
    /// Rebind an opened channel when its service replaces the executor.
    pub(super) opened: OnceCell<Arc<SessionChannel>>,
}

enum ChannelClose {
    ReplacingWatch,
    RetiringGrant,
}

impl ChannelReservation {
    // A lost Launch answer gives no identity with which to reclaim a guest leaf.
    fn needs_new_folder(&self, launch: u64) -> bool {
        lock(&self.unconfirmed_guest_open).is_some_and(|started| started != launch)
    }

    // Called under the reservation lock. A start already holding the old slot
    // can only be refused. New arrivals agree on one successor and one close.
    fn replace_ended(slot: &mut Arc<Self>) {
        if let Some(channel) = slot.opened.get()
            && channel.ended.is_cancelled()
        {
            *slot = Arc::new(Self {
                folders: Arc::clone(&slot.folders),
                previous: Mutex::new(Some(Arc::clone(channel))),
                unconfirmed_guest_open: Mutex::new(None),
                opened: OnceCell::new(),
            });
        }
    }

    async fn close_previous(&self) -> io::Result<()> {
        let previous = lock(&self.previous).clone();
        if let Some(channel) = previous {
            channel.close(ChannelClose::ReplacingWatch).await?;
            lock(&self.previous).take_if(|held| Arc::ptr_eq(held, &channel));
        }
        Ok(())
    }
}

impl SessionChannel {
    // Prune the session parent only at final close. Other services may still
    // hold channels there. Replacing a watcher keeps the parent for reuse.
    async fn close(&self, reason: ChannelClose) -> io::Result<()> {
        match self.follower.close_channel().await {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            Err(_) => return Ok(()),
            Ok(()) => {}
        }
        if let ChannelClose::RetiringGrant = reason
            && let Some(parent) = self.native_parent.clone()
            && let Some(path) = self.channel.folder().parent().map(PathBuf::from)
            && let Err(error) = tokio::task::spawn_blocking(move || parent.remove_empty(&path))
                .await
                .map_err(io::Error::other)?
            && !matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            )
        {
            return Err(error);
        }
        Ok(())
    }
}

impl CodexExecRelay {
    /// Retire a closed session, or every channel at permanent service teardown.
    /// Remove authority synchronously. Await only the retired channels' own cleanup.
    pub(crate) fn forget_commands(
        &self,
        session: Option<SessionId>,
    ) -> impl Future<Output = io::Result<()>> + use<> {
        if let Some(session_id) = session {
            self.retire_session_environments(session_id);
        } else {
            lock(&self.endpoint).take();
            lock(&self.session_environments).clear();
        }
        let removed: Vec<_> = {
            let mut channels = lock(&self.channels);
            let mut commands = lock(&self.commands);
            if let Some(session_id) = session {
                commands.retain(|(id, _), _| *id != session_id);
                channels.remove(&session_id).into_iter().collect()
            } else {
                commands.clear();
                channels.drain().map(|(_, channel)| channel).collect()
            }
        };
        async move {
            let closed = futures::future::join_all(removed.into_iter().map(|slot| async move {
                slot.close_previous().await?;
                if let Some(channel) = slot.opened.get() {
                    channel.close(ChannelClose::RetiringGrant).await?;
                }
                Ok::<_, io::Error>(())
            }))
            .await;
            closed.into_iter().collect()
        }
    }

    /// Select once before a start can wait. An ended watcher retires even if
    /// the same executor is still serving this session.
    pub(super) fn channel_for_start(&self, session: SessionId) -> Option<Arc<ChannelReservation>> {
        let mut channels = lock(&self.channels);
        let slot = channels.get_mut(&session)?;
        if slot.needs_new_folder(self.current_service_start()) {
            return None;
        }
        ChannelReservation::replace_ended(slot);
        Some(Arc::clone(slot))
    }

    /// Bind only channels still registered on this machine. A lost watch retires its
    /// own endpoint. The next launch must create the reserved path exclusively again.
    pub(super) async fn rebind_channels(&self, process: &ExecutorProcess) -> io::Result<()> {
        let opened: Vec<_> = lock(&self.channels)
            .iter()
            .filter_map(|(session, slot)| {
                slot.opened
                    .get()
                    .map(|channel| (*session, Arc::clone(slot), Arc::clone(channel)))
            })
            .collect();
        for (session, slot, channel) in opened {
            if !self.keeps_channel(session, &slot) {
                continue;
            }
            let bound = if channel.ended.is_cancelled() {
                Ok(false)
            } else {
                match process {
                    ExecutorProcess::Guest(_, key) => channel.channel.rebind_guest(*key).await,
                    ExecutorProcess::Local(pin) => {
                        channel.channel.bind(pin.clone());
                        Ok(true)
                    }
                }
            };
            let replacement = {
                let mut channels = lock(&self.channels);
                let Some(kept) = channels
                    .get_mut(&session)
                    .filter(|kept| Arc::ptr_eq(kept, &slot))
                else {
                    continue;
                };
                if !channel.ended.is_cancelled() && bound? {
                    continue;
                }
                channel.ended.cancel();
                ChannelReservation::replace_ended(kept);
                Arc::clone(kept)
            };
            if let Err(error) = replacement.close_previous().await {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    %session,
                    "could not retire a disconnected command channel"
                );
            }
        }
        Ok(())
    }

    fn keeps_channel(&self, session: SessionId, slot: &Arc<ChannelReservation>) -> bool {
        lock(&self.channels)
            .get(&session)
            .is_some_and(|kept| Arc::ptr_eq(kept, slot))
    }

    /// Retain this service's channel through a reconnect. Another service or a reopened
    /// session gets a different name even if the first channel is still shutting down.
    pub(crate) fn reserve_channel(
        &self,
        session_id: SessionId,
        guest: Option<&GuestHome>,
    ) -> Arc<CodexChannelFolders> {
        let mut channels = lock(&self.channels);
        // A failed opening may never have installed a record. Reclaim its unused grant
        // once neither a prepared profile nor an opening command holds it.
        let launch = self.current_service_start();
        channels.retain(|_, slot| {
            if slot.needs_new_folder(launch) {
                return false;
            }
            slot.opened.initialized()
                || lock(&slot.previous).is_some()
                || Arc::strong_count(slot) > 1
                || Arc::strong_count(&slot.folders) > 1
        });
        let slot = channels.entry(session_id).or_insert_with(|| {
            let root = guest.map_or_else(
                || self.dependencies.command_channel_root.clone(),
                |home| command_channel_root(&home.data),
            );
            let folder = root
                .join(session_id.to_string())
                .join(mint_uuid_v7().to_string());
            Arc::new(ChannelReservation {
                folders: CodexChannelFolders::new(folder, guest.is_some()),
                previous: Mutex::new(None),
                unconfirmed_guest_open: Mutex::new(None),
                opened: OnceCell::new(),
            })
        });
        Arc::clone(&slot.folders)
    }

    /// The profile must still grant the folders this service will open.
    pub(super) fn holds_profile(
        &self,
        session_id: SessionId,
        folders: &Arc<CodexChannelFolders>,
    ) -> bool {
        lock(&self.channels).get(&session_id).is_some_and(|slot| {
            Arc::ptr_eq(&slot.folders, folders)
                && !slot.needs_new_folder(self.current_service_start())
        })
    }

    /// Open only the channel already selected for the session's profile. Return `None`
    /// before command registration or without an executor, and an error on a stale grant.
    pub(super) async fn session_channel(
        &self,
        session_id: SessionId,
        executor: &CodexExecutor,
        slot: &Arc<ChannelReservation>,
    ) -> io::Result<Option<Arc<SessionChannel>>> {
        let (Some(sets), Some(process)) = (
            self.dependencies.command_output.port().cloned(),
            executor.process().cloned(),
        ) else {
            return Ok(None);
        };
        if !self.keeps_channel(session_id, slot) {
            return Err(ErrorKind::NotConnected.into());
        }
        let launch = self.current_service_start();
        let is_current = || {
            launch == self.current_service_start()
                && executor.is_running()
                && lock(&self.executor)
                    .as_deref()
                    .is_some_and(|current| std::ptr::eq(current, executor))
        };
        // Keep service restart out only between checking the pinned executor and
        // publishing this channel for its next rebind. Open and close can wait on a guest.
        let mut publication = None;
        let channel = slot
            .opened
            .get_or_try_init(|| async {
                slot.close_previous().await?;
                {
                    // Mark an unconfirmed guest launch under the same grant lock
                    // that advances the service generation and selects profiles.
                    let channels = lock(&self.channels);
                    if !is_current()
                        || !channels
                            .get(&session_id)
                            .is_some_and(|held| Arc::ptr_eq(held, slot))
                    {
                        return Err(io::Error::from(ErrorKind::NotConnected));
                    }
                    if matches!(process, ExecutorProcess::Guest(..)) {
                        *lock(&slot.unconfirmed_guest_open) = Some(launch);
                    }
                }
                let channel = self
                    .open_session_channel(session_id, &slot.folders, sets, process)
                    .await?;
                let starting = self.starting.lock().await;
                *lock(&slot.unconfirmed_guest_open) = None;
                if !is_current() && self.keeps_channel(session_id, slot) {
                    drop(starting);
                    // Retain the opened identity if the guest disconnected before
                    // publication. A later start can retire only that proven leaf.
                    *lock(&slot.previous) = Some(channel);
                    slot.close_previous().await?;
                    return Err(io::Error::from(ErrorKind::NotConnected));
                }
                publication = Some(starting);
                Ok(channel)
            })
            .await?;
        drop(publication);
        // When close won before publication it had no open channel to clean up.
        if self.keeps_channel(session_id, slot) {
            if !is_current() || channel.ended.is_cancelled() {
                return Err(ErrorKind::NotConnected.into());
            }
            return Ok(Some(Arc::clone(channel)));
        }
        channel.close(ChannelClose::RetiringGrant).await?;
        Err(io::Error::new(
            ErrorKind::NotFound,
            "the session closed while its command channel opened",
        ))
    }

    async fn open_session_channel(
        &self,
        session_id: SessionId,
        folders: &CodexChannelFolders,
        sets: Arc<RunningCommandSets>,
        process: ExecutorProcess,
    ) -> io::Result<Arc<SessionChannel>> {
        let (channel, watch, native_parent) = match process {
            ExecutorProcess::Guest(place, key) => {
                let name = folders
                    .folder
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| uuid::Uuid::parse_str(name).ok())
                    .ok_or(ErrorKind::InvalidInput)?;
                let (channel, watch) = CommandEndpoint::open_guest(
                    &self.dependencies.spawner,
                    &place,
                    session_id,
                    name,
                    sidekicks_provider::command::channel::prefix::GuestLaunch::Executor(key),
                )
                .await?;
                if channel.folder().as_os_str() != folders.folder.as_os_str()
                    || channel.requests_folder().as_os_str() != folders.requests.as_os_str()
                {
                    channel.close().await?;
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "the distribution opened a different command channel",
                    ));
                }
                (channel, watch, None)
            }
            ExecutorProcess::Local(pin) => {
                let folder = folders.folder.clone();
                let caller_processes = Arc::clone(&self.dependencies.caller_processes);
                let wrapper = self.dependencies.wrapper_program.clone();
                let askpass = self.dependencies.askpass_program.clone();
                let (channel, parent) = tokio::task::spawn_blocking(move || {
                    CommandChannel::open_with_parent(folder, caller_processes, &wrapper, &askpass)
                })
                .await
                .map_err(io::Error::other)??;
                let watch = match channel.watch().await {
                    Ok(watch) => watch,
                    Err(error) => {
                        channel.close().await?;
                        return Err(error);
                    }
                };
                channel.bind(pin);
                (
                    CommandEndpoint::from(Arc::new(channel)),
                    CommandWatch::from(watch),
                    Some(Arc::new(parent)),
                )
            }
        };
        match self.follow_session_channel(session_id, &channel, sets, watch, native_parent) {
            Ok(followed) => Ok(followed),
            Err(error) => {
                if let Err(close_error) = channel.close().await {
                    tracing::warn!(
                        %session_id,
                        error = &close_error as &(dyn std::error::Error + 'static),
                        "a command channel that could not be followed left its folder behind"
                    );
                }
                Err(error)
            }
        }
    }

    // The opened `channel` bound to the pinned executor and followed into `sets`.
    fn follow_session_channel(
        &self,
        session_id: SessionId,
        channel: &CommandEndpoint,
        sets: Arc<RunningCommandSets>,
        watch: CommandWatch,
        native_parent: Option<Arc<HeldFolder>>,
    ) -> std::io::Result<Arc<SessionChannel>> {
        let environment = channel
            .environment()
            .into_iter()
            .map(|(name, value)| {
                value
                    .into_string()
                    .map(|value| (name.to_owned(), value))
                    .map_err(|value| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("the path {} is no text", value.to_string_lossy()),
                        )
                    })
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        // The relay's channel serves the session's own service, never a run's process apart.
        let followed = sidekicks_provider::command::channel::records::follow_channel_records(
            session_id,
            None,
            channel.clone(),
            watch,
            sets,
            Arc::clone(&self.dependencies.input_waits),
            LineCapture {
                capture: Arc::clone(&self.dependencies.command_capture),
                noted_calls: None,
            },
        );
        let ended = CancellationToken::new();
        let completion = ended.clone().drop_guard();
        let follower = tokio::spawn(async move {
            let _completion = completion;
            // The watch failing ends the following; the rows keep what Codex reports of them.
            if let Err(error) = followed.await {
                tracing::error!(
                    %session_id,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a Codex session's relayed command channel stopped being followed"
                );
            }
        });
        Ok(Arc::new(SessionChannel {
            channel: channel.clone(),
            environment,
            ended,
            native_parent,
            follower: CommandChannelFollower::new(channel.clone(), Some(follower)),
        }))
    }
}
