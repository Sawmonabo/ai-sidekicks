use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use sidekicks_contracts::run::control::ProcessExit;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::diagnostics::RecordedEvents;
use sidekicks_provider::driver::ports::{ProcessGoneListener, SessionRelaunchListener};
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::port::reviewer_denial::ReviewerDenialPort;
use sidekicks_provider::port::reviewer_denial::recording::RecordingReviewerDenials;
use sidekicks_provider::port::run_host::test_host::{EngineCall, RecordingRunEngine};
use sidekicks_provider::runtime_binding::resume::ResumeFunctionLegs;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;

use super::CodexServiceRecovery;
use crate::service::supervisor::events::CodexServiceRecoveryCause;
use crate::service::supervisor::test_service::start_scripted_codex_service;
use crate::session::errors::CodexSessionSlotState;
use crate::session::slots::CodexSessionSlots;
use crate::session::test_fixture::messages::{fork_reply, no_turns};
use crate::session::test_fixture::relaunches::{RefusedRelaunchStep, TakenRelaunches};
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession};
use crate::transport::connection::scripted_service::ScriptedService;

mod beside_move;
mod bound_helpers;
mod held_lead;
mod panicked_restart;
mod two_moves;

// What the stand-ins for the reviewer denials and the queue heard, in order, each with the turn
// ends the run engine took before it, and what held each gone session's slot as the queue heard.
struct Steps {
    engine: Arc<RecordingRunEngine>,
    slots: Arc<CodexSessionSlots>,
    heard: Mutex<Vec<(String, Vec<EngineCall>)>>,
    holders_at_gone: Mutex<Vec<Option<CodexSessionSlotState>>>,
}

struct HeardGone(Arc<Steps>);

// Killed by telling the queue the process is gone before the paused run's turns end, which has
// the queue settle the continue it kept against a run still live, and before the held presses of
// `Allow once` are released.
#[tokio::test(start_paused = true)]
async fn a_process_exit_ends_the_paused_run_and_releases_its_presses_before_the_queue_hears() {
    let mut session = TestCodexSession::start().await;
    let folder = tempfile::tempdir().expect("the test makes a folder");
    let steps = Arc::new(Steps::new(&session));
    let recovery = test_recovery(
        &session,
        folder.path(),
        &steps,
        RefusedRelaunchStep::Nothing,
    );
    session.scripted.report_process(27);
    let service = Arc::clone(&session.scripted.service);
    let recipient = service.process_identity().expect("the serving process");
    assert!(service.bind_approval(
        &service.connection().expect("the connection"),
        &|sequence| {
            assert_eq!(sequence, recipient.spawn_sequence);
        }
    ));
    let binding_id = session.record_binding().await;
    let run_id = new_run_id();
    let session_id = session.task.record.session_id;
    session.task.record.binding_id = Some(binding_id);
    session
        .task
        .record
        .paused_run_id_by_interrupted_turn_id
        .insert("turn-1".to_owned(), run_id);
    let _connection = service.withdraw_exited_process();

    session
        .task
        .drive(recovery.end_turns_on_exit(&service, Some(exit_code(1))))
        .await;

    let ended = vec![EngineCall::EndTurnOnProcessExit(run_id)];
    assert_eq!(session.engine.turn_ends(), ended);
    assert_eq!(
        steps.read(),
        [
            (format!("release {}", recipient.spawn_sequence), Vec::new()),
            (format!("gone {session_id}"), ended),
        ]
    );
    assert!(
        session
            .task
            .record
            .paused_run_id_by_interrupted_turn_id
            .is_empty()
    );
}

// Killed by a recovery that settles the resumes a later one owes: the session reads live before
// the later recovery claimed its slot, so a move or a run reaches a conversation not yet resumed.
#[tokio::test]
async fn a_recovery_s_end_leaves_the_resumes_a_later_recovery_owes() {
    let recoveries = async {
        let mut session = TestCodexSession::start().await;
        session.scripted.report_version("codex-cli 0.163.0");
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let steps = Arc::new(Steps::new(&session));
        let recovery = test_recovery(
            &session,
            folder.path(),
            &steps,
            RefusedRelaunchStep::Nothing,
        );
        let service = Arc::clone(&session.scripted.service);
        let session_id = session.task.record.session_id;
        let slots = Arc::clone(&session.slots);
        let service_side = tokio::spawn(serve_resumes(session.scripted.script, Arc::clone(&steps)));

        let first = recovery.owe_resumes(&service);
        let second = recovery.owe_resumes(&service);
        session
            .task
            .drive(async {
                recovery
                    .recover(&service, CodexServiceRecoveryCause::Crash, first, None)
                    .await;
            })
            .await;
        assert_eq!(
            slots.describe_holder(session_id),
            Some(CodexSessionSlotState::Establishing)
        );

        session
            .task
            .drive(async {
                recovery
                    .recover(&service, CodexServiceRecoveryCause::Crash, second, None)
                    .await;
            })
            .await;
        assert_eq!(
            slots.describe_holder(session_id),
            Some(CodexSessionSlotState::Live)
        );
        service_side.abort();
    };
    tokio::time::timeout(Duration::from_secs(30), Box::pin(recoveries))
        .await
        .expect("both recoveries end within the bound");
}

// A crash that ended a session's running turn has the restart that brings the session back tell
// it once; a reconnect after it tells nothing more. Killed by a restart that posts no
// `providerRestarted`, by one that posts it twice, and by a reconnect that posts it.
#[tokio::test]
async fn a_restart_after_a_crash_that_ended_a_turn_says_so_once() {
    let recoveries = async {
        let mut session = TestCodexSession::start().await;
        session.scripted.report_version("codex-cli 0.163.0");
        let folder = tempfile::tempdir().expect("the test makes a folder");
        let steps = Arc::new(Steps::new(&session));
        let recovery = test_recovery(
            &session,
            folder.path(),
            &steps,
            RefusedRelaunchStep::Nothing,
        );
        let session_id = session.task.record.session_id;
        session
            .task
            .record
            .paused_run_id_by_interrupted_turn_id
            .insert("turn-1".to_owned(), new_run_id());
        let service = Arc::clone(&session.scripted.service);
        session
            .task
            .drive(recovery.end_turns_on_exit(&service, Some(exit_code(1))))
            .await;
        let service_side = tokio::spawn(serve_resumes(session.scripted.script, Arc::clone(&steps)));

        let owed = recovery.owe_resumes(&service);
        session
            .task
            .drive(recovery.recover(&service, CodexServiceRecoveryCause::Crash, owed, None))
            .await;
        let owed = recovery.owe_resumes(&service);
        session
            .task
            .drive(recovery.recover(&service, CodexServiceRecoveryCause::Reconnect, owed, None))
            .await;

        let restarted = session
            .engine
            .deliveries()
            .into_iter()
            .filter(|delivery| {
                delivery.kind == "sessionNotice"
                    && delivery.payload.as_ref().is_some_and(|notice| {
                        notice["kind"] == "providerRestarted"
                            && notice["sessionId"] == json!(session_id)
                    })
            })
            .count();
        assert_eq!(restarted, 1);
        service_side.abort();
    };
    tokio::time::timeout(Duration::from_secs(30), Box::pin(recoveries))
        .await
        .expect("both recoveries end within the bound");
}

// Fails when a restart's diagnostic names the service's home, a folder in the person's data, in
// its details or anywhere else it is logged.
#[tokio::test]
async fn a_restart_diagnostic_names_no_home() {
    let scripted = start_scripted_codex_service();
    let home = scripted.service.home().codex_home.display().to_string();
    let recorded = RecordedEvents::default();
    let _recording = recorded.record_until_dropped();

    super::report_restarted(
        &scripted.service,
        CodexServiceRecoveryCause::Crash,
        None,
        &[],
    );

    let texts = recorded.texts();
    assert!(!texts.is_empty(), "the restart was not reported");
    for text in texts {
        assert!(!text.contains("codexHome"), "a home key reached {text}");
        assert!(!text.contains(&home), "the home reached {text}");
    }
}

impl Steps {
    fn new(session: &TestCodexSession) -> Self {
        Self {
            engine: Arc::clone(&session.engine),
            slots: Arc::clone(&session.slots),
            heard: Mutex::default(),
            holders_at_gone: Mutex::default(),
        }
    }

    fn push(&self, step: String) {
        lock(&self.heard).push((step, self.engine.turn_ends()));
    }

    fn read(&self) -> Vec<(String, Vec<EngineCall>)> {
        lock(&self.heard).clone()
    }
}

impl ProcessGoneListener for HeardGone {
    fn process_gone(&self, session_id: SessionId) {
        lock(&self.0.holders_at_gone).push(self.0.slots.describe_holder(session_id));
        self.0.push(format!("gone {session_id}"));
    }
}

// Recovery on the test session's service and database, its ports the stand-ins above, the session
// directory's refusing what `refused` names.
fn test_recovery(
    session: &TestCodexSession,
    folder: &Path,
    steps: &Arc<Steps>,
    refused: RefusedRelaunchStep,
) -> Arc<CodexServiceRecovery> {
    session
        .scripted
        .dependencies
        .reviewer_denials
        .register(Arc::new(RecordingReviewerDenials::new({
            let steps = Arc::clone(steps);
            move |sequence| steps.push(format!("release {sequence}"))
        })) as Arc<dyn ReviewerDenialPort>)
        .expect("the port registers once");
    let process_gone = Arc::new(PortRegistration::new("process gone"));
    process_gone
        .register(Arc::new(HeardGone(Arc::clone(steps))) as Arc<dyn ProcessGoneListener>)
        .expect("the port registers once");
    let session_relaunched = Arc::new(PortRegistration::new("session relaunched"));
    let heard = Arc::clone(steps);
    let relaunches: Arc<dyn SessionRelaunchListener> = Arc::new(TakenRelaunches {
        heard: Box::new(move |step| heard.push(step)),
        refused,
        legs: ResumeFunctionLegs::default(),
    });
    session_relaunched
        .register(relaunches)
        .expect("the port registers once");
    session.recovery(folder, process_gone, session_relaunched)
}

// Serves, as the service, every conversation it is asked to resume, with no turns on it, each
// resume a step of `steps`.
async fn serve_resumes(mut script: ScriptedService, steps: Arc<Steps>) {
    let mut selected = json!(null);
    loop {
        let sent = script.next_sent().await;
        let answer = match sent["method"].as_str() {
            Some("plugin/installed") => json!({"marketplaces": []}),
            Some("config/read") => json!({"config": {}, "origins": {}, "layers": []}),
            Some("configRequirements/read") => json!({"requirements": null}),
            Some("thread/resume") => {
                steps.push("resume".to_owned());
                fork_reply(TEST_THREAD, &sent)
            }
            Some("thread/turns/list") => no_turns(),
            Some("thread/goal/get") => json!({"goal":null}),
            Some("thread/settings/update") if sent["params"]["environments"].is_array() => {
                selected = sent.clone();
                json!({})
            }
            Some("thread/read") => fork_reply(TEST_THREAD, &selected),
            Some("thread/settings/update") => json!({}),
            Some("account/rateLimits/read") => json!({"rateLimits": null}),
            method => panic!("the service was not asked {method:?}"),
        };
        script.answer(&sent, &answer);
    }
}

fn exit_code(code: u8) -> ProcessExit {
    serde_json::from_value(json!({"exitCode": code, "outputTail": "the service ended"}))
        .expect("the test writes an exit")
}
