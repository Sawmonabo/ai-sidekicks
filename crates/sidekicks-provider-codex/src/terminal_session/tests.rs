use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_platforms::short_socket_folder;
use sidekicks_provider::driver::child_records::UnrecordedChildren;
use sidekicks_provider::driver::test_registry::RecordedQueue;
use sidekicks_provider::port::session_message_reading_publisher::SessionMessageReading;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::oneshot;

use super::{
    TERMINAL_RECONNECT_WINDOW, TURN_END_READ_ATTEMPTS, TerminalReadings, publish_turn_end,
};
use crate::service::home::{CodexHomeKind, CodexServiceHome, CodexServiceKind};
use crate::service::registry::{CodexServiceRegistry, OneHome, home_socket_path};
use crate::service::supervisor::test_service::{
    APP_SERVER_STAND_IN, CodexServiceScript, ProgramPerHome, RESUMED_TURN_NAME, STOP_IGNORED_NAME,
    TestCodexProgram, UnheardEvents, bind_test_listener, next_socket_request, script_codex_service,
    send_on_socket, start_scripted_joined_service, start_scripted_terminal_service,
    test_codex_service_dependencies, write_codex_service_script,
};
use crate::service::supervisor::{CodexService, CodexServiceDependencies, CodexServiceSocket};
use crate::session::side_questions::test_copies::accept_copy;
use crate::transport::connection::CODEX_REQUEST_TIMEOUT;
use crate::transport::connection::scripted_service::ScriptedService;

/// The conversation a person typed in a terminal.
const THREAD: &str = "typed-thread";

/// The turn a message opened in it.
const TURN: &str = "turn-1";

/// The message that opened the turn.
const MESSAGE: &str = "message-1";

/// Another message whose turn's end a second wait reads.
const OTHER_MESSAGE: &str = "message-2";

/// The stored turn's reply.
const REPLY: &str = "The checks pass.";

/// How long a test gives the daemon to send a request it must not send.
const QUIET: Duration = Duration::from_millis(200);

/// How long the test waits before it counts a step as stuck.
const DEADLOCK_BOUND: Duration = Duration::from_secs(10);

/// Codex's notice on the stored turn a service of the daemon's own lists.
const STORED_FAILURE: &str = "The model refused the request.";

// What the home's service does while a wait on an unread turn end is open.
#[derive(Debug, Clone, Copy)]
enum ServiceWhileWaiting {
    // Its connection drops and the wait reads before the away state is published.
    DropsBeforeAway,
    // Another service took its home over and it ended.
    Replaced,
    // It is shut down with the daemon.
    ShutDown,
    // Its restarts are spent.
    RestartsSpent,
    // It stays up while the seat a read opened on the turn still in progress loses its connection.
    SeatEndsWhileUp,
    // It stays up while the first read goes unanswered past its deadline.
    ReadTimesOut,
    // It answers the first read with a reply that is no page.
    PageUnparsed,
    // It answers every read of the first round overloaded, and a service of the daemon's own
    // cannot start, so only the retry Codex asks for reads the turn.
    Overloaded,
    // It answers every read of the first round with a reply that is no page, and a service of the
    // daemon's own cannot start, so only the conversation's next status change reads the home's
    // service again.
    StatusChangeOnlyWake,
}

// Kills: a wait that gives up on Codex's own service, which the daemon only joined, at the
// terminal's reconnect window (closed early or read as not reachable while the answer is stored),
// one that asks whether a terminal still holds the conversation before reading its stored turn,
// and one answered with a fixed line instead of the turn's own reply.
#[tokio::test(start_paused = true)]
async fn an_unread_turn_end_past_the_window_is_answered_from_the_stored_turn() {
    let mut scripted = start_scripted_joined_service(None);
    let (recorded, readings) = recorded_readings();
    let registry = CodexServiceRegistry::holding(&scripted);
    let connection = scripted.publish_reconnecting();

    let publishing = publish_unread_turn_end(&registry, &scripted.service, MESSAGE, &readings);
    tokio::task::yield_now().await;
    tokio::time::advance(TERMINAL_RECONNECT_WINDOW * 3).await;
    let while_away = lock(&recorded.readings).clone();
    scripted.publish_up(connection);
    let turn = json!({"id": TURN, "status": "completed", "completedAt": 1_767_000_000});
    answer_turn_list(&mut scripted.script, &turn).await;
    answer_reply(&mut scripted.script, REPLY).await;
    await_publishing(publishing).await;

    assert!(while_away.is_empty(), "the wait stays open: {while_away:?}");
    assert_eq!(
        recorded_turns(&recorded, &scripted.service),
        [SessionMessageReading::Answered {
            message_id: MESSAGE.to_owned(),
            turn_record: TURN.to_owned(),
            answer: Some(REPLY.to_owned()),
        }]
    );
}

// Kills: a failed read in the gap before the away state is published read as not reachable, a
// wait that holds on to a service another took the home over from, a shutdown with the daemon
// answered at all, a service whose restarts are spent left open, asked again or read as anything
// but not reachable with the reopen line, a wait left open on a service that stays up after its
// seat's connection ends, a read times out, a page does not parse or the service stays overloaded
// with no service of the daemon's own to read on, one that reads Codex's overloaded answer as the
// turn's failure, one that polls or never wakes once its reads fail and the conversation's status
// changes, one left open while Codex's own service stays up answering nothing though the stored
// turn has ended, and two waits on one folder each starting a service of the daemon's own.
#[tokio::test(start_paused = true)]
async fn an_unread_turn_end_reads_not_reachable_only_once_the_homes_service_is_down_for_good() {
    let answered = SessionMessageReading::Answered {
        message_id: MESSAGE.to_owned(),
        turn_record: TURN.to_owned(),
        answer: Some(REPLY.to_owned()),
    };
    let not_reachable = SessionMessageReading::NotReachable {
        message_id: MESSAGE.to_owned(),
        reopen: format!("Reopen it in a terminal: codex resume {THREAD}"),
    };
    let stored_failure = SessionMessageReading::Failed {
        message_id: MESSAGE.to_owned(),
        turn_record: TURN.to_owned(),
        notice: STORED_FAILURE.to_owned(),
    };
    let rows = [
        (ServiceWhileWaiting::DropsBeforeAway, vec![answered.clone()]),
        (ServiceWhileWaiting::Replaced, vec![answered.clone()]),
        (ServiceWhileWaiting::ShutDown, Vec::new()),
        (ServiceWhileWaiting::RestartsSpent, vec![not_reachable]),
        (ServiceWhileWaiting::SeatEndsWhileUp, vec![answered.clone()]),
        (ServiceWhileWaiting::ReadTimesOut, vec![answered.clone()]),
        (ServiceWhileWaiting::PageUnparsed, vec![answered.clone()]),
        (ServiceWhileWaiting::Overloaded, vec![answered.clone()]),
        (ServiceWhileWaiting::StatusChangeOnlyWake, vec![answered]),
    ];

    for (row, expected) in rows {
        let readings = read_unread_turn_end(row).await;
        assert_eq!(readings, expected, "{row:?}");
    }
    let (past_silence, launches) = read_past_a_silent_joined_service().await;
    let other_failure = SessionMessageReading::Failed {
        message_id: OTHER_MESSAGE.to_owned(),
        turn_record: TURN.to_owned(),
        notice: STORED_FAILURE.to_owned(),
    };
    assert_eq!(
        past_silence,
        [vec![stored_failure], vec![other_failure]],
        "a joined service up and silent"
    );
    assert_eq!(
        launches, 1,
        "both waits read on one service of the daemon's own"
    );
}

// Answers the conversation's stored turn list with `turn` alone on it, asserting it is the first
// request, asked newest first with no items, so no check that a terminal holds it comes first.
async fn answer_turn_list(script: &mut ScriptedService, turn: &Value) {
    let turns = script.next_sent().await;
    assert_eq!(turns["method"], "thread/turns/list", "{turns}");
    assert_eq!(turns["params"]["threadId"], THREAD);
    assert_eq!(turns["params"]["itemsView"], "notLoaded");
    assert!(turns["params"]["sortDirection"].is_null(), "{turns}");
    script.answer(&turns, &json!({"data": [turn], "nextCursor": null}));
}

// Answers the read of the turn's items, newest first, with its reply `text`.
async fn answer_reply(script: &mut ScriptedService, text: &str) {
    let items = script.next_sent().await;
    assert_eq!(items["method"], "thread/items/list", "{items}");
    assert_eq!(items["params"]["turnId"], TURN);
    assert_eq!(items["params"]["sortDirection"], "desc");
    let reply = json!({"type": "agentMessage", "id": "m-1", "text": text});
    let page = json!({"data": [{"turnId": TURN, "item": reply}], "nextCursor": null});
    script.answer(&items, &page);
}

// The readings a test records, and where a turn's end publishes them.
fn recorded_readings() -> (Arc<RecordedQueue>, TerminalReadings) {
    let recorded = Arc::new(RecordedQueue::default());
    let readings = Arc::new(PortRegistration::new("session message readings"));
    readings
        .register(Arc::clone(&recorded) as _)
        .expect("the readings register once");
    (recorded, readings)
}

// Check the full recovered route before comparing each native turn id.
fn recorded_turns(recorded: &RecordedQueue, service: &CodexService) -> Vec<SessionMessageReading> {
    let mut readings = lock(&recorded.readings).clone();
    for reading in &mut readings {
        if let SessionMessageReading::Answered { turn_record, .. }
        | SessionMessageReading::Failed { turn_record, .. } = reading
        {
            let turn: super::TerminalTurn =
                serde_json::from_str(turn_record).expect("a terminal receipt");
            assert!(turn.belongs_to(
                service.conversation_reference(THREAD),
                &crate::DESCRIPTOR.provider_id()
            ));
            assert_eq!(turn.conversation, THREAD);
            *turn_record = turn.turn;
        }
    }
    readings
}

// Publishes the end of the turn `message` opened, whose seat's connection ended before it did,
// on `followed`, the wait resolving the home's service again in `registry`.
fn publish_unread_turn_end(
    registry: &Arc<CodexServiceRegistry>,
    followed: &Arc<CodexService>,
    message: &str,
    readings: &TerminalReadings,
) -> tokio::task::JoinHandle<()> {
    let (seat_end, ended) = oneshot::channel();
    drop(seat_end);
    tokio::spawn(publish_turn_end(
        Arc::clone(registry),
        Arc::clone(followed),
        THREAD.to_owned(),
        TURN.to_owned(),
        message.to_owned(),
        Some(ended),
        Arc::clone(readings),
    ))
}

// The readings a wait on an unread turn end publishes while the home's service does `row`, the
// stored turn answered with `REPLY` wherever the home's service reads it.
async fn read_unread_turn_end(row: ServiceWhileWaiting) -> Vec<SessionMessageReading> {
    let mut followed = start_scripted_terminal_service();
    let (recorded, readings) = recorded_readings();
    let turn = json!({"id": TURN, "status": "completed", "completedAt": 1_767_000_000});
    // The followed service's connection, set aside, is kept open to the end so the last check
    // reads what it sent.
    let _set_aside = match row {
        ServiceWhileWaiting::DropsBeforeAway => {
            let registry = CodexServiceRegistry::holding(&followed);
            let connection = followed.take_connection();
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            tokio::time::sleep(QUIET).await;
            let in_the_gap = lock(&recorded.readings).clone();
            assert!(in_the_gap.is_empty(), "the wait stays open: {in_the_gap:?}");
            followed.publish_reconnecting();
            followed.publish_up(connection);
            answer_turn_list(&mut followed.script, &turn).await;
            answer_reply(&mut followed.script, REPLY).await;
            await_publishing(publishing).await;
            None
        }
        ServiceWhileWaiting::Replaced => {
            let registry = CodexServiceRegistry::holding(&followed);
            let (replacement, mut script) =
                script_personal_service(&followed.dependencies, CodexServiceKind::Terminal);
            registry.hold(&replacement);
            let set_aside = followed.publish_stopped();
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            answer_turn_list(&mut script, &turn).await;
            answer_reply(&mut script, REPLY).await;
            await_publishing(publishing).await;
            set_aside
        }
        ServiceWhileWaiting::ShutDown => {
            let registry = CodexServiceRegistry::holding(&followed);
            let set_aside = followed.publish_shut_down();
            await_publishing(publish_unread_turn_end(
                &registry,
                &followed.service,
                MESSAGE,
                &readings,
            ))
            .await;
            set_aside
        }
        ServiceWhileWaiting::RestartsSpent => {
            let registry = CodexServiceRegistry::holding(&followed);
            let set_aside = followed.publish_crash_loop();
            await_publishing(publish_unread_turn_end(
                &registry,
                &followed.service,
                MESSAGE,
                &readings,
            ))
            .await;
            set_aside
        }
        ServiceWhileWaiting::SeatEndsWhileUp => {
            let listener = bind_test_listener(followed.service.socket_path())
                .expect("the system binds a socket listener");
            // The seat's socket is a real one, so the clock runs while it is served.
            tokio::time::resume();
            let registry = CodexServiceRegistry::holding(&followed);
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            let running = json!({"id": TURN, "status": "inProgress"});
            answer_turn_list(&mut followed.script, &running).await;
            let mut seat = tokio::time::timeout(DEADLOCK_BOUND, accept_copy(&listener))
                .await
                .expect("a turn still in progress takes a seat");
            let resume = next_socket_request(&mut seat).await;
            assert_eq!(resume["method"], "thread/resume");
            let active = json!({"type": "active", "activeFlags": []});
            let thread = json!({"id": THREAD, "sessionId": "codex-session", "status": active});
            let newest = json!({"data": [running], "nextCursor": null});
            let resumed = json!({"thread": thread, "initialTurnsPage": newest});
            send_on_socket(&mut seat, json!({"id": resume["id"], "result": resumed})).await;
            drop(seat);
            answer_turn_list(&mut followed.script, &turn).await;
            answer_reply(&mut followed.script, REPLY).await;
            await_publishing(publishing).await;
            tokio::time::pause();
            None
        }
        ServiceWhileWaiting::ReadTimesOut => {
            let registry = CodexServiceRegistry::holding(&followed);
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            // Never answered, so its deadline passes on the live connection.
            let _unanswered = followed.next_request("thread/turns/list").await;
            answer_turn_list(&mut followed.script, &turn).await;
            answer_reply(&mut followed.script, REPLY).await;
            await_publishing(publishing).await;
            None
        }
        ServiceWhileWaiting::PageUnparsed => {
            let registry = CodexServiceRegistry::holding(&followed);
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            let listed = followed.next_request("thread/turns/list").await;
            followed.script.answer(&listed, &json!({"data": "no page"}));
            answer_turn_list(&mut followed.script, &turn).await;
            answer_reply(&mut followed.script, REPLY).await;
            await_publishing(publishing).await;
            None
        }
        ServiceWhileWaiting::Overloaded => {
            let registry = CodexServiceRegistry::holding(&followed);
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            let overloaded = json!({"code": -32001, "message": "Server overloaded; retry later."});
            // The retry's wait passes on the paused clock as the next read is awaited.
            for _ in 0..TURN_END_READ_ATTEMPTS {
                let listed = followed.next_request("thread/turns/list").await;
                followed
                    .script
                    .send(&json!({"jsonrpc": "2.0", "id": listed["id"], "error": overloaded}));
            }
            answer_turn_list(&mut followed.script, &turn).await;
            answer_reply(&mut followed.script, REPLY).await;
            await_publishing(publishing).await;
            None
        }
        ServiceWhileWaiting::StatusChangeOnlyWake => {
            let registry = CodexServiceRegistry::holding(&followed);
            let publishing =
                publish_unread_turn_end(&registry, &followed.service, MESSAGE, &readings);
            for _ in 0..TURN_END_READ_ATTEMPTS {
                let listed = followed.next_request("thread/turns/list").await;
                followed.script.answer(&listed, &json!({"data": "no page"}));
            }
            let asked = followed.script.next_sent_within(QUIET).await;
            assert!(asked.is_none(), "the wait sleeps: {asked:?}");
            // The person's next turn starts in their terminal, so the turn waited on has ended.
            let active = json!({"type": "active", "activeFlags": []});
            let change = json!({"threadId": THREAD, "status": active});
            followed.script.send(
                &json!({"jsonrpc": "2.0", "method": "thread/status/changed", "params": change}),
            );
            answer_turn_list(&mut followed.script, &turn).await;
            answer_reply(&mut followed.script, REPLY).await;
            await_publishing(publishing).await;
            None
        }
    };
    let asked = followed.script.next_sent_within(QUIET).await;
    assert!(
        asked.is_none(),
        "nothing more reaches the service: {asked:?}"
    );
    recorded_turns(&recorded, &followed.service)
}

// Both a replacement and a joined service use the personal folder selected by the registry.
fn script_personal_service(
    dependencies: &Arc<CodexServiceDependencies>,
    kind: CodexServiceKind,
) -> (Arc<CodexService>, ScriptedService) {
    let home = CodexServiceHome {
        codex_home: dependencies.personal_home.current(),
        kind: CodexHomeKind::PersonalFolder,
    };
    let socket = home_socket_path(&home.codex_home);
    script_codex_service(
        home,
        CodexServiceSocket {
            path: socket.clone(),
            home_socket: socket,
        },
        kind,
        Arc::clone(dependencies),
    )
}

// The person's own Codex folder under `folder`, with a `codex` there that starts the stand-in,
// whose services list `stored` as the turn of every conversation and, where `is_stop_ignored`,
// ignore the stop until it is forced, and the dependencies its services share.
fn stand_in_folder(
    folder: &Path,
    stored: &Value,
    is_stop_ignored: bool,
) -> (CodexServiceScript, Arc<CodexServiceDependencies>) {
    let script = write_codex_service_script(folder, APP_SERVER_STAND_IN, None);
    let mut environment = vec![(RESUMED_TURN_NAME.to_owned(), stored.to_string())];
    if is_stop_ignored {
        environment.push((STOP_IGNORED_NAME.to_owned(), "1".to_owned()));
    }
    let dependencies = test_codex_service_dependencies(
        folder,
        Arc::new(ProgramPerHome {
            program: TestCodexProgram {
                program: script.path().to_owned(),
                environment,
            },
            records_folder: folder.to_owned(),
        }),
        Arc::new(UnheardEvents),
        Arc::new(UnrecordedChildren),
    );
    std::fs::create_dir_all(dependencies.personal_home.current())
        .expect("the person's folder is made");
    (script, dependencies)
}

// The stored turn, failed with `STORED_FAILURE`, that a service of the daemon's own lists.
fn stored_failed_turn() -> Value {
    json!({"id": TURN, "status": "failed", "error": {"message": STORED_FAILURE},
        "completedAt": 1_767_000_000})
}

// The readings of two waits, on two messages' turn ends, while Codex's own service on the person's
// folder, which the daemon only joined, stays up and answers none of their reads, the stored turn
// listed by a service of the daemon's own the stand-in serves; with how many services of the
// daemon's own started.
async fn read_past_a_silent_joined_service() -> (Vec<Vec<SessionMessageReading>>, usize) {
    let folder = short_socket_folder().expect("a scratch folder is made");
    let (script, dependencies) = stand_in_folder(folder.path(), &stored_failed_turn(), false);
    let (joined, mut joined_script) =
        script_personal_service(&dependencies, CodexServiceKind::Joined);
    let registry = CodexServiceRegistry::holding_service_on(
        &joined,
        dependencies,
        Arc::new(OneHome(joined.home().clone())),
    );
    let waits = [MESSAGE, OTHER_MESSAGE].map(|message| {
        let (recorded, readings) = recorded_readings();
        let publishing = publish_unread_turn_end(&registry, &joined, message, &readings);
        (recorded, publishing)
    });
    for _ in &waits {
        let listed = joined_script.next_sent().await;
        assert_eq!(listed["method"], "thread/turns/list", "{listed}");
    }
    // Both reads' deadlines pass at once, which the joined service reports once.
    tokio::time::advance(CODEX_REQUEST_TIMEOUT).await;
    // The service of the daemon's own is a real process, so the clock runs while it serves.
    tokio::time::resume();
    let mut readings = Vec::new();
    for (recorded, publishing) in waits {
        await_publishing(publishing).await;
        readings.push(recorded_turns(&recorded, &joined));
    }
    let asked = joined_script.next_sent_within(QUIET).await;
    assert!(
        asked.is_none(),
        "nothing more reaches the joined service: {asked:?}"
    );
    let launches = script.launches().read().expect("the launches read");
    (readings, launches.len())
}

// Waits for the publishing task to end.
async fn await_publishing(publishing: tokio::task::JoinHandle<()>) {
    tokio::time::timeout(DEADLOCK_BOUND, publishing)
        .await
        .expect("the wait ends")
        .expect("the publishing task ends");
}
