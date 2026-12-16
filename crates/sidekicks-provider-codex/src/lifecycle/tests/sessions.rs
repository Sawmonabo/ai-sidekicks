//! A live session's close, the daemon's stop, an in-place resume that failed and the read of a
//! service its crash loop left down, through the driver.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::daemon_stop::DaemonStopIntent;
use sidekicks_provider::driver::session_control::{CloseSessionParams, SessionCloseCause};
use sidekicks_provider::driver::test_registry::{new_run_id, new_session_id};
use tokio::time::Instant;

use super::{LiveCodexSession, TEST_TURN, answer_stopping_request};
use crate::run::start::CODEX_TURN_START_TIMEOUT;
use crate::run::start::record::CodexTurnRequest;
use crate::run::turn_end_waiters::CodexTurnEndDeadline;
use crate::session::errors::CodexError;
use crate::session::inbound::codex_session_inbound;
use crate::session::slots::no_live_session_refusal;
use crate::session::state::CodexTurnMessage;
use crate::session::test_fixture::TEST_THREAD;
use crate::session::test_fixture::messages::{turn_completed, turn_reply};

/// How long a close may take before the test counts it as stuck.
const CLOSE_BOUND: Duration = Duration::from_secs(10);

// Real time under a timeout, as above. Killed by dropping the interrupt from `close_session` and
// by sending it after the let-go: the turn Codex names once the close began would run on.
#[tokio::test]
async fn a_close_interrupts_a_turn_whose_start_codex_answers_after_the_close_began() {
    let session = LiveCodexSession::idle().await;
    let LiveCodexSession {
        driver,
        session_id,
        run_id,
        binding_id,
        mut scripted,
        ..
    } = session;
    let parts = Arc::clone(driver.parts().expect("the driver composes"));
    let inbound = parts
        .slots
        .require_live(session_id)
        .expect("the session is live");
    let withdrawn = Arc::new(AtomicBool::new(false));
    let start = tokio::spawn({
        let parts = Arc::clone(&parts);
        let withdrawn = Arc::clone(&withdrawn);
        async move {
            let deadline = CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT);
            parts
                .run_start
                .start_turn(
                    &inbound,
                    run_id,
                    binding_id,
                    turn_request(),
                    Some(withdrawn),
                    &deadline,
                )
                .await
        }
    });
    let turn_start = scripted
        .script
        .next_sent_within(CLOSE_BOUND)
        .await
        .expect("the run's turn start is sent");
    assert_eq!(turn_start["method"], "turn/start");

    let close = driver.close_session(CloseSessionParams {
        session_id,
        cause: SessionCloseCause::Person,
    });
    tokio::pin!(close);
    // Codex names the turn once the close withdrew the start; nothing announces the withdrawal
    // but the start's own flag, so the test yields until the close set it.
    let named = async {
        while !withdrawn.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    };
    tokio::pin!(named);
    let mut is_named = false;
    let mut methods = Vec::new();
    let deadline = tokio::time::sleep(CLOSE_BOUND);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => panic!("the close ends within its bound"),
            () = &mut named, if !is_named => {
                is_named = true;
                scripted.script.answer(&turn_start, &turn_reply("turn-2"));
            }
            closed = &mut close => {
                closed.expect("the session closes");
                break;
            }
            sent = scripted.script.next_sent() => {
                answer_stopping_request(&scripted.script, &sent);
                methods.push(sent);
            }
        }
    }

    assert_interrupted_before_let_go(&methods, "turn-2");
    assert!(
        matches!(
            start.await.expect("the start's task ends"),
            Err(CodexError::TurnWithdrawn { .. })
        ),
        "the close withdrew the start before Codex named its turn"
    );
}

// Real time under a timeout, as above. A turn start the close's interrupt has been answered for,
// sent before the close claims the slot, its turn's end still on its way. Killed by leaving the
// close's mark unread where the record takes a turn's start: the start would wait for the stopped
// turn, then send `turn/start` on a conversation the close lets go, which Codex would run on.
#[tokio::test]
async fn a_turn_start_after_the_close_s_interrupt_is_refused_and_starts_no_turn() {
    let LiveCodexSession {
        driver,
        session_id,
        binding_id,
        mut scripted,
        ..
    } = LiveCodexSession::start(&[]).await;
    let parts = Arc::clone(driver.parts().expect("the driver composes"));
    let inbound = parts
        .slots
        .require_live(session_id)
        .expect("the session is live");

    let close = driver.close_session(CloseSessionParams {
        session_id,
        cause: SessionCloseCause::Person,
    });
    tokio::pin!(close);
    let mut refused = None;
    let mut methods = Vec::new();
    let deadline = tokio::time::sleep(CLOSE_BOUND);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => panic!("the close ends within its bound"),
            closed = &mut close => {
                closed.expect("the session closes");
                break;
            }
            sent = scripted.script.next_sent() => {
                if sent["method"] == "turn/interrupt" {
                    scripted.script.answer(&sent, &json!({}));
                    let deadline = CodexTurnEndDeadline::new(CODEX_TURN_START_TIMEOUT);
                    let start = parts.run_start.start_turn(
                        &inbound,
                        new_run_id(),
                        binding_id.clone(),
                        turn_request(),
                        None,
                        &deadline,
                    );
                    refused = Some(
                        tokio::time::timeout(CLOSE_BOUND, start)
                            .await
                            .expect("the start is answered before the interrupted turn ends"),
                    );
                    scripted
                        .script
                        .send(&turn_completed(TEST_THREAD, TEST_TURN, "interrupted"));
                } else {
                    answer_stopping_request(&scripted.script, &sent);
                }
                methods.push(sent);
            }
        }
    }

    let refusal = refused
        .expect("the close interrupted the turn")
        .expect_err("the closing session refuses the start");
    assert_eq!(
        refusal.to_string(),
        no_live_session_refusal(session_id).to_string()
    );
    assert_interrupted_before_let_go(&methods, TEST_TURN);
    assert!(
        !methods.iter().any(|sent| sent["method"] == "turn/start"),
        "no turn started on the closing session"
    );
}

// Real time under a timeout, as above. Killed by dropping the refusal's read from
// `claim_establishing`, by letting go only the sessions that held a record when the stop began,
// and by interrupting turns on the stop: a create after the stop began would install a record no
// one lets go, one claimed before it would keep its record, and the turn a later daemon resumes
// would be stopped.
#[tokio::test]
async fn the_daemons_stop_refuses_a_create_and_lets_go_one_claimed_before_it_without_interrupts() {
    let LiveCodexSession {
        driver,
        session_id,
        mut scripted,
        ..
    } = LiveCodexSession::start(&[]).await;
    let parts = Arc::clone(driver.parts().expect("the driver composes"));
    let claimed_before = new_session_id();
    let create = parts
        .slots
        .claim_establishing(claimed_before)
        .await
        .expect("a create claims a free slot before the stop");

    let shutdown = driver.shutdown(DaemonStopIntent::Restart, Instant::now() + CLOSE_BOUND);
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        () = &mut shutdown => panic!("the stop waits for the create claimed before it"),
        () = std::future::ready(()) => {}
    }
    assert!(matches!(
        parts.slots.claim_establishing(new_session_id()).await,
        Err(CodexError::SessionClosed { .. })
    ));
    // The create's record, whose task has already ended.
    create.install(codex_session_inbound(claimed_before).0);
    drop(create);
    let mut methods = Vec::new();
    let deadline = tokio::time::sleep(CLOSE_BOUND);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => panic!("the stop ends within its bound"),
            () = &mut shutdown => break,
            sent = scripted.script.next_sent() => {
                answer_stopping_request(&scripted.script, &sent);
                methods.push(sent["method"].clone());
            }
        }
    }

    assert!(methods.contains(&json!("thread/unsubscribe")));
    assert!(!methods.contains(&json!("turn/interrupt")));
    for session_id in [session_id, claimed_before] {
        assert!(
            parts.slots.require_live(session_id).is_err(),
            "the stop let the record go"
        );
    }
}

// Real time under a timeout, as above. Killed by leaving the kept instruction files and folder in
// place at the close, where a later session's memory read would list the closed one's.
#[tokio::test]
async fn a_close_drops_the_sessions_kept_paths() {
    let LiveCodexSession {
        driver,
        session_id,
        mut scripted,
        ..
    } = LiveCodexSession::idle().await;
    let was_kept = driver.sessions.views.thread_paths(session_id).is_some();

    let close = driver.close_session(CloseSessionParams {
        session_id,
        cause: SessionCloseCause::Person,
    });
    tokio::pin!(close);
    let deadline = tokio::time::sleep(CLOSE_BOUND);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => panic!("the close ends within its bound"),
            closed = &mut close => {
                closed.expect("the session closes");
                break;
            }
            sent = scripted.script.next_sent() => answer_stopping_request(&scripted.script, &sent),
        }
    }

    assert!(was_kept, "the live session's paths were kept");
    assert_eq!(driver.sessions.views.thread_paths(session_id), None);
}

// That `turn_id` was interrupted once, before the conversation was unsubscribed.
// A live session whose service its crash loop left down reads stopped after the loop, the read a
// send takes to start the provider again before it writes its message. Killed by a crash loop
// read as plain `Down`, which no send starts again, and by a live session read as stopped.
#[tokio::test]
async fn a_session_on_a_crash_looped_service_reads_stopped_after_the_loop() {
    let session = LiveCodexSession::idle().await;
    assert_eq!(
        session.driver.session_process_state(session.session_id),
        SessionProcessState::Live
    );

    let _set_aside = session.scripted.publish_crash_loop();

    assert_eq!(
        session.driver.session_process_state(session.session_id),
        SessionProcessState::StoppedAfterCrashLoop
    );
}

fn assert_interrupted_before_let_go(methods: &[Value], turn_id: &str) {
    let position = |method: &str| methods.iter().position(|sent| sent["method"] == method);
    let interrupt = position("turn/interrupt").expect("the close interrupts the turn");
    let unsubscribe = position("thread/unsubscribe").expect("the close lets the conversation go");
    assert!(
        interrupt < unsubscribe,
        "the interrupt goes before the let-go"
    );
    assert_eq!(methods[interrupt]["params"]["turnId"], turn_id);
    assert_eq!(
        methods
            .iter()
            .filter(|sent| sent["method"] == "turn/interrupt")
            .count(),
        1
    );
}

/// A one-message turn.
pub(super) fn turn_request() -> CodexTurnRequest {
    CodexTurnRequest {
        messages: vec![CodexTurnMessage {
            text: "Go on.".to_owned(),
            skills: Vec::new(),
            attachments: Vec::new(),
        }],
        client_message_ids: vec!["message-1".to_owned()],
        model: None,
        larger_window: None,
        effort: None,
        output_speed: None,
        output_speed_for_turn: None,
        output_schema: None,
        level: Some(PermissionLevel::Ask),
    }
}
