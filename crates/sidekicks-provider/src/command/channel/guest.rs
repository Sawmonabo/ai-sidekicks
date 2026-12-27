//! The provider's command channel in a distribution. Pins, admission, file watches and
//! terminal reads stay with the guest kernel. Only admitted events reach the daemon.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_platforms::{
    DirectoryIdentity, FileAppendWatch, FolderArrivalWatch, HeldFolder, InputTerminal,
    PinnedProcess, Spawner, limit_tool_memory, pin_child_process,
};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::prefix::{GuestLaunch, GuestPolicy};
use super::{
    CommandChannel, DaemonRequest, PartyId, PartyRecord, ReceivedRecord, command_channel_root,
    public_key_hex,
};
use crate::command::askpass::command_askpass_program_path;
use crate::command::waiting_checks::{SystemInputWaitReader, WaitingChecks, WaitingState};
use crate::command::wrapper::command_wrapper_program_path;
use crate::wsl::Request;

static CHANNELS: LazyLock<Mutex<HashMap<Uuid, Weak<LiveChannel>>>> = LazyLock::new(Mutex::default);
static CHILDREN: LazyLock<Mutex<HashMap<Uuid, PinnedProcess>>> = LazyLock::new(Mutex::default);

/// Finds a child by its launch key in this distribution. Fails after its registration ends.
pub fn guest_child_process(key: Uuid) -> io::Result<PinnedProcess> {
    lock(&CHILDREN)
        .get(&key)
        .cloned()
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

/// A launch can bind a channel until the guest reaps that child. No pid supplied by the host
/// is interpreted in a distribution.
pub(crate) struct ChildRegistration(Uuid);

impl ChildRegistration {
    /// Holds the actual launched child, including while a provider initializes.
    pub(crate) fn new(pid: u32) -> io::Result<Self> {
        let key = mint_uuid_v7();
        let process = pin_child_process(pid)?;
        lock(&CHILDREN).insert(key, process);
        Ok(Self(key))
    }

    /// The opaque key carried on the daemon's private child stream.
    pub(crate) fn key(&self) -> Uuid {
        self.0
    }
}

impl Drop for ChildRegistration {
    fn drop(&mut self) {
        lock(&CHILDREN).remove(&self.0);
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Call {
    Open {
        session: SessionId,
        name: Uuid,
        launch: GuestLaunch,
    },
    Control {
        channel: Uuid,
        operation: Operation,
    },
}

#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    Bind(Uuid),
    Prepare(Uuid),
    Retire(Uuid),
    Advance(Uuid, u64),
    Send(PartyId, DaemonRequest),
    Hold(PartyId),
    LimitMemory(PartyId, u64),
    Tail(PartyId),
    Forget(PartyId),
    Close(OpenedFolder),
}

// Only the guest selects the data root. On a new server the launch identity
// distinguishes an interrupted watch from a later channel at the same name.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct OpenedFolder {
    session: SessionId,
    name: Uuid,
    identity: DirectoryIdentity,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    id: Uuid,
    pub(super) opened: OpenedFolder,
    pub(super) folder: PathBuf,
    pub(super) key: String,
    pub(super) wrapper: PathBuf,
    pub(super) prefix: Option<PathBuf>,
    pub(super) askpass: PathBuf,
}

pub(super) struct GuestChannel {
    pub(super) spawner: Spawner,
    pub(super) place: WslPlace,
    pub(super) launch: Launch,
    pub(super) policy: GuestPolicy,
}

impl GuestChannel {
    pub(super) async fn retire(&self, key: Uuid) -> io::Result<()> {
        tokio::time::timeout(
            super::stop::COMMAND_STOP_WAIT * 2,
            self.request(Operation::Retire(key)),
        )
        .await?
    }

    pub(super) async fn advance(&self, key: Uuid, revision: u64) -> io::Result<()> {
        tokio::time::timeout(
            super::stop::COMMAND_STOP_WAIT,
            self.request(Operation::Advance(key, revision)),
        )
        .await?
    }

    pub(super) async fn open(&self, operation: Operation) -> io::Result<WslStream> {
        let mut stream = match &operation {
            Operation::Bind(_)
            | Operation::Prepare(_)
            | Operation::Advance(..)
            | Operation::Send(
                _,
                DaemonRequest::Go {
                    permit: Some(_), ..
                },
            )
            | Operation::Send(_, DaemonRequest::Prefix { .. })
            | Operation::Retire(_)
            | Operation::Close(_) => wsl::observe(&self.spawner, &self.place, &Request::Commands)
                .await?
                .ok_or(io::ErrorKind::NotConnected)?,
            _ => wsl::open(&self.spawner, &self.place, &Request::Commands).await?,
        };
        // The guest validates the process pin again before publishing the verdict.
        // Check the host-owned settings after the last wait before handoff.
        if let Operation::Send(_, request) = &operation
            && let Some(access) = request.prefix_access()
        {
            access.check_guest(&self.policy)?;
        }
        stream
            .reply(&Call::Control {
                channel: self.launch.id,
                operation,
            })
            .await?;
        Ok(stream)
    }

    pub(super) async fn request(&self, operation: Operation) -> io::Result<()> {
        self.open(operation).await?.read_reply().await
    }
}

struct LiveChannel {
    channel: CommandChannel,
    tails: Mutex<HashMap<PartyId, PathBuf>>,
    close: CancellationToken,
    removed: watch::Sender<Option<Result<(), String>>>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Event {
    Record(ReceivedRecord),
    End(PartyId),
    Waiting(PartyId, bool, bool),
}

struct Registration(Uuid);

impl Drop for Registration {
    fn drop(&mut self) {
        lock(&CHANNELS).remove(&self.0);
    }
}

pub(crate) async fn serve(spawner: &Spawner, mut stream: WslStream) -> io::Result<()> {
    match stream.read_reply::<Call>().await? {
        Call::Open {
            session,
            name,
            launch,
        } => {
            // The transport drops its operation on disconnect. Keep the folder's owner alive
            // through cleanup even if the disconnect races a blocking open.
            let spawner = spawner.clone();
            let close = CancellationToken::new();
            let _guard = close.clone().drop_guard();
            tokio::spawn(async move { open(&spawner, stream, session, name, launch, close).await })
                .await?
        }
        Call::Control { channel, operation } => {
            let entry = lock(&CHANNELS).get(&channel).and_then(Weak::upgrade);
            let Some(entry) = entry else {
                match operation {
                    Operation::Close(opened) => {
                        let data = wsl::guest_folders(spawner)?.data.clone();
                        tokio::task::spawn_blocking(move || opened.remove_abandoned(&data))
                            .await
                            .map_err(io::Error::other)??;
                        return stream.reply(&()).await;
                    }
                    Operation::Bind(_) => return stream.reply(&false).await,
                    _ => {}
                }
                return Err(io::ErrorKind::NotConnected.into());
            };
            match operation {
                Operation::Advance(key, revision) => entry.channel.advance_prefix(key, revision)?,
                Operation::Retire(key) => entry.channel.retire_prefix(key).await?,
                Operation::Prepare(key) => {
                    entry.channel.prepare(guest_child_process(key)?, key, None);
                    return stream.reply(&()).await;
                }
                Operation::Bind(key) => {
                    entry.channel.bind(guest_child_process(key)?);
                    return stream.reply(&true).await;
                }
                Operation::Send(party, request) => {
                    entry.channel.send_request(party, &request).await?
                }
                Operation::LimitMemory(party, bytes) => {
                    let wrapper = entry
                        .channel
                        .party_process(party)
                        .ok_or(io::ErrorKind::NotFound)?;
                    drop(entry);
                    let cap = limit_tool_memory(wrapper, bytes).await?;
                    stream.reply(&cap.group).await?;
                    return stream.reply(&cap.stopped.await?).await;
                }
                Operation::Hold(party) => {
                    let Some(pins) = entry.channel.read_command_parties(party) else {
                        return stream.reply(&false).await;
                    };
                    stream.reply(&true).await?;
                    let wait = stream.read_reply::<Duration>().await?;
                    let parties = entry.channel.stop_command_parties(pins, wait).await?;
                    stream.reply(&()).await?;
                    parties.wait_for_end().await?;
                }
                Operation::Tail(party) => {
                    let path = lock(&entry.tails)
                        .remove(&party)
                        .ok_or(io::ErrorKind::NotFound)?;
                    return tail(&path, stream).await;
                }
                Operation::Forget(party) => {
                    lock(&entry.tails).remove(&party);
                    entry.channel.forget_party(party).await;
                }
                Operation::Close(_) => {
                    let mut removed = entry.removed.subscribe();
                    entry.close.cancel();
                    let result = removed
                        .wait_for(Option::is_some)
                        .await
                        .map_err(io::Error::other)?;
                    result.clone().expect("removed").map_err(io::Error::other)?;
                }
            }
            stream.reply(&()).await
        }
    }
}

fn channel_folder(data: &Path, session: SessionId, name: Uuid) -> PathBuf {
    command_channel_root(data)
        .join(session.to_string())
        .join(name.to_string())
}

impl OpenedFolder {
    fn remove_abandoned(&self, data: &Path) -> io::Result<()> {
        let folder = channel_folder(data, self.session, self.name);
        let held = match HeldFolder::open_stored(data, &folder) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if self.identity.is_ambiguous() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        held.require_identity(&folder, self.identity)?;
        held.remove_tree(&folder, None)
    }
}

async fn open(
    spawner: &Spawner,
    mut stream: WslStream,
    session: SessionId,
    name: Uuid,
    launch: GuestLaunch,
    close: CancellationToken,
) -> io::Result<()> {
    let data = &wsl::guest_folders(spawner)?.data;
    let programs = sidekicks_store::data_folder::program_link_folder(data);
    let folder = channel_folder(data, session, name);
    let executor = launch.executor();
    let (channel, wrapper, askpass, identity) = tokio::task::spawn_blocking(move || {
        let reader = ProcessTableReader::for_this_program().map_err(io::Error::other)?;
        let wrapper = command_wrapper_program_path(&programs);
        let askpass = command_askpass_program_path(&programs);
        let channel = match &launch {
            GuestLaunch::Executor(_) => {
                CommandChannel::open(folder, Arc::new(reader), &wrapper, &askpass)?
            }
            GuestLaunch::Prefix(id) => {
                CommandChannel::open_prefix(folder, Arc::new(reader), &wrapper, &askpass, id)?
            }
        };
        let identity = DirectoryIdentity::read(channel.folder()).and_then(|identity| {
            channel.held.require_identity(channel.folder(), identity)?;
            Ok(identity)
        });
        Ok::<_, io::Error>((channel, wrapper, askpass, identity))
    })
    .await??;
    let id = mint_uuid_v7();
    let entry = Arc::new(LiveChannel {
        channel,
        tails: Mutex::default(),
        close,
        removed: watch::Sender::new(None),
    });
    let _registration = Registration(id);
    let result = async {
        let launch = Launch {
            id,
            opened: OpenedFolder {
                session,
                name,
                identity: identity?,
            },
            folder: entry.channel.folder.clone(),
            key: public_key_hex(&entry.channel.keys.1),
            wrapper,
            prefix: entry
                .channel
                .prefix
                .as_ref()
                .map(|entry| entry.program.clone()),
            askpass,
        };
        let mut watch = entry.channel.watch().await?;
        if let Some(key) = executor {
            entry.channel.bind(guest_child_process(key)?);
        }
        lock(&CHANNELS).insert(id, Arc::downgrade(&entry));
        stream.reply(&launch).await?;
        tokio::select! {
            () = entry.close.cancelled() => Ok(()),
            result = follow(spawner,&entry,&mut watch,stream) => result,
        }
    }
    .await;
    let removed = entry.channel.close().await;
    entry.removed.send_replace(Some(
        removed.as_ref().map(|()| ()).map_err(ToString::to_string),
    ));
    result.and(removed)
}

async fn follow(
    spawner: &Spawner,
    channel: &LiveChannel,
    watch: &mut FolderArrivalWatch,
    stream: WslStream,
) -> io::Result<()> {
    let (mut reader, mut writer) = stream.split();
    let mut exits: JoinSet<io::Result<(PartyId, u64)>> = JoinSet::new();
    let mut generations = HashMap::<PartyId, u64>::new();
    let mut next = 0u64;
    let mut checks = HashMap::<PartyId, (WaitingChecks, String)>::new();
    // A blocked stream coalesces changes to the latest state of each live terminal.
    let (pending, mut changed) = watch::channel(HashMap::<PartyId, (u64, WaitingState)>::new());
    let waits = Arc::new(SystemInputWaitReader {
        spawner: spawner.clone(),
    });
    loop {
        let (arrivals, ended) = tokio::select! {
            read = reader.read_u8() => return match read {
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
                _ => read.map(|_| ()),
            },
            change = changed.changed() => {
                change.map_err(io::Error::other)?;
                let mut readings = HashMap::new();
                pending.send_if_modified(|queue| {std::mem::swap(&mut readings,queue);false});
                for (party,(generation,state)) in readings {
                    if generations.get(&party) == Some(&generation) {
                        writer.reply(&Event::Waiting(party,state.is_waiting,state.is_echo_off)).await?;
                    }
                }
                continue;
            }
            Some(exit) = exits.join_next(), if !exits.is_empty() => (watch.arrivals_now().await?,Some(exit??)),
            arrivals = watch.next_arrivals() => (arrivals?,None),
        };
        for received in channel.channel.take_records(arrivals).await {
            let party = received.party;
            match &received.record {
                PartyRecord::Prefix { .. }
                | PartyRecord::Starting { .. }
                | PartyRecord::Asking {} => {
                    let Some(process) = channel.channel.party_process(party) else {
                        continue;
                    };
                    next += 1;
                    let generation = next;
                    generations.insert(party, generation);
                    checks.remove(&party);
                    exits.spawn(async move {
                        process.wait_for_end().await.map(|()| (party, generation))
                    });
                    if let PartyRecord::Starting {
                        stdout_path: Some(path),
                        ..
                    } = &received.record
                    {
                        lock(&channel.tails).insert(party, path.clone());
                    }
                }
                PartyRecord::Terminal {
                    device,
                    master,
                    output_tail,
                } => {
                    let Some(&generation) = generations.get(&party) else {
                        continue;
                    };
                    let (check, last) = checks.entry(party).or_insert_with(|| {
                        let pending = pending.clone();
                        (
                            WaitingChecks::start(waits.clone(), move |state| {
                                pending.send_modify(|queue| {
                                    queue.insert(party, (generation, state));
                                });
                            }),
                            String::new(),
                        )
                    });
                    if last != output_tail {
                        check.output_printed();
                        last.clone_from(output_tail);
                    }
                    check.terminal_read(
                        InputTerminal {
                            device: *device,
                            master: *master,
                        },
                        output_tail.clone(),
                    );
                    continue;
                }
                _ => {}
            }
            writer.reply(&Event::Record(received)).await?;
        }
        // The final records may have replaced the watch for this admission.
        if let Some((party, generation)) = ended
            && generations.get(&party) == Some(&generation)
        {
            generations.remove(&party);
            checks.remove(&party);
            writer.reply(&Event::End(party)).await?;
        }
    }
}

// The file comes only from the verified wrapper's starting record. The daemon starts the read
// when the command pairs and ends it after the exit record so the last bytes are drained.
async fn tail(path: &Path, mut stream: WslStream) -> io::Result<()> {
    let mut file = FileAppendWatch::watch(path).await?;
    stream.reply(&()).await?;
    stream.read_reply::<()>().await?;
    loop {
        tokio::select! {
            ending = stream.read_u8() => {
                ending?;
                break;
            }
            appended = file.next_appended() => stream.write_all(&appended?).await?,
        }
    }
    loop {
        match file.drain().await {
            Ok(bytes) if bytes.is_empty() => return Ok(()),
            Ok(bytes) => stream.write_all(&bytes).await?,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}
