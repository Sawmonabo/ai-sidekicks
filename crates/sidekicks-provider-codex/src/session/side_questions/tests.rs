use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use interprocess::local_socket::tokio::Listener;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::session_control::{AskSideQuestionParams, SubagentPolicy};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::task::TaskTracker;

use super::test_copies::{COPY_THREAD, COPY_TURN, accept_copy, resting_question};
use super::{CodexSideQuestionStart, CodexSideQuestions, wait_for_side_question_answer};
use crate::permission_level::compose_codex_profile_name;
use crate::service::supervisor::test_service::{
    bind_test_listener, next_socket_request, send_on_socket,
};
use crate::session::test_fixture::TestCodexSession;
use crate::session::test_fixture::messages::answer_personal_permissions_reads;

mod session_ask;

/// How long the test waits for the copy to be served and let go.
const SERVE_WAIT: Duration = Duration::from_secs(10);

/// The reply the service holds while the copy's session closes.
enum HeldReply {
    /// The fork's: the copy has no turn yet.
    Fork,
    /// The turn's start: Codex starts the turn whatever the close.
    TurnStart,
}

// Killed by entering the resting copy only once its fork answered: the close would miss it, and
// the copy would start its turn on a connection kept open; and by a close that drops the copy's
// turn start in flight, which leaves the turn running with no interrupt.
#[rstest]
#[case::during_its_fork(HeldReply::Fork, json!([]))]
#[case::during_its_turn_start(
    HeldReply::TurnStart,
    json!([{
        "method": "turn/interrupt",
        "params": {"threadId": COPY_THREAD, "turnId": COPY_TURN},
    }]),
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_resting_copy_whose_session_closes_while_it_opens_leaves_no_turn_running(
    #[case] held: HeldReply,
    #[case] sent_after: Value,
) {
    let mut session = TestCodexSession::start().await;
    let Some(listener) = bind_test_listener(session.scripted.service.socket_path()) else {
        return;
    };
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let establishment = session.establishment(folder.path());
    let tasks = TaskTracker::new();
    let side_questions = CodexSideQuestions::new(Arc::clone(&session.engine) as _, tasks.clone());
    let session_id = session.task.record.session_id;
    let params = resting_question(session_id, Path::new("/"));
    let (reached, held_came) = oneshot::channel();
    let (release, released) = oneshot::channel();
    let is_start_held = matches!(held, HeldReply::TurnStart);
    let served = tokio::spawn(serve_held_reply(listener, held, reached, released));

    let (asked, (), ()) = tokio::time::timeout(SERVE_WAIT, async {
        tokio::join!(
            side_questions.ask_at_rest(
                &establishment,
                &params,
                tokio_util::sync::CancellationToken::new(),
                Arc::new(PortRegistration::new("usage")),
                Arc::clone(&session.task.pricing),
            ),
            answer_personal_permissions_reads(&mut session.scripted.script),
            async {
                held_came.await.expect("the service took the held request");
                side_questions.forget_session(session_id).await;
                if is_start_held {
                    release.send(()).expect("the service waits for the release");
                }
            },
        )
    })
    .await
    .expect("the ask ends once its copy is let go");
    wait_for_side_question_answer(asked.expect("a copy let go before its turn asks nothing more"))
        .await
        .expect("a copy let go delivers nothing");
    let later = tokio::time::timeout(SERVE_WAIT, served)
        .await
        .expect("the daemon lets the copy's connection go")
        .expect("the service served the copy");
    tasks.close();
    tokio::time::timeout(SERVE_WAIT, tasks.wait())
        .await
        .expect("no copy's task is left");

    assert_eq!(Value::from(later), sent_after);
    assert!(lock(&side_questions.copy_stops).copies.is_empty());
}

// Killed by entering the live copy only once its fork answered: the close would miss it, and the
// copy would start its turn on the session's service.
#[tokio::test]
async fn a_live_copy_whose_session_closes_during_its_fork_starts_no_turn() {
    let mut session = TestCodexSession::start().await;
    session.task.record.thread_settings.subagent_policy = Some(SubagentPolicy::from_helper_limit(
        SafeInt::new(2),
        None,
        Vec::new(),
    ));
    let tasks = TaskTracker::new();
    let side_questions = CodexSideQuestions::new(Arc::clone(&session.engine) as _, tasks.clone());
    let session_id = session.task.record.session_id;
    let params = AskSideQuestionParams {
        resume: None,
        ..resting_question(session_id, Path::new("/"))
    };
    let profile = compose_codex_profile_name(
        PermissionLevel::Readonly,
        &session.task.record.thread_settings.profile_folders,
    );
    let services = &session.task.calls.forks.services;
    let script = &mut session.scripted.script;

    let (asked, ()) = tokio::time::timeout(SERVE_WAIT, async {
        tokio::join!(
            side_questions.ask(
                &session.task.record,
                services,
                &params,
                tokio_util::sync::CancellationToken::new(),
            ),
            async {
                answer_personal_permissions_reads(script).await;
                let read = script.next_sent().await;
                assert_eq!(read["method"], "config/read");
                script.answer(&read, &json!({"config": {}, "origins": {}}));
                let fork = script.next_sent().await;
                assert_eq!(fork["method"], "thread/fork");
                assert_ne!(fork["params"]["permissions"], profile);
                assert_eq!(
                    fork["params"]["config"]["features.multi_agent_v2"],
                    json!({"enabled": true, "max_concurrent_threads_per_session": 3})
                );
                side_questions.forget_session(session_id).await;
                script.answer(
                    &fork,
                    &json!({
                        "thread": {"id": COPY_THREAD, "sessionId": "codex-session"},
                        "activePermissionProfile": {"id": fork["params"]["permissions"]},
                    }),
                );
                let unsubscribe = script.next_sent().await;
                assert_eq!(unsubscribe["method"], "thread/unsubscribe");
                assert_eq!(unsubscribe["params"]["threadId"], COPY_THREAD);
                script.answer(&unsubscribe, &json!({}));
            }
        )
    })
    .await
    .expect("the ask ends once its copy is let go");
    let CodexSideQuestionStart::Started(answer) =
        asked.expect("a copy let go before its turn asks nothing more")
    else {
        panic!("no account switch is pending");
    };
    wait_for_side_question_answer(answer)
        .await
        .expect("a copy let go delivers nothing");

    assert!(
        side_questions.lock().is_empty(),
        "the copy was never entered"
    );
    assert!(lock(&side_questions.copy_stops).copies.is_empty());
    assert!(
        script.sent.try_recv().is_err(),
        "the daemon sent nothing more"
    );
}

// Serves the copy's connection as Codex up to the reply `held` names, telling `reached` once its
// request came; a held fork is never answered, a held start is answered once `release` fires.
// Answers each request the daemon sent after the held one, as its method and params, once it let
// the connection go; an interrupt among them is answered.
async fn serve_held_reply(
    listener: Listener,
    held: HeldReply,
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
) -> Vec<Value> {
    let mut socket = accept_copy(&listener).await;
    let read = next_socket_request(&mut socket).await;
    assert_eq!(read["method"], "config/read");
    send_on_socket(
        &mut socket,
        json!({"id": read["id"], "result": {"config": {}, "origins": {}}}),
    )
    .await;
    let fork = next_socket_request(&mut socket).await;
    assert_eq!(fork["method"], "thread/fork");
    if let HeldReply::TurnStart = held {
        send_on_socket(
            &mut socket,
            json!({"id": fork["id"], "result": {
                "thread": {"id": COPY_THREAD, "sessionId": "codex-session"},
                "activePermissionProfile": {"id": fork["params"]["permissions"]},
            }}),
        )
        .await;
        let turn = next_socket_request(&mut socket).await;
        assert_eq!(turn["method"], "turn/start");
        reached
            .send(())
            .expect("the test waits for the turn's start");
        release.await.expect("the test releases the turn's start");
        send_on_socket(
            &mut socket,
            json!({"id": turn["id"], "result": {"turn": {"id": COPY_TURN, "items": [],
                "status": "inProgress"}}}),
        )
        .await;
    } else {
        reached.send(()).expect("the test waits for the fork");
    }
    let mut later = Vec::new();
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).expect("the daemon sends JSON");
        if request["method"] == "turn/interrupt" {
            send_on_socket(&mut socket, json!({"id": request["id"], "result": {}})).await;
        }
        later.push(json!({"method": request["method"], "params": request["params"]}));
    }
    later
}
