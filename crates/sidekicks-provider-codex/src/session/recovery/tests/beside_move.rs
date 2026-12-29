//! A build move on an account's service never waits on another session's turn: a second service
//! starts beside the first, and each session moves to the newest once its own running reply ends;
//! a second service that failed to start is tried again at the next check, and a move toward a
//! service and its retire exclude each other.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;
use sidekicks_contracts::provider::settings::ProviderVersion;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::{CAN_BIND_A_SOCKET_LISTENER, short_socket_folder};
use sidekicks_provider::driver::ports::SessionRelaunchListener;
use sidekicks_provider::driver::session_control::{DriverResumeResult, ProviderBuildChange};
use sidekicks_provider::driver::test_registry::new_session_id;
use sidekicks_provider::port::run_host::test_host::{EngineCall, RecordingRunEngine};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_provider::runtime_binding::store::metadata::LiveRoutePatch;
use sidekicks_provider::runtime_binding::test_store::{spawned_build, test_provider_account_id};
use sidekicks_std::port_registration::PortRegistration;
use tokio::sync::{mpsc, oneshot, watch};

use crate::service::supervisor::test_service::{
    APP_SERVER_STAND_IN, CODEX_HOME_NAME, RESUMED_TURN_NAME, TestCodexProgram,
    start_scripted_account_service_in, write_codex_service_script,
};
use crate::service::supervisor::{CodexService, CodexServiceId};
use crate::session::calls::{CodexSessionReading, RequestedThread};
use crate::session::establishment::CodexInPlaceOutcome;
use crate::session::inbound::{CodexSessionCall, CodexSessionInbound};
use crate::session::recovery::build_move::CodexServiceRestart;
use crate::session::test_fixture::relaunches::{RefusedRelaunchStep, TakenRelaunches};
use crate::session::test_fixture::{TestCodexSession, test_session_queue};
use crate::transport::connection::scripted_service::ScriptedService;

/// The conversation the session whose turn runs is on.
const BUSY_THREAD: &str = "thread-busy";

// What the session whose turn runs reads as.
struct BusyReading {
    service: Arc<CodexService>,
    posture: ExecutionPosture,
}

// Killed by a move whose target is fixed when it begins: the session whose turn runs through two
// build moves goes, once idle, to the service the first move started, which the second move
// retired once the idle session left it, and is left on the first service. Real processes for the
// second and third services, under a bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_busy_through_two_build_moves_moves_to_the_newest_service_once_idle() {
    if !CAN_BIND_A_SOCKET_LISTENER {
        return;
    }
    // Declared before the session, so the script ends its launches before the home goes.
    let programs = tempfile::tempdir().expect("a scratch folder is made");
    let script = write_codex_service_script(programs.path(), APP_SERVER_STAND_IN, None);
    let folder = short_socket_folder().expect("a scratch folder is made");
    let codex_home = folder.path().join("home");
    std::fs::create_dir_all(&codex_home).expect("the home is made");
    let program = TestCodexProgram {
        program: script.path().to_owned(),
        environment: vec![
            (CODEX_HOME_NAME.to_owned(), codex_home.display().to_string()),
            (
                RESUMED_TURN_NAME.to_owned(),
                json!({"id": "turn-0", "items": [], "status": "completed"}).to_string(),
            ),
        ],
    };
    let session =
        TestCodexSession::start_on(start_scripted_account_service_in(folder, Arc::new(program)))
            .await;
    let first = Arc::clone(&session.scripted.service);
    let busy_session_id = new_session_id();
    let (busy, busy_items) = test_session_queue(busy_session_id);
    session
        .slots
        .claim_establishing(busy_session_id)
        .await
        .expect("the busy session's slot is free")
        .install(busy.clone());
    first.attach_session(busy.clone());
    let reading = BusyReading {
        service: Arc::clone(&first),
        posture: session.task.record.execution_posture.clone(),
    };
    let (turn_runs, is_turn_running) = watch::channel(true);
    let (resumed, mut resumed_on) = mpsc::unbounded_channel();
    tokio::spawn(run_a_busy_session(
        busy_items,
        reading,
        is_turn_running,
        resumed,
    ));
    let (session_relaunched, mut relaunches) = relaunch_listener();
    let recovery = session.recovery(
        programs.path(),
        Arc::new(PortRegistration::new("process gone")),
        session_relaunched,
    );
    let TestCodexSession {
        scripted,
        mut task,
        engine,
        ..
    } = session;
    let services = Arc::clone(&recovery.dependencies.services);
    let home_service = || {
        services
            .home_service(&first.home().codex_home)
            .expect("a service holds the home")
    };

    let flow = async {
        let first_move = CodexServiceRestart::Beside(Some(build_change("0.163.0", "0.164.0")));
        task.drive(recovery.restart_and_wait(&first, first_move))
            .await
            .expect("the second service starts");
        task.drive(next_relaunch(&mut relaunches)).await;
        let second = home_service();
        let second_move = CodexServiceRestart::Beside(Some(build_change("0.164.0", "0.165.0")));
        task.drive(recovery.restart_and_wait(&second, second_move))
            .await
            .expect("the third service starts");
        task.drive(next_relaunch(&mut relaunches)).await;
        let third = home_service();
        turn_runs.send_replace(false);
        let resumed = resumed_on.recv().await.expect("the busy session resumes");
        // Told once the first let it go: from the build it ran to the newest.
        task.drive(wait_for_build_notice(&engine, "0.163.0", "0.165.0"))
            .await;
        (second, third, resumed)
    };
    // Keep script failures on the test task. The first service may retire
    // before the new one posts the final notice.
    let moves = async {
        let mut flow = Box::pin(flow);
        tokio::select! {
            moved = &mut flow => moved,
            () = let_conversations_go(scripted.script) => flow.await,
        }
    };
    let (second, third, resumed) = tokio::time::timeout(Duration::from_secs(60), moves)
        .await
        .expect("the busy session moves once its turn ends");

    assert!(!Arc::ptr_eq(&second, &first) && !Arc::ptr_eq(&third, &second));
    assert_eq!(
        resumed,
        third.id(),
        "the busy session resumed on a service other than the newest"
    );
    assert!(
        third
            .attached_sessions()
            .iter()
            .any(|attached| attached.session_id() == busy_session_id),
        "the busy session is not on the newest service"
    );
    assert!(
        !first
            .attached_sessions()
            .iter()
            .any(|attached| attached.session_id() == busy_session_id),
        "the busy session is left on the first service"
    );
}

// Waits until the run engine took a session notice of a build move from `from_version` to
// `to_version`.
async fn wait_for_build_notice(engine: &RecordingRunEngine, from_version: &str, to_version: &str) {
    engine
        .wait_until(|calls| {
            calls
                .iter()
                .any(|call| {
                    matches!(call, EngineCall::Deliver(delivery)
                    if delivery.kind == "sessionNotice"
                        && delivery.payload.as_ref().is_some_and(|payload| {
                            let payload = payload.to_string();
                            payload.contains(from_version) && payload.contains(to_version)
                        }))
                })
                .then_some(())
        })
        .await;
}

// A build move from `from_version` to `to_version`.
fn build_change(from_version: &str, to_version: &str) -> ProviderBuildChange {
    ProviderBuildChange {
        place: None,
        from_version: ProviderVersion::new(from_version.to_owned()).expect("earlier test version"),
        to_version: ProviderVersion::new(to_version.to_owned()).expect("new test version"),
    }
}

// The session relaunch port, registered with a listener that hears each relaunch step on the
// receiver.
fn relaunch_listener() -> (
    Arc<PortRegistration<Arc<dyn SessionRelaunchListener>>>,
    mpsc::UnboundedReceiver<String>,
) {
    let (heard, relaunches) = mpsc::unbounded_channel();
    let session_relaunched = Arc::new(PortRegistration::new("session relaunched"));
    let relaunched: Arc<dyn SessionRelaunchListener> = Arc::new(TakenRelaunches {
        heard: Box::new(move |step| {
            let _unheard = heard.send(step);
        }),
        refused: RefusedRelaunchStep::Nothing,
        legs: ResumeFunctionLegs::default(),
    });
    session_relaunched
        .register(relaunched)
        .expect("the port registers once");
    (session_relaunched, relaunches)
}

// Waits for the next relaunch the listener heard.
async fn next_relaunch(relaunches: &mut mpsc::UnboundedReceiver<String>) {
    while let Some(step) = relaunches.recv().await {
        if step.starts_with("relaunched") {
            return;
        }
    }
}

// Runs the session whose turn runs while `is_turn_running` holds: each read says whether a turn
// is in flight, each wait for its turns is kept unanswered until the turn ends, and a resume is
// answered as resumed on the service it names, which `resumed_on` is told.
async fn run_a_busy_session(
    mut items: mpsc::UnboundedReceiver<CodexSessionInbound>,
    mut reading: BusyReading,
    mut is_turn_running: watch::Receiver<bool>,
    resumed_on: mpsc::UnboundedSender<CodexServiceId>,
) {
    let mut waits = Vec::new();
    loop {
        let item = tokio::select! {
            item = items.recv() => item,
            Ok(()) = is_turn_running.changed() => {
                // A wait whose answer is dropped reads as over.
                waits.clear();
                continue;
            }
        };
        let Some(item) = item else {
            return;
        };
        let is_turn_in_flight = *is_turn_running.borrow();
        match item {
            CodexSessionInbound::Call(CodexSessionCall::ReadSession { reply, .. }) => {
                let _unheard = reply.send(CodexSessionReading {
                    realtime_model: None,
                    hook_target: None,
                    service: Arc::clone(&reading.service),
                    connection: reading.service.connection(),
                    thread_id: BUSY_THREAD.to_owned(),
                    requested: RequestedThread {
                        last_turn_id: None,
                        loaded: true,
                        helper_turn_in_flight: false,
                    },
                    settled_selection: None,
                    needs_repair: false,
                    is_turn_in_flight,
                    is_move_held: is_turn_in_flight,
                    live_turn_runs: Vec::new(),
                    execution_posture: reading.posture.clone(),
                    provider_account_id: test_provider_account_id(),
                });
            }
            CodexSessionInbound::Call(CodexSessionCall::WaitForTurns { reply, .. }) => {
                let (answer, wait) = oneshot::channel();
                if is_turn_in_flight {
                    waits.push(answer);
                }
                let _unheard = reply.send(wait);
            }
            // No earlier move left a helper to reopen.
            CodexSessionInbound::Call(CodexSessionCall::TakeHelperReopenWaits { reply }) => {
                let _unheard = reply.send(HashMap::new());
            }
            CodexSessionInbound::Call(CodexSessionCall::ResumeInPlace { resume, reply }) => {
                let _unheard = resumed_on.send(resume.service.id());
                reading.service = Arc::clone(&resume.service);
                let _unheard = reply.send(CodexInPlaceOutcome {
                    kept_refusal: None,
                    answer_steer: None,
                    result: DriverResumeResult::Resumed {
                        runs_settled: false,
                        carried_continue: None,
                        live_route: LiveRoutePatch::default(),
                        binding_id: resume.binding_id,
                        resume_handle: NonEmptyText::new(BUSY_THREAD.to_owned())
                            .expect("the conversation's id is text"),
                        spawned_version: spawned_build("0.165.0", "/opt/codex/bin/codex"),
                        runs: Vec::new(),
                    },
                    is_service_lost: false,
                });
            }
            // The move asks the session nothing else.
            CodexSessionInbound::Frame(_)
            | CodexSessionInbound::Ask { .. }
            | CodexSessionInbound::AsksWithdrawn { .. }
            | CodexSessionInbound::HeldThread { .. }
            | CodexSessionInbound::Call(_)
            | CodexSessionInbound::Lifecycle(_)
            | CodexSessionInbound::AccountMoved(_)
            | CodexSessionInbound::SideQuestionReleased { .. }
            | CodexSessionInbound::ExportedResponses(..) => {}
        }
    }
}

// Answers, as the first service, a conversation's let-go with nothing loaded there any more.
async fn let_conversations_go(mut script: ScriptedService) {
    while let Some(sent) = script.receive().await {
        match sent["method"].as_str() {
            Some("thread/loaded/list") => script.answer(&sent, &json!({"data": []})),
            _ => script.answer(&sent, &json!({})),
        }
    }
}
