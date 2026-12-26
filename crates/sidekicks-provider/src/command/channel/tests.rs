use std::io::{BufRead as _, BufReader};
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;

use hpke::Kem as _;
use sidekicks_ipc::caller_process::system_reader::ProcessTableReader;
use sidekicks_platforms::pin_running_process;

use super::stop::COMMAND_STOP_WAIT;
use super::test_support::{
    KeyPair, admitted_party, end_party, named_party_command, names_in, new_party_keys,
    open_channel, open_channel_bound_to, own_party_test, party_command, ready_parties, sealed,
    sent_requests,
};
use super::{
    ChannelKem, CommandChannel, DaemonRequest, Direction, PartyProgram, PartyRecord,
    REQUESTS_FOLDER, command_channel_root, record_context, record_name, remove_channel_folders,
    seal, write_record,
};
use crate::command::askpass::command_askpass_program_path;
use crate::command::wrapper::command_wrapper_program_path;

fn exited() -> PartyRecord {
    PartyRecord::Exited {
        exit_code: Some(0),
        signal: None,
    }
}

fn starting() -> PartyRecord {
    PartyRecord::Starting {
        command: "npm test".to_owned(),
        stdout_path: None,
        process: None,
    }
}

#[tokio::test]
async fn hard_linked_helpers_can_only_speak_for_their_own_mode() {
    let program = std::env::current_exe().expect("the fixture's program");
    let folder = tempfile::tempdir_in(program.parent().expect("the build output folder"))
        .expect("a folder on the same filesystem as the program");
    let wrapper = command_wrapper_program_path(folder.path());
    let askpass = command_askpass_program_path(folder.path());
    std::fs::hard_link(&program, &wrapper).expect("the wrapper links to the fixture");
    std::fs::hard_link(&program, &askpass).expect("the askpass links to the same fixture");
    let channel = CommandChannel::open(
        folder.path().join("channel"),
        Arc::new(ProcessTableReader::for_this_program().expect("a reader")),
        &wrapper,
        &askpass,
    )
    .expect("the channel opens");
    channel.bind(sidekicks_platforms::this_process());

    let asking = PartyRecord::Asking {};
    for (program, correct, wrong) in [
        (&askpass, asking.clone(), starting()),
        (&wrapper, starting(), asking),
    ] {
        let keys = new_party_keys();
        let mut child = named_party_command(program, &keys, None, &own_party_test())
            .spawn()
            .expect("the linked helper starts");
        let mut lines = BufReader::new(child.stdout.take().expect("its output")).lines();
        let party = ready_parties(&mut lines, 1)[0];
        let wrong_result = channel
            .open_record(&keys.1, 1, &sealed(&channel, &keys, party, 1, &wrong))
            .await;
        let admitted_before_correct_record = admitted_party(&channel, party).is_some();
        let correct_result = channel
            .open_record(&keys.1, 1, &sealed(&channel, &keys, party, 1, &correct))
            .await;
        end_party(child);

        assert!(wrong_result.expect("the wrong role is checked").is_none());
        assert!(!admitted_before_correct_record);
        assert_eq!(
            correct_result
                .expect("the correct role is checked")
                .map(|record| record.record),
            Some(correct)
        );
    }
}

// Fails when a record opens under the other direction's context or another party's key, or
// when a number at or below the last one opened is taken, a replay among them. Mutations: in
// `AdmittedParty::receive_record`, `sequence <= self.last_sequence` to `<`; the direction dropped
// from `record_context`.
#[tokio::test]
async fn a_record_opens_only_under_its_own_context_key_and_a_rising_number() {
    let folder = tempfile::tempdir().expect("a folder");
    let channel = open_channel(folder.path(), std::process::id());
    let (wrapper, _, party_keys, _, _) = admitted_wrapper_with_nested(&channel).await;
    let forger = new_party_keys();
    let plaintext = serde_json::to_vec(&exited()).expect("a record writes");
    let sealed = |keys, direction, sequence| {
        seal(
            keys,
            &channel.keys.1,
            &record_context(direction, &party_keys.1, sequence),
            &plaintext,
        )
        .expect("a record seals")
    };
    let open = async |sequence, sealed: Vec<u8>| {
        channel
            .open_record(&party_keys.1, sequence, &sealed)
            .await
            .expect("a record is checked")
            .map(|received| received.record)
    };
    assert_eq!(
        open(2, sealed(&party_keys, Direction::ToParty, 2)).await,
        None
    );
    assert_eq!(open(2, sealed(&forger, Direction::ToDaemon, 2)).await, None);
    assert_eq!(
        open(3, sealed(&party_keys, Direction::ToDaemon, 2)).await,
        None
    );
    let third = sealed(&party_keys, Direction::ToDaemon, 3);
    assert_eq!(open(3, third.clone()).await, Some(exited()));
    assert_eq!(open(3, third).await, None);
    assert_eq!(
        open(2, sealed(&party_keys, Direction::ToDaemon, 2)).await,
        None
    );
    assert_eq!(
        open(5, sealed(&party_keys, Direction::ToDaemon, 5)).await,
        Some(exited())
    );
    end_party(wrapper);
}

// Fails when a party's place under the provider's process goes unchecked, so a process outside
// it that holds a key is admitted, when a channel no provider's process is bound to yet admits
// one, or when a refused askpass is left waiting with no answer. Mutations: admit without
// comparing the pinned parent identity; walk an unbound channel with the daemon's own process
// read as the provider's; drop the `answer_refused_askpass` call.
#[tokio::test]
async fn only_an_owned_helper_under_the_bound_provider_is_admitted() {
    let folder = tempfile::tempdir().expect("a folder");
    let keys = ChannelKem::gen_keypair();
    let mut party = party_command(&keys, None, &own_party_test())
        .spawn()
        .expect("the party starts");
    let mut lines = BufReader::new(party.stdout.take().expect("its output")).lines();
    let party_id = ready_parties(&mut lines, 1)[0];
    let outsider = party_command(&new_party_keys(), None, &own_party_test())
        .spawn()
        .expect("a process outside the party's tree starts");
    for (provider, is_admitted) in [
        (Some(outsider.id()), false),
        (None, false),
        (Some(std::process::id()), true),
    ] {
        let channel = open_channel_bound_to(folder.path(), provider);
        let asking = sealed(&channel, &keys, party_id, 1, &PartyRecord::Asking {});
        let opened = channel
            .open_record(&keys.1, 1, &asking)
            .await
            .expect("the party's place reads");
        assert_eq!(opened.is_some(), is_admitted, "provider {provider:?}");
        let answered = names_in(&channel.folder.join(REQUESTS_FOLDER));
        let expected = if is_admitted {
            Vec::new()
        } else {
            vec![record_name(&keys.1, 1)]
        };
        assert_eq!(answered, expected, "provider {provider:?}");
    }
    let foreign_folder = tempfile::tempdir().expect("a folder for the foreign image");
    let foreign_image = foreign_folder.path().join("foreign");
    std::fs::write(&foreign_image, b"another file").expect("the foreign identity exists");
    let mut channel = open_channel(foreign_folder.path(), std::process::id());
    channel.wrapper_program = PartyProgram::open(&foreign_image).expect("its identity is readable");
    channel.askpass_program = channel.wrapper_program.clone();
    let asking = sealed(&channel, &keys, party_id, 1, &PartyRecord::Asking {});
    assert!(
        channel
            .open_record(&keys.1, 1, &asking)
            .await
            .expect("the party is refused")
            .is_none()
    );
    assert_eq!(names_in(&channel.requests_folder()), [] as [String; 0]);
    end_party(party);
    end_party(outsider);
}

// Fails when a party started under another party speaks for a command: its exit would settle a
// row, and its start not be told apart as nested, also where its record comes before its outer's.
// Mutations: drop the nested party's filter in `AdmittedParty::receive_record`; drop the
// `inspect_party` read from `admit`'s walk.
#[tokio::test]
async fn a_party_under_an_admitted_party_speaks_only_its_prompt() {
    let folder = tempfile::tempdir().expect("a folder");
    let (outer_keys, nested_keys) = (ChannelKem::gen_keypair(), ChannelKem::gen_keypair());
    let mut outer = party_command(&outer_keys, Some(&nested_keys), &own_party_test())
        .spawn()
        .expect("the party starts");
    let mut lines = BufReader::new(outer.stdout.take().expect("its output")).lines();
    let ready = ready_parties(&mut lines, 2);
    let outer_id = outer.id();
    let nested_id = *ready
        .iter()
        .find(|id| **id != outer_id)
        .expect("the nested party is ready");
    let early_folder = tempfile::tempdir().expect("a folder");
    let early = open_channel(early_folder.path(), std::process::id());
    let sealed_start = sealed(&early, &nested_keys, nested_id, 1, &starting());
    let early_start = early
        .open_record(&nested_keys.1, 1, &sealed_start)
        .await
        .expect("the party's place reads")
        .expect("a nested wrapper's start is taken before its outer's");
    assert!(early_start.is_nested);
    let channel = open_channel(folder.path(), std::process::id());
    let open = |keys, party, sequence, record: PartyRecord| {
        let sealed = sealed(&channel, keys, party, sequence, &record);
        let channel = &channel;
        let key = keys.1.clone();
        async move {
            channel
                .open_record(&key, sequence, &sealed)
                .await
                .expect("the party's place reads")
        }
    };
    let outer_start = open(&outer_keys, outer_id, 1, starting()).await;
    assert_eq!(
        outer_start.map(|received| received.record),
        Some(starting())
    );
    let nested_start = open(&nested_keys, nested_id, 1, starting())
        .await
        .expect("a nested wrapper's start is taken");
    assert!(nested_start.is_nested);
    assert!(open(&nested_keys, nested_id, 2, exited()).await.is_none());
    let asking = open(&nested_keys, nested_id, 3, PartyRecord::Asking {})
        .await
        .expect("a nested askpass's prompt is taken");
    assert_eq!(
        asking.wrapper,
        Some(admitted_party(&channel, outer_id).expect("outer admission"))
    );
    end_party(outer);
}

// A wrapper started with a party of its own under it, each admitted to `channel` by its start,
// the wrapper's first: the wrapper, its pid, its keys, and the nested party's pid and keys.
async fn admitted_wrapper_with_nested(
    channel: &CommandChannel,
) -> (Child, u32, KeyPair, u32, KeyPair) {
    let (keys, nested_keys) = (new_party_keys(), new_party_keys());
    let mut wrapper = party_command(&keys, Some(&nested_keys), &own_party_test())
        .spawn()
        .expect("the wrapper starts");
    let mut lines = BufReader::new(wrapper.stdout.take().expect("its output")).lines();
    let ready = ready_parties(&mut lines, 2);
    let id = wrapper.id();
    let nested = *ready
        .iter()
        .find(|ready| **ready != id)
        .expect("the nested party is ready");
    for (party, party_keys) in [(id, &keys), (nested, &nested_keys)] {
        let start = sealed(channel, party_keys, party, 1, &starting());
        channel
            .open_record(&party_keys.1, 1, &start)
            .await
            .expect("the party's place reads")
            .expect("the party is admitted");
    }
    (wrapper, id, keys, nested, nested_keys)
}

// Waits up to five seconds for `holds`.
async fn wait_until(holds: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !holds() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("it holds in time");
}

// Fails when a command's stop leaves a party under its wrapper running, reaches another command's
// parties, or has the wrapper kill its group before the party under it ended its own command.
// Mutations: send the wrapper alone its `Stop`; send every party one; send the wrapper's `Stop`
// before the nested party's process ended.
#[tokio::test]
async fn a_stop_reaches_the_wrapper_and_each_nested_party() {
    let folder = tempfile::tempdir().expect("a folder");
    let channel = Arc::new(open_channel(folder.path(), std::process::id()));
    let (stopped, stopped_id, stopped_keys, nested_id, nested_keys) =
        admitted_wrapper_with_nested(&channel).await;
    let (other, _, other_keys, _, other_nested_keys) = admitted_wrapper_with_nested(&channel).await;

    let stopping = tokio::spawn({
        let channel = Arc::clone(&channel);
        async move {
            let parties = channel
                .read_command_parties(
                    admitted_party(&channel, stopped_id).expect("wrapper admission"),
                )
                .expect("the wrapper is admitted");
            channel
                .stop_command_parties(parties, COMMAND_STOP_WAIT)
                .await
        }
    });
    wait_until(|| sent_requests(&channel, &nested_keys) == [DaemonRequest::Stop {}]).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(sent_requests(&channel, &stopped_keys), Vec::new());
    assert!(!stopping.is_finished());
    let nested = pin_running_process(nested_id)
        .expect("the nested fixture process can be pinned")
        .expect("the nested fixture process is live");
    assert!(nested.kill().expect("the nested fixture process is killed"));
    let parties = tokio::time::timeout(Duration::from_secs(5), stopping)
        .await
        .expect("the stop answers once the nested party ended")
        .expect("the stop ran")
        .expect("the stop was sent");

    assert_eq!(
        sent_requests(&channel, &stopped_keys),
        [DaemonRequest::Stop {}]
    );
    let mut expected = vec![stopped_id, nested_id];
    expected.sort_unstable();
    assert_eq!(parties.process_ids(), expected);
    assert_eq!(sent_requests(&channel, &other_keys), Vec::new());
    assert_eq!(sent_requests(&channel, &other_nested_keys), Vec::new());
    end_party(stopped);
    end_party(other);
}

// Fails when one record that cannot be read ends the records' follower, losing the records
// beside it and every later one. Mutation: in `take_records`, return the read's error.
#[tokio::test]
async fn a_record_that_cannot_be_read_is_dropped_and_its_batch_kept() {
    let folder = tempfile::tempdir().expect("a folder");
    let keys = ChannelKem::gen_keypair();
    let mut party = party_command(&keys, None, &own_party_test())
        .spawn()
        .expect("the party starts");
    let mut lines = BufReader::new(party.stdout.take().expect("its output")).lines();
    let party_id = ready_parties(&mut lines, 1)[0];
    let channel = open_channel(folder.path(), std::process::id());
    let mut watch = channel.watch().await.expect("the channel is watched");
    let write = |sequence, record: &PartyRecord| {
        let sealed = sealed(&channel, &keys, party_id, sequence, record);
        write_record(&channel.folder, &record_name(&keys.1, sequence), &sealed)
            .expect("the record is written");
    };
    write(1, &starting());
    // A folder under a record's name, renamed in as a record is, reads as an error.
    let unreadable = folder.path().join("unreadable");
    std::fs::create_dir(&unreadable).expect("a folder is made");
    std::fs::rename(&unreadable, channel.folder.join(record_name(&keys.1, 2)))
        .expect("it is renamed in");
    write(3, &exited());
    let mut received = Vec::new();
    while received.len() < 2 {
        let records =
            tokio::time::timeout(Duration::from_secs(5), channel.next_records(&mut watch))
                .await
                .expect("records come")
                .expect("the watch holds");
        received.extend(records.into_iter().map(|received| received.record));
    }
    assert_eq!(received, [starting(), exited()]);
    write(4, &PartyRecord::Stopped {});
    let next = tokio::time::timeout(Duration::from_secs(5), channel.next_records(&mut watch))
        .await
        .expect("the next record comes")
        .expect("the watch holds");
    assert_eq!(next[0].record, PartyRecord::Stopped {});
    end_party(party);
}

// Fails when a party's unread requests or a closed conversation's folder are left behind, one
// file or folder per command and per conversation for good. Mutations: drop the
// `remove_party_requests` call in `forget_party`; make `close` remove nothing.
#[tokio::test]
async fn a_forgotten_party_leaves_no_request_and_a_closed_channel_no_folder() {
    let folder = tempfile::tempdir().expect("a folder");
    let keys = ChannelKem::gen_keypair();
    let mut party = party_command(&keys, None, &own_party_test())
        .spawn()
        .expect("the party starts");
    let mut lines = BufReader::new(party.stdout.take().expect("its output")).lines();
    let party_id = ready_parties(&mut lines, 1)[0];
    let channel = open_channel(folder.path(), std::process::id());
    let start = sealed(&channel, &keys, party_id, 1, &starting());
    let party_id = channel
        .open_record(&keys.1, 1, &start)
        .await
        .expect("the party's place reads")
        .expect("the party is admitted")
        .party;
    for request in [
        super::DaemonRequest::Go { memory_group: None },
        super::DaemonRequest::Stop {},
    ] {
        channel
            .send_request(party_id, &request)
            .await
            .expect("the request is written");
    }
    let other = record_name(&new_party_keys().1, 1);
    std::fs::write(channel.folder.join(REQUESTS_FOLDER).join(&other), b"")
        .expect("another party's request is written");
    channel.forget_party(party_id).await;
    assert_eq!(names_in(&channel.folder.join(REQUESTS_FOLDER)), [other]);
    let channel_folder = channel.folder.clone();
    channel.close().await.expect("the channel closes");
    assert!(!channel_folder.exists());
    end_party(party);
}

// Fails when the start's sweep leaves a channel folder a previous run left, or reaches past the
// channels' root into the rest of the data folder. Mutations: return before the loop; read the
// data folder itself.
#[tokio::test]
async fn the_start_removes_left_channel_folders_and_nothing_else() {
    let data_folder = tempfile::tempdir().expect("a folder");
    let left = command_channel_root(data_folder.path()).join("session-1");
    std::fs::create_dir_all(left.join(REQUESTS_FOLDER)).expect("a left channel folder");
    let kept = data_folder.path().join("artifacts");
    std::fs::create_dir_all(&kept).expect("another data folder");

    remove_channel_folders(data_folder.path())
        .await
        .expect("the sweep removes the folders");

    assert!(!left.exists());
    assert!(kept.exists());
}

// Fails when a wrapper let go between its read and its stop, as its row's end lets it go once the
// provider stopped its command, leaves the party under it unstopped or unwaited. Mutation: read
// the parties at the stop rather than before it.
#[tokio::test]
async fn a_wrapper_let_go_after_its_read_still_stops_and_answers_its_parties() {
    let folder = tempfile::tempdir().expect("a folder");
    let channel = open_channel(folder.path(), std::process::id());
    let (wrapper, wrapper_id, _keys, nested_id, nested_keys) =
        admitted_wrapper_with_nested(&channel).await;
    let wrapper_party = admitted_party(&channel, wrapper_id).expect("wrapper admission");
    let parties = channel
        .read_command_parties(wrapper_party)
        .expect("the wrapper is admitted");
    channel.forget_party(wrapper_party).await;

    let parties = channel
        .stop_command_parties(parties, Duration::from_millis(100))
        .await
        .expect("the stop was sent");

    assert_eq!(
        sent_requests(&channel, &nested_keys),
        [DaemonRequest::Stop {}]
    );
    let mut expected = vec![wrapper_id, nested_id];
    expected.sort_unstable();
    assert_eq!(parties.process_ids(), expected);
    end_party(wrapper);
}

// Fails when a party under the wrapper that never ends holds the stop past its wait, or the wait
// running out leaves the wrapper unasked. Mutation: wait for the level with no bound.
#[tokio::test]
async fn a_party_that_never_ends_holds_the_stop_no_longer_than_its_wait() {
    let folder = tempfile::tempdir().expect("a folder");
    let channel = open_channel(folder.path(), std::process::id());
    let (wrapper, wrapper_id, keys, _nested_id, _nested_keys) =
        admitted_wrapper_with_nested(&channel).await;
    let wrapper_party = admitted_party(&channel, wrapper_id).expect("wrapper admission");
    let parties = channel
        .read_command_parties(wrapper_party)
        .expect("the wrapper is admitted");

    tokio::time::timeout(
        Duration::from_secs(5),
        channel.stop_command_parties(parties, Duration::from_millis(100)),
    )
    .await
    .expect("the stop answers once its wait ran out")
    .expect("the stop was sent");

    assert_eq!(sent_requests(&channel, &keys), [DaemonRequest::Stop {}]);
    end_party(wrapper);
}
