//! A session's process restarted or gone: a restart its provider cannot take is refused before its
//! driver, a process gone with no restart pending is forgotten, a send's start after a crash loop
//! restarts it or is refused naming its provider, and the start's settle of the calls a session
//! held in the background leaves one this daemon opened to its process.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rstest::rstest;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_session::run::stored_leg::read_lead_leg;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;

use super::{Opening, READ_STATEMENT_CAPACITY};
// A process gone with no restart pending is forgotten, so the next admission resumes the session
// again; one its driver brings back keeps its opening. Killed by a process gone that is not
// forgotten (the second open resumes nothing), and by forgetting a process the driver restarts.
#[rstest]
#[case::down(SessionProcessState::Down, 2)]
#[case::restarting(SessionProcessState::Restarting, 1)]
#[tokio::test]
async fn a_gone_process_is_forgotten_only_with_no_restart_pending(
    #[case] state: SessionProcessState,
    #[case] expected_resumes: usize,
) {
    let resumes = Arc::new(AtomicUsize::new(0));
    let opening = Opening::new(
        Box::new({
            let resumes = Arc::clone(&resumes);
            move |_| {
                resumes.fetch_add(1, Ordering::SeqCst);
            }
        }),
        Box::new(|| {}),
        |driver, _| {
            driver.expect_session_process_state().return_const(state);
        },
    )
    .await;
    opening
        .sessions
        .open(opening.session_id, opening.run_id, None)
        .await
        .expect("the conversation resumes");

    opening
        .sessions
        .forget_gone_process(opening.session_id)
        .await
        .expect("the driver answers");
    opening
        .sessions
        .open(opening.session_id, opening.run_id, None)
        .await
        .expect("the session opens again");

    assert_eq!(resumes.load(Ordering::SeqCst), expected_resumes);
}

// The start's settle of the calls a session held in the background skips a session this daemon
// already opened, whose process's resume rebuilt its calls: it answers at once and its driver is
// not asked, which the mock, holding no expectation of the settle, would refuse. Killed by the
// opened check removed (the driver is asked to settle).
#[tokio::test]
async fn a_session_this_daemon_opened_keeps_its_held_calls_for_its_process() {
    let opening = Opening::new(Box::new(|_| {}), Box::new(|| {}), |_, _| {}).await;
    opening
        .sessions
        .open(opening.session_id, opening.run_id, None)
        .await
        .expect("the conversation resumes");

    opening
        .sessions
        .settle_held_tool_calls(opening.session_id, false)
        .await
        .expect("the settle answers");
}

// The start a send makes after a crash loop: a session its driver reads stopped is restarted, a
// failed start the driver still reads stopped after the loop is refused `provider.process.ended`
// naming the provider, one the driver no longer reads so answers as its own failure, and the next
// start that brings it back answers, while a session merely down is left to its admission. Killed
// by a check that restarts a down session, by one that restarts nothing, by a process end answered
// with any other code or without its provider, and by every failure read as a process end.
#[tokio::test]
async fn the_start_after_a_crash_loop_restarts_its_provider_or_is_refused_naming_it() {
    let resumes = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(Mutex::new(SessionProcessState::Down));
    // Once set, a resume leaves the session merely down, as a start that failed for a reason other
    // than its process ending.
    let is_loop_cleared = Arc::new(AtomicBool::new(false));
    let opening = Opening::new(
        Box::new({
            let (resumes, state) = (Arc::clone(&resumes), Arc::clone(&state));
            let is_loop_cleared = Arc::clone(&is_loop_cleared);
            move |_| {
                resumes.fetch_add(1, Ordering::SeqCst);
                if is_loop_cleared.load(Ordering::SeqCst) {
                    *lock(&state) = SessionProcessState::Down;
                }
            }
        }),
        Box::new(|| {}),
        {
            let state = Arc::clone(&state);
            move |driver, _| {
                driver
                    .expect_session_process_state()
                    .returning(move |_| *lock(&state));
            }
        },
    )
    .await;
    let session_id = opening.session_id;
    let pool = DatabaseReadPool::new(opening.database.path(), READ_STATEMENT_CAPACITY);
    let leg = read_lead_leg(
        &pool,
        opening.sessions.deps.read_damaged_from_sequence.as_ref(),
        session_id,
        None,
    )
    .await
    .expect("the leg reads")
    .expect("the session has a leg");
    let provider = leg.provider_name;
    let driver = opening
        .sessions
        .deps
        .providers
        .lookup(&provider)
        .expect("the provider has a driver");
    let restart = || {
        opening.sessions.restart_after_crash_loop(
            session_id,
            &provider,
            &leg.spawn_config.provider_account_id,
            driver.as_ref(),
        )
    };

    restart().await.expect("a session merely down answers");
    assert_eq!(resumes.load(Ordering::SeqCst), 0);

    *lock(&state) = SessionProcessState::StoppedAfterCrashLoop;
    opening.is_refused.store(true, Ordering::SeqCst);
    let ended = restart()
        .await
        .expect_err("the start whose process ended again is refused");
    let HandlerError::Refused(refusal) = HandlerError::from(ended) else {
        panic!("the ended start is a refusal");
    };
    assert_eq!(refusal.code, RefusalCode::ProviderProcessEnded);
    assert_eq!(
        refusal
            .detail
            .as_deref()
            .and_then(|fields| fields.get("provider")),
        Some(&serde_json::json!(provider.as_str()))
    );

    is_loop_cleared.store(true, Ordering::SeqCst);
    let refused = restart()
        .await
        .expect_err("the refused resume fails the start");
    assert!(
        !matches!(
            HandlerError::from(refused),
            HandlerError::Refused(ref refusal) if refusal.code == RefusalCode::ProviderProcessEnded
        ),
        "a refused resume is not read as a process end"
    );

    is_loop_cleared.store(false, Ordering::SeqCst);
    *lock(&state) = SessionProcessState::StoppedAfterCrashLoop;
    opening.is_refused.store(false, Ordering::SeqCst);
    restart().await.expect("the start brings the process back");
    assert_eq!(resumes.load(Ordering::SeqCst), 3);
}
