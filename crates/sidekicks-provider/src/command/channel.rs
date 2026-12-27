//! The sealed channel between the daemon and the parties a conversation's commands start, the
//! command wrapper and the askpass: one folder per channel, the parties' records renamed into
//! it and the daemon's requests into its `requests` folder, each record sealed on its own with HPKE
//! in its authenticated mode and carrying a sequence number that only rises. A party is admitted
//! once, at its first record, by the public key its own arguments hold and its place under the
//! provider's process; the daemon's public key reaches it through its environment.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hpke::aead::ChaCha20Poly1305;
use hpke::kdf::HkdfSha256;
use hpke::kem::X25519HkdfSha256;
use hpke::{Deserializable, Kem as _, OpModeR, OpModeS, Serializable};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::caller_process::contract::CallerProcessReader;
use sidekicks_platforms::{
    EntryIdentity, FolderArrivalWatch, HeldFolder, PinnedProcess, ProcessClaim, TerminalDevice,
    TerminalMasterReading, command_party_monitor, create_missing_private_folders,
    open_file_identity, read_verified_helper_arguments,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::mutex_lock::lock;
use zeroize::Zeroizing;

use self::files::{parse_record_name, read_record, write_record};

mod admission;
pub mod endpoint;
mod files;
pub mod follower;
pub(crate) mod guest;
pub(super) mod memory;
pub(crate) mod party;
pub mod prefix;
pub mod records;
pub mod stop;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub(crate) use files::record_name;
pub(crate) use sidekicks_contracts::command::CommandPartyId as PartyId;

/// How long a command helper waits for acknowledgment before giving up on the channel.
pub(crate) const ACKNOWLEDGMENT_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(4)
} else {
    Duration::from_secs(10)
};

/// The variable naming a conversation's channel folder to the parties its commands start.
const COMMAND_CHANNEL_VARIABLE: &str = "SIDEKICKS_COMMAND_CHANNEL";

/// The variable holding the daemon's public key for a conversation's channel, in hexadecimal.
const COMMAND_CHANNEL_KEY_VARIABLE: &str = "SIDEKICKS_COMMAND_CHANNEL_KEY";

/// The account identifier used to inspect a Windows command party.
const COMMAND_CHANNEL_MONITOR_VARIABLE: &str = "SIDEKICKS_COMMAND_CHANNEL_MONITOR";

/// The variable naming the descriptor a restarted party reads its private key from, which the
/// party removes before it starts anything.
pub(crate) const PARTY_SECRET_VARIABLE: &str = "SIDEKICKS_COMMAND_PARTY_SECRET";

/// What opens a restarted party's first argument, followed by its public key in hexadecimal.
const PARTY_KEY_ARGUMENT_PREFIX: &str = "party-key=";

/// The folder inside a channel's folder that only the daemon writes.
pub const REQUESTS_FOLDER: &str = "requests";

/// The context string every seal and open binds, ahead of the record's own context.
const SEALING_INFO: &[u8] = b"sidekicks command channel";

/// The bytes the encapsulated key takes at the head of a sealed record.
const ENCAPSULATED_KEY_BYTES: usize = 32;

type ChannelKem = X25519HkdfSha256;
type ChannelPrivateKey = <ChannelKem as hpke::Kem>::PrivateKey;
type ChannelPublicKey = <ChannelKem as hpke::Kem>::PublicKey;

/// A record a party writes to the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum PartyRecord {
    /// A protected entry seeks a verdict before revealing any command.
    Prefix {
        /// Only a known agent command can use a verified native sandbox.
        agent_line: Option<[u8; 32]>,
        /// Whether a server handshake can wait for the initialization reply.
        negotiation: prefix::Negotiation,
        /// Optional bounded provider input facts, never a copy of stdin.
        proof: Option<prefix::HookInput>,
    },
    /// The wrapper is about to start `command`, whose standard output is the file at
    /// `stdout_path` where it is one; `process` is the provider's process handle where it named
    /// one.
    Starting {
        /// The command line the provider gave the wrapper.
        command: String,
        /// The file the command's standard output writes to, where it is a file.
        stdout_path: Option<PathBuf>,
        /// The provider's handle on the command's process, where it gave one.
        process: Option<String>,
    },
    /// The wrapper is starting its command: covered where the daemon answered `Go`, uncovered
    /// where its wait for `Go` ran out or its requests could not be read.
    Began {
        /// Whether the daemon answered `Go` before the command started.
        is_covered: bool,
    },
    /// What the command's terminal shows, read by the wrapper on its master, and the last of the
    /// output it printed.
    Terminal {
        /// The device of the terminal's program side.
        device: TerminalDevice,
        /// What its master showed.
        master: TerminalMasterReading,
        /// The output's last bytes, read lossily, whose last line the waiting check reads.
        output_tail: String,
    },
    /// An observation of the wrapper's console input and echo.
    InputWait {
        /// Whether a console reader is blocked on input.
        is_waiting: bool,
        /// Whether input should be masked.
        should_mask_input: bool,
    },
    /// The command exited with `exit_code`, or ended by signal number `signal`.
    Exited {
        /// Its exit code, absent for a signal's end.
        exit_code: Option<i32>,
        /// The signal that ended it.
        signal: Option<i32>,
    },
    /// The wrapper ended its command at the daemon's stop: its terminal session or its process
    /// group once it runs, or itself before the command began.
    Stopped {},
    /// An askpass's prompt is open; its words are the askpass's own argument, which the daemon
    /// reads at its admission.
    Asking {},
    /// Something the party could not do that leaves its command running as it is, in its own
    /// words, for the daemon's log.
    Warning {
        /// What it could not do.
        message: String,
    },
}

/// A request the daemon writes to one party.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DaemonRequest {
    /// A verdict for this party on this provider launch.
    Prefix {
        /// The original provider launch that can issue this decision.
        permit: prefix::Permit,
        /// Deny, run an identified provider action, or use the supplied sandbox.
        verdict: Box<prefix::Verdict>,
    },
    /// The daemon heard the wrapper's start or the askpass's prompt. The helper can now
    /// wait without a deadline for the capture or the person's answer.
    Acknowledged {},
    /// The wrapper may start its command.
    Go {
        /// The native exemption this release completes, only on a protected channel.
        #[serde(skip_serializing_if = "Option::is_none")]
        permit: Option<prefix::Permit>,
        /// A memory job the wrapper must attach to the new process before it runs.
        memory_group: Option<String>,
        /// The agent paired to this line, absent on an ambiguous or relayed start.
        owner: Option<sidekicks_workspace::git::process::attribution::CommandOwner>,
    },
    /// The askpass's answer.
    Answer {
        /// The text the person typed; empty for the end of input.
        text: String,
    },
    /// The wrapper ends its command's whole terminal session.
    Stop {},
}

impl DaemonRequest {
    fn prefix_access(&self) -> Option<prefix::Access> {
        match self {
            Self::Prefix { permit, verdict } => Some(prefix::Access::for_verdict(*permit, verdict)),
            Self::Go {
                permit: Some(permit),
                ..
            } => Some(prefix::Access::for_verdict(
                *permit,
                &prefix::Verdict::Native,
            )),
            _ => None,
        }
    }
}

/// Which way a record goes, bound into its seal so a record never opens as the other way's.
#[derive(Clone, Copy)]
enum Direction {
    ToDaemon = 1,
    ToParty = 2,
}

/// A party the daemon admitted: the key its arguments hold and the last sequence number opened.
struct AdmittedParty {
    is_server: bool,
    prefix: Option<prefix::Provenance>,
    inspected: InspectedParty,
    claim: ProcessClaim,
    last_sequence: u64,
    next_request: u64,
    /// Whether the party is a wrapper that speaks for its command, as its `starting` record shows.
    is_wrapper: bool,
    /// Whether the party sits under another admitted party, so it speaks for no command: only its
    /// `starting`, which is answered `go` alone, and an askpass's `asking` are taken from it.
    is_nested: bool,
    /// Whether the party opened an askpass's prompt, which only an answer ends.
    is_asking: bool,
    /// The nearest admitted wrapper above it that speaks for its command.
    wrapper: Option<PartyId>,
    /// The nearest admitted party above it, whose stop waits for its end.
    parent: Option<PartyId>,
    /// The party's process, pinned at its admission, whose end releases what the daemon holds of
    /// it.
    process: PinnedProcess,
}

/// A record the daemon opened: its party, whether that party is nested, the wrapper an askpass sits
/// under, the record, and the party's first own argument, an askpass's prompt.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReceivedRecord {
    /// Bound by the owner after inspecting the pinned party, never the party itself.
    prefix: Option<prefix::Provenance>,
    /// The party that wrote it.
    pub(crate) party: PartyId,
    /// Whether the party sits under another admitted party, so it speaks for no command.
    pub(crate) is_nested: bool,
    /// The nearest admitted wrapper above the party, for an askpass.
    pub(crate) wrapper: Option<PartyId>,
    /// The record.
    pub(crate) record: PartyRecord,
    /// The first argument the party was started with past its name, as git and ssh put an
    /// askpass's prompt there.
    pub(crate) first_argument: Option<String>,
}

/// A conversation's channel as the daemon holds it: its folder, its key pair, the provider process
/// every party must sit under once one is bound, and the parties admitted so far.
pub struct CommandChannel {
    folder: PathBuf,
    held: Arc<HeldFolder>,
    keys: (ChannelPrivateKey, ChannelPublicKey),
    monitor: Option<OsString>,
    wrapper_program: PartyProgram,
    askpass_program: PartyProgram,
    /// The provider's process, bound once its spawn returns; `None` before, when no party is
    /// admitted.
    provider: tokio::sync::watch::Sender<prefix::Providers>,
    prefix: Option<prefix::Entry>,
    reader: Arc<dyn CallerProcessReader>,
    parties: Mutex<Parties>,
}

#[derive(Default)]
struct Parties {
    by_key: HashMap<Vec<u8>, PartyId>,
    // OS ids are local to this channel. Only ancestry and duplicate checks use them.
    by_process: HashMap<u32, PartyId>,
    by_id: HashMap<PartyId, AdmittedParty>,
}

#[derive(Default)]
struct PartyAncestry {
    wrapper: Option<PartyId>,
    parent: Option<PartyId>,
    is_nested: bool,
}

#[derive(Clone)]
struct PartyProgram {
    image: EntryIdentity,
    name: OsString,
}

struct InspectedParty {
    public_key: ChannelPublicKey,
    can_wrap_command: bool,
    can_ask: bool,
    /// The first of the party's own arguments, which is an askpass's prompt.
    first_argument: Option<String>,
}

/// Removes every conversation's channel folder a previous run left in `data_folder`, at the
/// daemon's start, before any opens. Fails with the system's error when one cannot be removed.
pub async fn remove_channel_folders(data_folder: &Path) -> io::Result<()> {
    let mut entries = match tokio::fs::read_dir(command_channel_root(data_folder)).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_type().await?.is_dir() {
            tokio::fs::remove_dir_all(entry.path()).await?;
        }
    }
    Ok(())
}

/// The folder every conversation's command channel opens under, in the daemon's data folder.
pub fn command_channel_root(data_folder: &Path) -> PathBuf {
    data_folder.join("command-channels")
}

/// A new identity for one admission, retained until the party leaves its channel.
pub(crate) fn mint_party_id() -> PartyId {
    PartyId::try_from(mint_uuid_v7()).expect("a minted UUID is a command party id")
}

impl CommandChannel {
    /// Creates a new private channel in `folder` with its `requests` folder for the parties
    /// read through `reader`; a new key pair each time. It admits no party until [`Self::bind`]
    /// names the provider's process, so it opens before the provider starts and its
    /// [`Self::environment`] goes into the provider's. Blocks; fails with the system's error when
    /// the channel already exists or a folder cannot be made.
    pub fn open(
        folder: PathBuf,
        reader: Arc<dyn CallerProcessReader>,
        wrapper_program: &Path,
        askpass_program: &Path,
    ) -> io::Result<Self> {
        Self::open_with_parent(folder, reader, wrapper_program, askpass_program)
            .map(|(channel, _parent)| channel)
    }

    /// Create the channel as in [`Self::open`], retaining the directory in which
    /// it was created for a session that removes its empty parent at close.
    /// Fails if either directory cannot be created or its identity changes.
    pub fn open_with_parent(
        folder: PathBuf,
        reader: Arc<dyn CallerProcessReader>,
        wrapper_program: &Path,
        askpass_program: &Path,
    ) -> io::Result<(Self, HeldFolder)> {
        Self::create(folder, reader, wrapper_program, askpass_program, None)
    }

    fn create(
        folder: PathBuf,
        reader: Arc<dyn CallerProcessReader>,
        wrapper: &Path,
        askpass_program: &Path,
        prefix: Option<&str>,
    ) -> io::Result<(Self, HeldFolder)> {
        let wrapper_program = PartyProgram::open(wrapper)?;
        let askpass_program = PartyProgram::open(askpass_program)?;
        let monitor = command_party_monitor()?;
        // Never publish a second set of keys in a folder another watch may still own.
        let parent = folder.parent().ok_or(ErrorKind::InvalidInput)?;
        let name = folder.file_name().ok_or(ErrorKind::InvalidInput)?;
        let create = || -> io::Result<_> {
            create_missing_private_folders(parent)?;
            let owner = HeldFolder::open_stored(parent, parent)?;
            let held = owner.create_held_private_child(parent, name)?;
            Ok((held, owner))
        };
        let (held, owner) = match create() {
            // The preceding watch may have just removed its empty session parent.
            Err(error) if error.kind() == ErrorKind::NotFound => create()?,
            result => result?,
        };
        let requests = held
            .create_held_private_child(&folder, OsStr::new(REQUESTS_FOLDER))
            .inspect_err(|_| {
                if let Err(cleanup) = held.remove_empty(&folder) {
                    tracing::warn!(
                        error = &cleanup as &(dyn std::error::Error + 'static),
                        "could not remove an unopened command channel"
                    );
                }
            })?;
        let keys = ChannelKem::gen_keypair();
        let prefix = prefix.and_then(|id| prefix::install(requests, &folder, wrapper, id, &keys.1));
        let channel = Self {
            folder,
            held: Arc::new(held),
            keys,
            prefix,
            monitor,
            wrapper_program,
            askpass_program,
            provider: tokio::sync::watch::Sender::new(prefix::Providers::default()),
            reader,
            parties: Mutex::default(),
        };
        Ok((channel, owner))
    }

    /// Binds the channel to the provider's process once its spawn returned, so the parties under
    /// it are admitted; a later process of the same conversation binds in its place.
    pub fn bind(&self, provider: PinnedProcess) {
        self.provider.send_modify(|pins| pins.bind(provider));
    }

    /// The provider's process the channel is bound to; `None` before the first bind.
    #[cfg(any(test, feature = "test-support"))]
    pub fn bound_process_id(&self) -> Option<u32> {
        self.provider.borrow().current().map(PinnedProcess::id)
    }

    /// The channel's folder, which a provider's command sandbox lets commands write in.
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The folder inside the channel's folder that only the daemon writes, which a provider's
    /// command sandbox keeps commands from writing in.
    pub fn requests_folder(&self) -> PathBuf {
        self.folder.join(REQUESTS_FOLDER)
    }

    /// The variables a provider's commands carry so their parties reach this channel.
    pub fn environment(&self) -> Vec<(&'static str, OsString)> {
        let mut environment = vec![
            (
                COMMAND_CHANNEL_VARIABLE,
                self.folder.clone().into_os_string(),
            ),
            (
                COMMAND_CHANNEL_KEY_VARIABLE,
                public_key_hex(&self.keys.1).into(),
            ),
        ];
        if let Some(monitor) = &self.monitor {
            environment.push((COMMAND_CHANNEL_MONITOR_VARIABLE, monitor.clone()));
        }
        environment
    }

    /// A watch on the channel's records, made before the provider starts so no record lands
    /// before it, since the records already in the folder are no arrivals. Fails with the system's
    /// error when the folder cannot be watched.
    pub async fn watch(&self) -> io::Result<FolderArrivalWatch> {
        FolderArrivalWatch::watch(&self.folder).await
    }

    /// The records that arrived since the last call in name order, waiting on `watch` until one
    /// does. Fails only with the watch's error.
    #[cfg(test)]
    pub(crate) async fn next_records(
        &self,
        watch: &mut FolderArrivalWatch,
    ) -> io::Result<Vec<ReceivedRecord>> {
        loop {
            let received = self.take_records(watch.next_arrivals().await?).await;
            if !received.is_empty() {
                return Ok(received);
            }
        }
    }

    /// The records in `arrivals`, in their order; each file is removed once read, and a record
    /// that does not open, from a party outside the provider's process or out of order, is
    /// dropped, as is one whose read or whose party's admission read fails, which is logged.
    pub(crate) async fn take_records(&self, arrivals: Vec<PathBuf>) -> Vec<ReceivedRecord> {
        let mut received = Vec::new();
        for path in arrivals {
            let Some((party, sequence)) = parse_record_name(&path) else {
                continue;
            };
            if path.parent() != Some(self.folder.as_path()) {
                continue;
            }
            let record = path.clone();
            let read =
                read_within_ceiling(&self.folder, move |folder| read_record(folder, &record)).await;
            if let Err(error) = tokio::fs::remove_file(&path).await
                && error.kind() != ErrorKind::NotFound
            {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a command channel's record could not be removed"
                );
            }
            let sealed = match read {
                Ok(Some(sealed)) => sealed,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a command channel's record could not be read"
                    );
                    continue;
                }
            };
            match self.open_record(&party, sequence, &sealed).await {
                Ok(Some(record)) => received.push(record),
                Ok(None) => {}
                Err(error) => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a command channel's party could not be read for its admission"
                ),
            }
        }
        received
    }

    /// Writes `request` to `party`, sealed to its key. Fails with `NotFound` for a party not
    /// admitted, and with the write's error. For protected programs only the delivery
    /// also holds the original launch through the provider's lifetime.
    pub(crate) async fn send_request(
        &self,
        party: PartyId,
        request: &DaemonRequest,
    ) -> io::Result<()> {
        let plaintext = Zeroizing::new(serde_json::to_vec(request).map_err(io::Error::other)?);
        let access = request.prefix_access();
        let starts_server = access.is_some_and(prefix::Access::starts_server);
        let (public_key, sequence, authority) = {
            let mut parties = lock(&self.parties);
            let admitted = parties.by_id.get_mut(&party).ok_or_else(|| {
                io::Error::new(ErrorKind::NotFound, "no such party on the command channel")
            })?;
            admitted.is_server |= starts_server;
            let authority = prefix::Publication::for_request(self, admitted, request, access)?;
            admitted.next_request += 1;
            (
                admitted.inspected.public_key.clone(),
                admitted.next_request,
                authority,
            )
        };
        let server = if starts_server {
            Some(
                authority
                    .as_ref()
                    .ok_or(ErrorKind::NotConnected)?
                    .server()?,
            )
        } else {
            None
        };
        let context = record_context(Direction::ToParty, &public_key, sequence);
        let sealed = seal(&self.keys, &public_key, &context, &plaintext)?;
        let folder = self.folder.join(REQUESTS_FOLDER);
        tokio::task::spawn_blocking(move || {
            let name = record_name(&public_key, sequence);
            match authority {
                Some(authority) => authority.publish(&folder, &name, &sealed),
                None => write_record(&folder, &name, &sealed),
            }
        })
        .await
        .map_err(io::Error::other)??;
        if let Some(server) = server {
            server.serve().await?;
        }
        Ok(())
    }

    // Writes `request` to `party`, a party let go meanwhile skipped. Fails with the write's error.
    async fn send_unless_let_go(&self, party: PartyId, request: &DaemonRequest) -> io::Result<()> {
        match self.send_request(party, request).await {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            sent => sent,
        }
    }

    /// Forgets `party`, which has ended, so its key and numbers are not held and the requests it
    /// did not read are removed; a later record from its id is admitted afresh. A request that
    /// cannot be removed is logged.
    pub(crate) async fn forget_party(&self, party: PartyId) {
        let key = {
            let mut parties = lock(&self.parties);
            let Some(admitted) = parties.by_id.remove(&party) else {
                return;
            };
            parties.by_process.remove(&admitted.process.id());
            let key = admitted.inspected.public_key;
            parties.by_key.remove(&key.to_bytes()[..]);
            key
        };
        let requests = self.folder.join(REQUESTS_FOLDER);
        let removed =
            tokio::task::spawn_blocking(move || remove_party_requests(&requests, &key)).await;
        if let Err(error) = removed
            .map_err(io::Error::other)
            .and_then(|removed| removed)
        {
            tracing::warn!(
                %party,
                error = &error as &(dyn std::error::Error + 'static),
                "a command party's unread requests could not be removed"
            );
        }
    }

    /// The process of the admitted `party`, pinned at its admission; `None` for a party not
    /// admitted.
    pub(crate) fn party_process(&self, party: PartyId) -> Option<PinnedProcess> {
        lock(&self.parties)
            .by_id
            .get(&party)
            .map(|admitted| admitted.process.clone())
    }

    /// Removes the channel folder after the conversation ended and the folder watch has stopped.
    /// Fails with the system's error when the folder cannot be removed.
    pub async fn close(&self) -> io::Result<()> {
        self.provider.send_replace(prefix::Providers::default());
        let held = Arc::clone(&self.held);
        let folder = self.folder.clone();
        tokio::task::spawn_blocking(move || held.remove_tree(&folder, None))
            .await
            .map_err(io::Error::other)?
    }

    // Authenticate before doing any process lookup. Only a party's first record carries a
    // claim. Its later records can still be read once the process has exited.
    async fn open_record(
        &self,
        key: &ChannelPublicKey,
        sequence: u64,
        sealed: &[u8],
    ) -> io::Result<Option<ReceivedRecord>> {
        let context = record_context(Direction::ToDaemon, key, sequence);
        let Some(plaintext) = open(&self.keys.0, key, &context, sealed) else {
            return Ok(None);
        };
        let address = key.to_bytes();
        if sequence == 1 {
            if lock(&self.parties).by_key.contains_key(&address[..]) {
                return Ok(None);
            }
            let Ok((claim, record)) =
                serde_json::from_slice::<(ProcessClaim, PartyRecord)>(&plaintext)
            else {
                return Ok(None);
            };
            if !matches!(
                record,
                PartyRecord::Prefix { .. } | PartyRecord::Starting { .. } | PartyRecord::Asking {}
            ) {
                return Ok(None);
            }
            let Some(mut admitted) = self.admit(claim, key, &record).await? else {
                return Ok(None);
            };
            let party = mint_party_id();
            let Some(first) = admitted.receive_record(party, sequence, record) else {
                return Ok(None);
            };
            let mut parties = lock(&self.parties);
            if parties.by_process.contains_key(&admitted.process.id())
                || parties.by_key.contains_key(&address[..])
            {
                return Ok(None);
            }
            parties.by_process.insert(admitted.process.id(), party);
            parties.by_key.insert(address.to_vec(), party);
            parties.by_id.insert(party, admitted);
            return Ok(Some(first));
        }
        let Ok(record) = serde_json::from_slice(&plaintext) else {
            return Ok(None);
        };
        let (claim, mut received) = {
            let mut parties = lock(&self.parties);
            let Some(&party) = parties.by_key.get(&address[..]) else {
                return Ok(None);
            };
            let admitted = parties
                .by_id
                .get_mut(&party)
                .expect("each key has an admitted party");
            let Some(received) = admitted.receive_record(party, sequence, record) else {
                return Ok(None);
            };
            (admitted.claim, received)
        };
        if let PartyRecord::Terminal { master, .. } = &mut received.record {
            let reading = *master;
            let Some(translated) =
                tokio::task::spawn_blocking(move || claim.translate_terminal(reading))
                    .await
                    .map_err(io::Error::other)??
            else {
                return Ok(None);
            };
            *master = translated;
        }
        Ok(Some(received))
    }
}

impl AdmittedParty {
    fn receive_record(
        &mut self,
        party: PartyId,
        sequence: u64,
        record: PartyRecord,
    ) -> Option<ReceivedRecord> {
        if sequence <= self.last_sequence {
            return None;
        }
        if matches!(record, PartyRecord::Prefix { .. }) && self.last_sequence != 0 {
            return None;
        }
        let is_asking = matches!(record, PartyRecord::Asking {});
        if (is_asking && !self.inspected.can_ask)
            || (!is_asking && !self.inspected.can_wrap_command)
        {
            return None;
        }
        self.last_sequence = sequence;
        if self.is_nested
            && !matches!(
                record,
                PartyRecord::Prefix { .. } | PartyRecord::Starting { .. } | PartyRecord::Asking {}
            )
        {
            tracing::debug!(%party, "a nested command party's record was dropped");
            return None;
        }
        // A nested wrapper speaks for no command, so an askpass under it reaches the one above.
        if !self.is_nested && matches!(record, PartyRecord::Starting { .. }) {
            self.is_wrapper = true;
        }
        if is_asking {
            self.is_asking = true;
        }
        Some(ReceivedRecord {
            prefix: self.prefix,
            party,
            is_nested: self.is_nested,
            wrapper: self.wrapper,
            record,
            first_argument: self.inspected.first_argument.clone(),
        })
    }
}

impl PartyProgram {
    fn open(path: &Path) -> io::Result<Self> {
        let name = path.file_stem().ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                "the command helper has no program name",
            )
        })?;
        let image = open_file_identity(&std::fs::File::open(path)?)?;
        Ok(Self {
            image,
            name: name.to_owned(),
        })
    }

    fn matches(&self, image: EntryIdentity, name: &OsStr) -> bool {
        self.image == image && self.name == name
    }
}

/// The context a record's seal binds as its setup's info, after [`SEALING_INFO`]: its direction,
/// its party and its sequence number.
fn record_context(direction: Direction, party: &ChannelPublicKey, sequence: u64) -> Vec<u8> {
    let mut context = SEALING_INFO.to_vec();
    context.push(direction as u8);
    context.extend_from_slice(&party.to_bytes());
    context.extend_from_slice(&sequence.to_be_bytes());
    context
}

/// Seals `plaintext` from the holder of `sender` to `recipient` under `context`: the encapsulated
/// key, then the ciphertext. Fails with the system's error when no random bytes can be read.
fn seal(
    sender: &(ChannelPrivateKey, ChannelPublicKey),
    recipient: &ChannelPublicKey,
    context: &[u8],
    plaintext: &[u8],
) -> io::Result<Vec<u8>> {
    let mode = OpModeS::Auth((sender.0.clone(), sender.1.clone()));
    let (encapsulated, ciphertext) = hpke::single_shot_seal::<
        ChaCha20Poly1305,
        HkdfSha256,
        ChannelKem,
    >(&mode, recipient, context, plaintext, &[])
    .map_err(io::Error::other)?;
    let mut sealed = encapsulated.to_bytes().to_vec();
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// Opens what `sender` sealed to the holder of `recipient` under `context`; `None` when it does not
/// open, as a forged, cut or misdirected record does not.
fn open(
    recipient: &ChannelPrivateKey,
    sender: &ChannelPublicKey,
    context: &[u8],
    sealed: &[u8],
) -> Option<Zeroizing<Vec<u8>>> {
    let (encapsulated, ciphertext) = sealed.split_at_checked(ENCAPSULATED_KEY_BYTES)?;
    let encapsulated = <ChannelKem as hpke::Kem>::EncappedKey::from_bytes(encapsulated).ok()?;
    hpke::single_shot_open::<ChaCha20Poly1305, HkdfSha256, ChannelKem>(
        &OpModeR::Auth(sender.clone()),
        recipient,
        &encapsulated,
        context,
        ciphertext,
        &[],
    )
    .ok()
    .map(Zeroizing::new)
}

fn public_key_hex(key: &ChannelPublicKey) -> String {
    base16ct::lower::encode_string(&key.to_bytes())
}

// The public key in hexadecimal a restarted party's key argument holds; `None` for any other
// argument.
fn party_key_of(argument: &str) -> Option<&str> {
    argument.strip_prefix(PARTY_KEY_ARGUMENT_PREFIX)
}

fn parse_public_key(hex: &str) -> Option<ChannelPublicKey> {
    let bytes = base16ct::mixed::decode_vec(hex).ok()?;
    ChannelPublicKey::from_bytes(&bytes).ok()
}

// The image is shared by its links. The verified program's invocation name selects its mode.
fn inspect_party(
    process: &PinnedProcess,
    programs: &[PartyProgram; 2],
) -> io::Result<Option<InspectedParty>> {
    let images = programs.each_ref().map(|program| program.image);
    let Some((image, name, [Some(key), first_argument])) =
        read_verified_helper_arguments(process, &images)?
    else {
        return Ok(None);
    };
    let [can_wrap_command, can_ask] = programs
        .each_ref()
        .map(|program| program.matches(image, &name));
    if !can_wrap_command && !can_ask {
        return Ok(None);
    }
    Ok(party_key_of(&key)
        .and_then(parse_public_key)
        .map(|public_key| InspectedParty {
            public_key,
            can_wrap_command,
            can_ask,
            first_argument,
        }))
}

fn is_same_running_process(left: &PinnedProcess, right: &PinnedProcess) -> io::Result<bool> {
    let Some(left) = left.record()? else {
        return Ok(false);
    };
    let Some(right) = right.record()? else {
        return Ok(false);
    };
    Ok(left.id() == right.id() && left.start() == right.start())
}

// Removes the requests in `requests` addressed to `party`. Blocks; fails with the listing's or a
// removal's error, a request already gone aside.
fn remove_party_requests(requests: &Path, party: &ChannelPublicKey) -> io::Result<()> {
    for entry in std::fs::read_dir(requests)? {
        let path = entry?.path();
        if parse_record_name(&path).is_some_and(|(addressed, _)| addressed == *party) {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
