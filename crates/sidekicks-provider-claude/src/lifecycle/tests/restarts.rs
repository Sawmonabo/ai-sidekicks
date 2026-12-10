use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sidekicks_provider::driver::contract::params_and_results::SessionProcessState;
use sidekicks_provider::driver::session_control::DriverResumeResult;
use sidekicks_provider::port::run_host::test_host::RecordedDelivery;

use super::{RESTART_START_PASSED, RESTART_WAITS_PASSED};
use crate::session::scripted::channel::ScriptedChannel;
use crate::session::scripted::daemon_services::PortCall;
use crate::session::scripted::driver::{ScriptedDriver, resume_params};
use crate::session::scripted::{await_within_wall_clock, settle};

// Killed by restarting past a full crash window: the fifth exit inside it reports the loop and
// starts nothing.
#[tokio::test(start_paused = true)]
async fn a_full_crash_window_reports_the_loop_and_restarts_nothing() {
    let fixture = ScriptedDriver::new();
    let session_id = fixture.create(&Arc::new(ScriptedChannel::default())).await;
    let mut current = fixture.next_start().await;
    for _ in 0..4 {
        fixture
            .starts
            .script_session(Arc::new(ScriptedChannel::default()));
        ScriptedDriver::exit(&current);
        current = fixture.next_start().await;
    }
    let reported = fixture.relaunches.reported(4).await;
    fixture
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));

    // The exit cleans up a real socket before reporting the loop.
    tokio::time::resume();
    ScriptedDriver::exit(&current);
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture.engine.wait_until(|_| {
            fixture
                .engine
                .deliveries()
                .iter()
                .any(|delivery| is_notice_of(delivery, "providerCrashLoop"))
                .then_some(())
        }),
    )
    .await
    .expect("the crash loop is reported");
    tokio::time::pause();
    tokio::time::sleep(RESTART_WAITS_PASSED).await;
    let started = await_within_wall_clock(RESTART_START_PASSED, fixture.starts.wait_for_starts(1));

    assert!(started.await.is_none(), "a restart started a process");
    assert!(fixture.starts.take_started().is_empty());
    assert_eq!(reported.len(), 4);
    assert!(
        reported.iter().all(
            |(reported_session, binding)| *reported_session == session_id && binding.is_some()
        )
    );
    // Each relaunch resumed under the binding it had opened first.
    let opened: Vec<_> = fixture
        .relaunches
        .opened()
        .into_iter()
        .map(|(opened_session, binding)| (opened_session, Some(binding)))
        .collect();
    assert_eq!(opened, reported);
    let notices = fixture
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| is_notice_of(delivery, "providerCrashLoop"))
        .count();
    assert_eq!(notices, 1);
}

// After a crash loop the session reads as stopped until a restart, the one the next send makes,
// brings it back: a start whose process ended before it answered leaves it stopped and tells
// nothing, and the one that brings the process back tells it once. Killed by a loop read as plain
// `Down` (no send would start it), by a process end that clears the loop's mark, and by a restart
// that posts no `providerRestarted` or posts it twice.
#[tokio::test(start_paused = true)]
async fn the_restart_after_a_crash_loop_brings_the_process_back_and_says_so_once() {
    let fixture = ScriptedDriver::new();
    let session_id = fixture.create(&Arc::new(ScriptedChannel::default())).await;
    let mut current = fixture.next_start().await;
    for _ in 0..4 {
        fixture
            .starts
            .script_session(Arc::new(ScriptedChannel::default()));
        ScriptedDriver::exit(&current);
        current = fixture.next_start().await;
    }
    fixture.relaunches.reported(4).await;
    tokio::time::resume();
    ScriptedDriver::exit(&current);
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture.engine.wait_until(|_| {
            fixture
                .engine
                .deliveries()
                .iter()
                .any(|delivery| is_notice_of(delivery, "providerCrashLoop"))
                .then_some(())
        }),
    )
    .await
    .expect("the crash loop is reported");
    tokio::time::pause();
    assert_eq!(
        fixture.driver.session_process_state(session_id),
        SessionProcessState::StoppedAfterCrashLoop
    );

    fixture.starts.script_session_ended_at_start();
    let failed = fixture
        .driver
        .restart_session(resume_params(session_id))
        .await;
    settle().await;
    assert!(!matches!(failed, Ok(DriverResumeResult::Resumed { .. })));
    assert_eq!(
        fixture.driver.session_process_state(session_id),
        SessionProcessState::StoppedAfterCrashLoop
    );

    fixture
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));
    let answer = fixture
        .driver
        .restart_session(resume_params(session_id))
        .await
        .expect("the restart answers");
    settle().await;

    assert!(matches!(answer, DriverResumeResult::Resumed { .. }));
    assert_eq!(
        fixture.driver.session_process_state(session_id),
        SessionProcessState::Live
    );
    let restarted = fixture
        .engine
        .deliveries()
        .into_iter()
        .filter(|delivery| is_notice_of(delivery, "providerRestarted"))
        .count();
    assert_eq!(restarted, 1);
}

// Whether `delivery` is the session's notice of `kind`.
fn is_notice_of(delivery: &RecordedDelivery, kind: &str) -> bool {
    delivery.kind == "sessionNotice"
        && delivery
            .payload
            .as_ref()
            .is_some_and(|notice| notice["kind"] == kind)
}

// Killed by a restart whose record is refused leaving the process it started running: that process
// is retired and the queue told it is gone, after the exit that started the restart told it once.
#[tokio::test(start_paused = true)]
async fn a_restart_whose_record_is_refused_retires_its_process() {
    let fixture = ScriptedDriver::new();
    fixture
        .services
        .ports
        .process_gone
        .register(Arc::clone(&fixture.ports) as _)
        .expect("the process-gone intake registers once");
    let session_id = fixture.create(&Arc::new(ScriptedChannel::default())).await;
    let first = fixture.next_start().await;
    fixture
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));
    fixture
        .relaunches
        .is_relaunch_refused
        .store(true, Ordering::SeqCst);

    ScriptedDriver::exit(&first);
    fixture.next_start().await;
    fixture.relaunches.reported(1).await;
    settle().await;

    let gone = fixture
        .ports
        .calls()
        .into_iter()
        .filter(|call| *call == PortCall::ProcessGone(session_id))
        .count();
    assert_eq!(
        gone, 2,
        "the exit and the retired restart each tell the queue"
    );
    assert_eq!(
        fixture.driver.session_process_state(session_id),
        SessionProcessState::Down
    );
}

// Killed by a waited restart that resumes a session a create or resume took meanwhile: it would
// fight for the slot and report a failed relaunch over the session the person brought back.
#[tokio::test(start_paused = true)]
async fn a_restart_whose_slot_was_taken_during_its_wait_does_nothing() {
    let fixture = ScriptedDriver::new();
    let session_id = fixture.create(&Arc::new(ScriptedChannel::default())).await;
    let first = fixture.next_start().await;
    fixture
        .starts
        .script_session(Arc::new(ScriptedChannel::default()));
    ScriptedDriver::exit(&first);
    // The first restart waits nothing; the second waits a second. The first's relaunch is reported
    // once its session holds the slot, so the second exit ends a live session, not one starting.
    let second = fixture.next_start().await;
    fixture.relaunches.reported(1).await;
    ScriptedDriver::exit(&second);
    settle().await;
    let taken_by_resume = Arc::new(ScriptedChannel::default());
    fixture.starts.script_session(Arc::clone(&taken_by_resume));
    let resumed = fixture
        .driver
        .resume_session(resume_params(session_id))
        .await
        .expect("the resume answers");
    assert!(
        matches!(resumed, DriverResumeResult::Resumed { .. }),
        "{resumed:?}"
    );
    assert_eq!(fixture.starts.take_started().len(), 1);

    tokio::time::sleep(RESTART_WAITS_PASSED).await;
    let started = await_within_wall_clock(RESTART_START_PASSED, fixture.starts.wait_for_starts(1));

    assert!(
        started.await.is_none(),
        "the waited restart started a process"
    );
    assert!(fixture.starts.take_started().is_empty());
    assert!(matches!(
        fixture.relaunches.reported(1).await.as_slice(),
        [(reported_session, Some(_))] if *reported_session == session_id
    ));
    assert!(!fixture.driver.starts_process(session_id));
}
