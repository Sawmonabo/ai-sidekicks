//! What tests of the command channel and of its users share: the test program started as a
//! party, through an ignored test of its own that serves as one, and a party's records sealed and
//! written where the channel reads them.

use std::io::{BufReader, Lines};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
#[cfg(test)]
use std::sync::Arc;

use hpke::Kem as _;
#[cfg(test)]
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::{ProcessClaim, link_program};
#[cfg(test)]
use sidekicks_platforms::{harness_test_name, pin_process_for_inspection};

use super::endpoint::CommandEndpoint;
use super::{
    ChannelKem, ChannelPrivateKey, ChannelPublicKey, CommandChannel, DaemonRequest, Direction,
    PARTY_KEY_ARGUMENT_PREFIX, PartyId, PartyRecord, REQUESTS_FOLDER, open, parse_record_name,
    public_key_hex, record_context, record_name, seal, write_record,
};
use crate::command::askpass::command_askpass_program_path;
use crate::command::wrapper::command_wrapper_program_path;

/// The name of the ignored test a test program that starts parties holds, which runs
/// [`serve_as_party_process`].
pub const PARTY_PROCESS_TEST: &str = "a_party_process_waits_for_its_input_to_end";

/// An admitted wrapper without a memory group or an attributed tool call.
pub const GO: DaemonRequest = DaemonRequest::Go {
    permit: None,
    memory_group: None,
    owner: None,
};

/// The variable naming the key of a party the started party starts under itself.
const NESTED_KEY_VARIABLE: &str = "SIDEKICKS_TEST_NESTED_PARTY_KEY";

/// A party's private and public key.
pub type KeyPair = (ChannelPrivateKey, ChannelPublicKey);

/// A new party's keys.
pub fn new_party_keys() -> KeyPair {
    ChannelKem::gen_keypair()
}

/// Links this test binary as the wrapper and askpass in `folder` and returns their paths.
pub fn link_command_helpers(folder: &Path) -> (PathBuf, PathBuf) {
    std::fs::create_dir_all(folder).expect("the fixture's link folder is made");
    let program = std::env::current_exe().expect("the fixture program");
    let wrapper = command_wrapper_program_path(folder);
    let askpass = command_askpass_program_path(folder);
    link_program(&program, &wrapper).expect("the wrapper fixture is linked");
    link_program(&program, &askpass).expect("the askpass fixture is linked");
    (wrapper, askpass)
}

/// The harness name of this crate's own party test, which its channel tests start.
#[cfg(test)]
pub(crate) fn own_party_test() -> String {
    harness_test_name(module_path!(), PARTY_PROCESS_TEST)
}

/// This test binary started as a party holding `keys`, its own party under it holding `nested`
/// where given, through `party_test`, the harness name of its ignored test that runs
/// [`serve_as_party_process`].
pub fn party_command(keys: &KeyPair, nested: Option<&KeyPair>, party_test: &str) -> Command {
    let program = std::env::current_exe().expect("the test program");
    named_party_command(&program, keys, nested, party_test)
}

/// Starts a test party through `program`, which may be a link to this test binary, running its
/// test `party_test`.
pub(crate) fn named_party_command(
    program: &Path,
    keys: &KeyPair,
    nested: Option<&KeyPair>,
    party_test: &str,
) -> Command {
    let mut command = Command::new(program);
    command
        .arg(format!(
            "{PARTY_KEY_ARGUMENT_PREFIX}{}",
            public_key_hex(&keys.1)
        ))
        .args(["--exact", party_test, "--ignored", "--nocapture", "--quiet"])
        .env_remove(NESTED_KEY_VARIABLE)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if let Some(nested) = nested {
        command.env(NESTED_KEY_VARIABLE, public_key_hex(&nested.1));
    }
    command
}

/// The process ids of the next `count` parties that print `ready`.
pub fn ready_parties(lines: &mut Lines<BufReader<ChildStdout>>, count: usize) -> Vec<u32> {
    let mut ready = Vec::new();
    while ready.len() < count {
        let line = lines.next().expect("the party prints").expect("a line");
        if let Some(id) = line.strip_prefix("ready ") {
            ready.push(id.parse().expect("a party id"));
        }
    }
    ready
}

/// Ends a party the test started, which ends any party under it.
pub fn end_party(mut party: Child) {
    drop(party.stdin.take());
    party.wait().expect("the party ends once its input does");
}

/// `record` sealed by `keys` to `channel` as `party`'s record numbered `sequence`.
pub(crate) fn sealed(
    channel: &CommandChannel,
    keys: &KeyPair,
    party: u32,
    sequence: u64,
    record: &PartyRecord,
) -> Vec<u8> {
    let context = record_context(Direction::ToDaemon, &keys.1, sequence);
    let plaintext = if sequence == 1 {
        let claim = ProcessClaim::local(party).expect("the process namespace is readable");
        serde_json::to_vec(&(claim, record))
    } else {
        serde_json::to_vec(record)
    }
    .expect("a record writes");
    seal(keys, &channel.keys.1, &context, &plaintext).expect("it seals")
}

/// A channel in its own folder under `folder`, bound to `provider` where one is given.
#[cfg(test)]
pub(crate) fn open_channel_bound_to(folder: &Path, provider: Option<u32>) -> CommandChannel {
    let name = provider.map_or_else(|| "unbound".to_owned(), |provider| provider.to_string());
    let program = std::env::current_exe().expect("the fixture's program");
    let channel = CommandChannel::open(
        folder.join(name),
        Arc::new(ProcessTableReader::for_this_program().expect("a reader")) as _,
        &program,
        &program,
    )
    .expect("the channel opens");
    if let Some(provider) = provider {
        channel.bind(
            pin_process_for_inspection(provider)
                .expect("the fixture program can be inspected")
                .expect("the fixture program is live"),
        );
    }
    channel
}

/// A channel in its own folder under `folder`, bound to `provider`.
#[cfg(test)]
pub(crate) fn open_channel(folder: &Path, provider: u32) -> CommandChannel {
    open_channel_bound_to(folder, Some(provider))
}

/// The admission that currently owns this test process.
pub fn admitted_party(channel: &CommandChannel, process_id: u32) -> Option<PartyId> {
    sidekicks_std::mutex_lock::lock(&channel.parties)
        .by_process
        .get(&process_id)
        .copied()
}

/// Names a request to an admitted party by its key.
#[cfg(test)]
pub(crate) fn request_name(channel: &CommandChannel, party: PartyId, sequence: u64) -> String {
    let parties = sidekicks_std::mutex_lock::lock(&channel.parties);
    record_name(&parties.by_id[&party].inspected.public_key, sequence)
}

/// The names of the entries in `folder`.
#[cfg(test)]
pub(crate) fn names_in(folder: &Path) -> Vec<String> {
    std::fs::read_dir(folder)
        .expect("the folder lists")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// The native channel for a test that plays the local wrapper process.
pub fn local_party_channel(endpoint: &CommandEndpoint) -> &CommandChannel {
    endpoint.local().expect("the wrapper runs on this computer")
}

/// Writes `record`, sealed by `keys`, where `channel` reads `party`'s record numbered `sequence`.
pub fn write_party_record(
    channel: &CommandChannel,
    keys: &KeyPair,
    party: u32,
    sequence: u64,
    record: &PartyRecord,
) {
    let sealed = sealed(channel, keys, party, sequence, record);
    write_record(&channel.folder, &record_name(&keys.1, sequence), &sealed)
        .expect("the record writes");
}

/// The requests `channel` sent but the party has not taken, opened with its `keys`, in the order
/// they were sent; one removed while they are read is left out.
pub fn sent_requests(channel: &CommandChannel, keys: &KeyPair) -> Vec<DaemonRequest> {
    let folder = channel.folder.join(REQUESTS_FOLDER);
    let mut sent: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(&folder)
        .expect("the requests list")
        .map(|entry| entry.expect("an entry").path())
        .filter_map(|path| {
            parse_record_name(&path)
                .filter(|(addressed, _)| *addressed == keys.1)
                .map(|(_, sequence)| (sequence, path))
        })
        .collect();
    sent.sort();
    sent.into_iter()
        .filter_map(|(sequence, path)| {
            let sealed = std::fs::read(path).ok()?;
            let context = record_context(Direction::ToParty, &keys.1, sequence);
            let plaintext = open(&keys.0, &channel.keys.1, &context, &sealed).expect("it opens");
            Some(serde_json::from_slice(&plaintext).expect("a request parses"))
        })
        .collect()
}

/// Serves as the party a test starts: prints `ready <its id>`, starts a party of its own under it
/// where `NESTED_KEY_VARIABLE` names that party's key, and waits for its input to end. Each test
/// program that starts parties calls it from its ignored test named [`PARTY_PROCESS_TEST`].
pub fn serve_as_party_process() {
    let nested = std::env::var(NESTED_KEY_VARIABLE).ok().map(|key| {
        Command::new(std::env::current_exe().expect("the test program"))
            .arg(format!("{PARTY_KEY_ARGUMENT_PREFIX}{key}"))
            .args(std::env::args_os().skip(2))
            .env_remove(NESTED_KEY_VARIABLE)
            .stdin(Stdio::piped())
            .spawn()
            .expect("the nested party starts")
    });
    let mut output = std::io::stdout().lock();
    std::io::Write::write_all(
        &mut output,
        format!("ready {}\n", std::process::id()).as_bytes(),
    )
    .expect("it prints");
    std::io::Write::flush(&mut output).expect("it flushes");
    drop(output);
    let mut input = String::new();
    while std::io::stdin().read_line(&mut input).expect("it reads") > 0 {}
    if let Some(nested) = nested {
        end_party(nested);
    }
}

#[test]
#[ignore = "run only as the party process another test starts"]
fn a_party_process_waits_for_its_input_to_end() {
    serve_as_party_process();
}
