//! The person's acts on a relayed command: input written under one write id, a terminate held
//! for the wrapper's end of its command, and a stop answered done only on Codex's word.

use std::sync::Arc;

use futures::FutureExt as _;
use serde_json::json;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::{EXECUTOR_STOPS_RELAYED_COMMAND_TREE, harness_test_name};
use sidekicks_provider::bounded_poll::poll_until;
use sidekicks_provider::command::channel::test_support::{
    PARTY_PROCESS_TEST, admitted_party, end_party, local_party_channel, new_party_keys,
    party_command, ready_parties, sent_requests, serve_as_party_process, write_party_record,
};
use sidekicks_provider::command::channel::{DaemonRequest, PartyRecord};
use sidekicks_provider::command::running_set::unbound_running_command_sets;
use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};
use sidekicks_provider::port::running_command_publisher::{
    CommandStart, RunningCommandPublisher as _,
};
use sidekicks_std::mutex_lock::lock;

use super::{
    CALL, EXECUTOR_PROCESS, command_id, exited, initialized_executor, relay_reporting_to,
    session_threads,
};
use crate::exec_relay::RelayedCommand;
use crate::exec_relay::command_acts::write_input;

// A write whose answer is late goes out once more under the same write id, which the executor
// takes once.
#[tokio::test(start_paused = true)]
async fn resends_a_late_write_under_its_write_id() {
    let (executor, mut fake) = initialized_executor().await;
    let command = RelayedCommand {
        session_id: new_session_id(),
        executing_run_id: None,
        thread_id: "test-thread".to_owned(),
        turn_id: None,
        executor_process_id: EXECUTOR_PROCESS.to_owned(),
        accepts_input: true,
        has_terminal: true,
        service_start: 0,
    };
    let answering = async {
        let first = fake.next_sent().await;
        let second = fake.next_sent().await;
        fake.write(&json!({ "id": second["id"], "result": { "status": "accepted" } }))
            .await;
        (first, second)
    };

    let command_id = command_id();
    let (written, (first, second)) = tokio::join!(
        write_input(&executor, &command, "yes\n", &command_id),
        answering
    );

    assert!(written.is_ok(), "{written:?}");
    assert_eq!(first["method"], "process/write");
    assert_ne!(first["id"], second["id"]);
    assert_eq!(first["params"], second["params"]);
    assert_eq!(first["params"]["chunk"], "eWVzCg==");
}

// A terminate of a paired command goes straight to an executor that owns the whole tree.
// Otherwise the relay asks the wrapper first and waits until the command ends or the hold runs out.
#[tokio::test]
async fn a_terminate_goes_to_the_owner_of_the_commands_tree() {
    let folder = tempfile::tempdir().expect("a test folder");
    let session_id = new_session_id();
    let sets = unbound_running_command_sets();
    let relay = relay_reporting_to(
        folder.path(),
        Some(Arc::clone(&sets)),
        session_threads(session_id),
    );
    let (executor, mut fake) = initialized_executor().await;
    relay.take_executor(Arc::clone(&executor));
    let _folders = relay.reserve_channel(session_id, None);
    let slot = Arc::clone(&lock(&relay.channels)[&session_id]);
    let channel = relay
        .session_channel(session_id, &executor, &slot)
        .await
        .expect("the session's channel opens")
        .expect("the running commands are registered");
    relay.record_command(
        CALL.to_owned(),
        RelayedCommand {
            session_id,
            executing_run_id: None,
            thread_id: "test-thread".to_owned(),
            turn_id: None,
            executor_process_id: EXECUTOR_PROCESS.to_owned(),
            accepts_input: false,
            has_terminal: false,
            service_start: 0,
        },
        executor.watch_exit(EXECUTOR_PROCESS),
    );
    sets.command_started(CommandStart {
        provider: crate::DESCRIPTOR.provider_id(),
        session_id,
        command_id: command_id(),
        run_id: new_run_id(),
        tool_call_id: None,
        binding_id: RuntimeBindingId::new(mint_uuid_v7().to_string()).expect("a binding id"),
        name: NonEmptyText::new("sleep 60".to_owned()).expect("a name"),
        started_at: WireInstant::now(),
        line: None,
        process_id: Some(EXECUTOR_PROCESS.to_owned()),
        is_backgrounded: false,
        can_move_to_background: false,
        holds_output_while_waiting: false,
        accepts_input: false,
    });
    // The wrapper: a process under the executor's, whose start names the executor's process.
    let keys = new_party_keys();
    let mut wrapper = party_command(
        &keys,
        None,
        &harness_test_name(module_path!(), PARTY_PROCESS_TEST),
    )
    .spawn()
    .expect("the wrapper starts");
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(
        wrapper.stdout.take().expect("its output"),
    ));
    let party = ready_parties(&mut lines, 1)[0];
    let party_channel = local_party_channel(&channel.channel);
    write_party_record(
        party_channel,
        &keys,
        party,
        1,
        &PartyRecord::Starting {
            command: "sleep 60".to_owned(),
            stdout_path: None,
            process: Some(EXECUTOR_PROCESS.to_owned()),
        },
    );
    poll_until(
        || {
            admitted_party(party_channel, party)
                .is_some_and(|id| sets.paired_wrapper(session_id, &command_id()) == Some(id))
        },
        |is_paired| *is_paired,
    )
    .await;
    // The wrapper's start is acknowledged and answered `Go`, so the stop is the third request.
    let written_requests = || sent_requests(party_channel, &keys);
    poll_until(|| written_requests().len(), |written| *written == 2).await;
    // From here the clock moves only once nothing can run, so the hold cannot run out before the
    // poll below, and a terminate passed on at once reaches the executor before it.
    tokio::time::pause();

    let terminate = json!({

        "id": 4,
        "method": "process/terminate",
        "params": { "processId": EXECUTOR_PROCESS },
    });
    let terminating = tokio::spawn(
        Arc::clone(&relay).forward_terminate(Arc::clone(&executor), terminate.to_string()),
    );
    if EXECUTOR_STOPS_RELAYED_COMMAND_TREE {
        assert_eq!(fake.next_sent().await, terminate);
        terminating.await.expect("the terminate passed on");
        assert_eq!(
            written_requests(),
            [
                DaemonRequest::Acknowledged {},
                DaemonRequest::Go { memory_group: None }
            ]
        );
        end_party(wrapper);
        return;
    }
    poll_until(
        || written_requests().last() == Some(&DaemonRequest::Stop {}),
        |is_stop_last| *is_stop_last,
    )
    .await;

    // Held once the wrapper is asked: nothing has reached the executor yet. `next_line` is
    // cancel-safe, so this one poll loses no line.
    let sent_early = fake.next_sent().now_or_never();
    assert!(sent_early.is_none(), "sent at once: {sent_early:?}");
    assert!(!terminating.is_finished());
    fake.write(&exited(EXECUTOR_PROCESS)).await;
    assert_eq!(fake.next_sent().await, terminate);
    terminating.await.expect("the terminate passed on");
    end_party(wrapper);
}

#[test]
#[ignore = "run only as the party process another test starts"]
fn a_party_process_waits_for_its_input_to_end() {
    serve_as_party_process();
}
