//! Shell-table races that could leave duplicate shells, start a shell during deletion, admit input
//! from a disconnected pane, or open a paste for a pane that has ended.

use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::control::TerminalControlChangedPayload;
use sidekicks_contracts::terminal::{
    TerminalId, TerminalOpenRequest, TerminalShellStatus, TerminalStartFailure,
};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::{HandlerError, TransportId};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;

use super::ShellTable;
use crate::control_lease::{ShellConnection, ShellLeaseCaller};
use crate::output::stream::ShellOutputSource;
use crate::paste::ShellPastePart;
use crate::test_table::{session, table_fixture};
use crate::write::ShellWriteInput;

const OTHER_SESSION: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0f";
const PASTE: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0301";
/// The bound on each wait for a release the table started to land.
const RELEASE_BOUND: Duration = Duration::from_secs(10);

fn open_request(key: u8) -> TerminalOpenRequest {
    TerminalOpenRequest {
        ended_on_arrival: None,
        resume_binding_id: None,
        session_id: session(),
        client_idempotency_key: ClientUuid::new(format!(
            "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c00{key:02}"
        ))
        .expect("a client UUID"),
    }
}

/// The session's shells in tab order.
fn order(table: &ShellTable) -> Vec<TerminalId> {
    table
        .shared
        .lock_sessions()
        .get(&session())
        .map_or_default(|session| session.order.clone())
}

/// The refusal code of a request the table refused.
fn refusal_code(error: HandlerError) -> RefusalCode {
    match error {
        HandlerError::Refused(refusal) => refusal.code,
        other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
            panic!("a refusal, not {other:?}")
        }
    }
}

/// The pane `pane` of `device`'s connection `transport`.
fn pane_caller(device: &str, transport: u64, pane: u8) -> ShellLeaseCaller {
    ShellLeaseCaller {
        connection: ShellConnection {
            device_id: DeviceId::new(device.to_owned()).expect("a device id"),
            transport_id: TransportId(transport),
        },
        output_subscription_id: SubscriptionId::new(&format!(
            "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c02{pane:02}"
        ))
        .expect("a subscription id"),
    }
}

// Fails when a retry with the key of an open under way, or of one that finished, starts a second
// shell.
#[tokio::test(flavor = "multi_thread")]
async fn a_retry_with_the_same_key_at_once_or_later_answers_the_first_open_s_shell() {
    let (_gate, gate_reader) = watch::channel(true);
    let fixture = table_fixture(gate_reader).await;

    let (first, retry) = tokio::join!(
        fixture.table.open(open_request(1)),
        fixture.table.open(open_request(1)),
    );
    let later = fixture.table.open(open_request(1)).await;
    tokio::fs::remove_dir(&fixture.working_folder)
        .await
        .expect("the working folder is removed");
    let other_key = fixture.table.open(open_request(2)).await;

    let first = first.expect("the first open answers").terminal_id;
    assert_eq!(retry.expect("the retry answers").terminal_id, first);
    assert_eq!(later.expect("the later retry answers").terminal_id, first);
    let other_key = other_key.expect("another key opens").terminal_id;
    let ended = fixture
        .table
        .shared
        .held_shell(&session(), &other_key)
        .expect("the failed open keeps its tab");
    assert_eq!(
        ended.status(),
        TerminalShellStatus::DidNotStart {
            cause: TerminalStartFailure::WorkingFolderGone {},
        }
    );
    assert!(ended.handle().is_none());
    // A terminal id from this session never resolves to input through another session.
    let lookup = fixture.table.input_lookup();
    let other_session = SessionId::new(OTHER_SESSION).expect("a session id");
    let refusal = match lookup(&other_session, &first) {
        Ok(_) => panic!("another session's shell's input is found"),
        Err(refusal) => refusal.await,
    };
    assert_eq!(refusal_code(refusal), RefusalCode::SessionNotFound);
    assert_eq!(order(&fixture.table), vec![first, other_key]);
}

// Fails when an open under way as the session's deletion begins keeps its shell, or an open during
// the deletion starts one.
#[tokio::test(flavor = "multi_thread")]
async fn a_deletion_ends_the_shell_an_open_under_way_starts_and_refuses_opens_until_it_settles() {
    let (gate, gate_reader) = watch::channel(false);
    let fixture = table_fixture(gate_reader).await;
    let table = Arc::clone(&fixture.table);

    let opening = tokio::spawn({
        let table = Arc::clone(&table);
        async move { table.open(open_request(1)).await }
    });
    while table
        .shared
        .lock_sessions()
        .get(&session())
        .is_none_or(|session| session.opening.is_empty())
    {
        tokio::task::yield_now().await;
    }
    let closing = tokio::spawn({
        let table = Arc::clone(&table);
        async move { table.close_session_shells(&session()).await }
    });
    while table
        .shared
        .lock_sessions()
        .get(&session())
        .is_none_or(|session| session.close_holds == 0)
    {
        tokio::task::yield_now().await;
    }
    gate.send_replace(true);
    let opened = opening.await.expect("the open's task ends");
    let hold = closing
        .await
        .expect("the deletion's task ends")
        .expect("the deletion ends every shell");
    let during = table.open(open_request(2)).await;
    drop(hold);
    let after = table.open(open_request(3)).await;

    assert_eq!(
        refusal_code(opened.expect_err("the open under way is refused")),
        RefusalCode::SessionNotFound
    );
    assert_eq!(
        refusal_code(during.expect_err("an open during the deletion is refused")),
        RefusalCode::SessionNotFound
    );
    let after = after
        .expect("an open after the deletion settled answers")
        .terminal_id;
    assert_eq!(order(&table), vec![after]);
}

// Fails when a connection's end leaves its device's hold standing, releases it while another of
// the device's connections still binds it, tells the release as anything but a disconnect, or
// lets the ended connection's pane bind the hold again before its subscription ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_s_end_releases_a_hold_as_a_disconnect_once_no_other_binding_remains() {
    let (_gate, gate_reader) = watch::channel(true);
    let fixture = table_fixture(gate_reader).await;
    let terminal_id = fixture
        .table
        .open(open_request(1))
        .await
        .expect("the open answers")
        .terminal_id;
    let record = fixture
        .table
        .shared
        .held_shell(&session(), &terminal_id)
        .expect("the shell is held");
    // Two connections of the device and one of another device, each streaming the shell to a pane.
    let first = pane_caller("device", 1, 1);
    let second = pane_caller("device", 2, 2);
    let other = pane_caller("device-other", 3, 3);
    for pane in [&first, &second, &other] {
        record.add_stream(
            pane.output_subscription_id,
            pane.connection.transport_id,
            true,
        );
    }
    for pane in [&first, &second] {
        record
            .lease
            .take(pane, false)
            .await
            .expect("the device takes the shell");
    }
    let refused = record.lease.take(&other, false).await;

    // As the gateway ends a connection: its end first, then each of its subscriptions' ends.
    fixture.table.release_connection(TransportId(1));
    let rebound = record.lease.take(&first, false).await;
    record.end_output_subscription(first.output_subscription_id, TransportId(1));
    // The first connection's binding is gone once the hold no longer admits it.
    tokio::time::timeout(RELEASE_BOUND, async {
        while record
            .lease
            .admit_from_holding_connection(&first.connection, || ())
            .await
            .is_ok()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first connection's binding ends in time");
    let kept = record.lease.take(&other, false).await;
    fixture.table.release_connection(TransportId(2));
    record.end_output_subscription(second.output_subscription_id, TransportId(2));
    let taken = tokio::time::timeout(RELEASE_BOUND, async {
        loop {
            match record.lease.take(&other, false).await {
                Ok(taken) => break taken,
                Err(_held) => tokio::task::yield_now().await,
            }
        }
    })
    .await;

    assert_eq!(
        refused.expect_err("another device's take is refused").code,
        RefusalCode::TerminalControlHeldByOther
    );
    assert_eq!(
        rebound
            .expect_err("the ended connection's pane binds nothing")
            .code,
        RefusalCode::TerminalOutputSubscriptionNotFound
    );
    assert_eq!(
        kept.expect_err("the device's other connection keeps the hold")
            .code,
        RefusalCode::TerminalControlHeldByOther
    );
    taken.expect("another device takes the shell once the device's last connection ended");
    let changes = lock(&fixture.changes);
    assert!(
        matches!(
            changes.as_slice(),
            [
                TerminalControlChangedPayload::Taken { .. },
                TerminalControlChangedPayload::AutoReleasedDisconnect { .. },
                TerminalControlChangedPayload::Taken { .. },
            ]
        ),
        "{changes:?}"
    );
}

// Fails when a pane's end does not wait for a paste part checked before it, or when the end's
// release of the hold to nobody closes the paste the pane's next subscription continues.
#[tokio::test(flavor = "multi_thread")]
async fn a_paste_part_admitted_before_its_pane_s_end_is_handed_over_first_and_left_open() {
    // How long the pane's end is given to finish while the part is held before its hand-over.
    const END_WAIT: Duration = Duration::from_millis(500);

    let (_gate, gate_reader) = watch::channel(true);
    let fixture = table_fixture(gate_reader).await;
    let terminal_id = fixture
        .table
        .open(open_request(1))
        .await
        .expect("the open answers")
        .terminal_id;
    let record = fixture
        .table
        .shared
        .held_shell(&session(), &terminal_id)
        .expect("the shell is held");
    let pane = pane_caller("device", 1, 1);
    let subscription_id = pane.output_subscription_id;
    record.add_stream(subscription_id, pane.connection.transport_id, true);
    record
        .lease
        .take(&pane, false)
        .await
        .expect("the device takes the shell");

    // The paste's first part passes its check and is held before its hand-over.
    let held = record.input.hand_over_pause.arm();
    let writing = tokio::task::spawn_blocking({
        let input = Arc::clone(&record.input);
        move || {
            let part = ShellPastePart {
                paste_id: ClientUuid::new(PASTE.to_owned()).expect("the paste id is a UUID"),
                data: "first part".to_owned(),
                part_index: 0,
                is_last_part: false,
            };
            input.admit_write(pane, ShellWriteInput::Paste(part))
        }
    });
    held.reached.await.expect("the part reaches its hand-over");
    let ending = tokio::task::spawn_blocking({
        let record = Arc::clone(&record);
        move || record.end_output_subscription(subscription_id, TransportId(1))
    });
    // Waited out on the test's own thread, off the runtime's timer, since a worker may block on the
    // lease's lock the held part keeps.
    std::thread::sleep(END_WAIT);
    let has_ended_while_held = ending.is_finished();
    held.release
        .send(())
        .expect("the held part waits for its release");
    writing
        .await
        .expect("the part's thread ends")
        .expect("the part is admitted")
        .answered()
        .await
        .expect("the part is answered");
    ending.await.expect("the pane's end ends");
    tokio::time::timeout(RELEASE_BOUND, async {
        while record.lease.read_holder().await.holder.is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the pane's end releases the hold in time");

    assert!(
        !has_ended_while_held,
        "the pane's end waits for the part checked before it"
    );
    assert!(
        record.input.has_open_paste(),
        "the part's paste stays open for the pane's next subscription"
    );
}
