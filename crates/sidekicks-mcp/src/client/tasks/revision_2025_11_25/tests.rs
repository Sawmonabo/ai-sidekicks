use serde_json::json;
use sidekicks_provider::port::question::QuestionPort as _;
use tokio::time::{Duration, timeout};

use crate::client::tasks::McpToolCallEnd;
use crate::client::test_server::{
    CountingSink, Reply, Responder, board_accepted, board_answer, board_form,
    call_tool_as_dispatched, contact, method_not_found, open_test_server, test_client, text_result,
    track_call, v1_initialize_result, v1_status_reply, v1_task,
};

/// A 2025-11-25 server whose `track` tool runs only as a task `task-1`, answering `tasks/get`
/// through `poll_reply` with the poll's number and `tasks/result` through `result_reply`.
fn task_server(
    mut poll_reply: impl FnMut(usize) -> Reply + Send + 'static,
    mut result_reply: impl FnMut() -> Reply + Send + 'static,
) -> Responder {
    let mut polls = 0;
    Box::new(move |method, _params| match method {
        "initialize" => Reply::Answer(json!({ "result": v1_initialize_result() })),
        "tools/list" => Reply::Answer(json!({ "result": { "tools": [{
            "name": "track",
            "inputSchema": { "type": "object" },
            "execution": { "taskSupport": "required" },
        }] } })),
        "tools/call" => Reply::Answer(json!({ "result": { "task": v1_task("working") } })),
        "tasks/get" => {
            polls += 1;
            poll_reply(polls)
        }
        "tasks/result" => result_reply(),
        "tasks/cancel" => Reply::Answer(json!({ "result": v1_task("cancelled") })),
        _ => method_not_found(),
    })
}

/// A 2025-11-25 task whose second poll waits on input, which its `tasks/result` asks for.
fn asking_task_server() -> Responder {
    task_server(
        |poll| match poll {
            1 => v1_status_reply("working"),
            _ => v1_status_reply("input_required"),
        },
        || {
            let mut params = board_form();
            params["_meta"] = json!({
                "io.modelcontextprotocol/related-task": { "taskId": "task-1" },
            });
            Reply::AskFirst {
                request: json!({ "method": "elicitation/create", "params": params }),
                then: json!({ "result": text_result("tracked") }),
            }
        },
    )
}

// Mutation: in `tasks.rs`'s `watch_key`, leave out the session; the second watch then
// replaces the first and one session's question goes out under the other's run.
#[tokio::test(start_paused = true)]
async fn two_sessions_whose_servers_mint_the_same_task_id_each_ask_their_own_question() {
    let (client, card) = test_client();
    let (first, first_server) = open_test_server(&client, asking_task_server()).await;
    let (second, second_server) = open_test_server(&client, asking_task_server()).await;
    let (first_call, second_call) = (track_call(), track_call());
    let expected = [
        (first_server.session_id, first_call.run_id),
        (second_server.session_id, second_call.run_id),
    ];
    let (first_sink, second_sink) = (
        CountingSink::new(&first_server),
        CountingSink::new(&second_server),
    );
    let (first_contact, second_contact) = (contact(), contact());
    let person = async {
        let one = card.answer_open(board_answer()).await;
        let other = card.answer_open(board_answer()).await;
        [one, other]
    };

    let (first_end, second_end, questions) = tokio::join!(
        call_tool_as_dispatched(&first, first_call, &first_sink, &first_contact),
        call_tool_as_dispatched(&second, second_call, &second_sink, &second_contact),
        person,
    );

    assert!(matches!(
        first_end.expect("the first call ends"),
        McpToolCallEnd::Answered { .. }
    ));
    assert!(matches!(
        second_end.expect("the second call ends"),
        McpToolCallEnd::Answered { .. }
    ));
    let mut asked: Vec<_> = questions
        .iter()
        .map(|question| (question.session_id, question.run_id))
        .collect();
    asked.sort_by_key(|(session_id, _)| *session_id == expected[1].0);
    assert_eq!(
        asked, expected,
        "each question carries its own session's run"
    );
    for server in [&first_server, &second_server] {
        assert_eq!(
            server.answer_to("server-1").expect("the client answered")["result"],
            board_accepted()
        );
    }
}

// Mutation: in `poll.rs`'s `follow_task`, poll at once when woken instead of waiting out
// `MIN_POLL_INTERVAL` from the last poll.
#[tokio::test(start_paused = true)]
async fn a_server_flooding_status_notifications_is_polled_no_more_often_than_250_ms() {
    let (client, _card) = test_client();
    let (connection, server) = open_test_server(
        &client,
        task_server(
            |poll| match poll {
                1..=4 => v1_status_reply("working"),
                _ => v1_status_reply("completed"),
            },
            || Reply::Answer(json!({ "result": text_result("tracked") })),
        ),
    )
    .await;
    let sink = CountingSink::new(&server);
    let contact = contact();
    let status = json!({
        "jsonrpc": "2.0",
        "method": "notifications/tasks/status",
        "params": { "taskId": "task-1", "status": "working" },
    })
    .to_string();
    let flood = async {
        loop {
            if server.unasked.send(status.clone()).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    let call = timeout(
        Duration::from_secs(60),
        call_tool_as_dispatched(&connection, track_call(), &sink, &contact),
    );
    let end = tokio::select! {
        end = call => end,
        () = flood => panic!("the server stopped"),
    };

    assert!(matches!(
        end.expect("the call ends").expect("the call ends"),
        McpToolCallEnd::Answered { .. }
    ));
    let polls = server.requests("tasks/get");
    assert_eq!(polls.len(), 5);
    for pair in polls.windows(2) {
        let gap = pair[1].0 - pair[0].0;
        assert!(
            gap >= Duration::from_millis(250) && gap < Duration::from_secs(5),
            "a woken poll waits 250 ms from the last, not {gap:?}"
        );
    }
}
