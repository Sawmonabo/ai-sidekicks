//! The turns a restart kept, ended on the Codex service that runs them: each answer Codex gives
//! read, a stopping run's refused turn followed once, each turn bounded, the session's slot held
//! for the work, the service the home's record keeps joined, draining or not, with none started
//! and the daemon's own taken only where the record names it, a close or a cut join read against
//! whether that service ended, and a service that cannot be joined passed over for the next.

use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::future::BoxFuture;
use interprocess::local_socket::traits::tokio::Listener as _;
use serde_json::{Map, Value, json};
use sidekicks_contracts::turn::ProviderTurnId;
use sidekicks_platforms::short_socket_folder;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio_util::sync::CancellationToken;

use super::driver_holding;
use crate::driver::codex::service::home::CodexServiceHome;
use crate::driver::codex::service::supervisor::CodexProgramResolver;
use crate::driver::codex::service::supervisor::test_service::{
    StandInReplies, answer_as_codex_service, bind_test_listener, keep_former_service,
    start_scripted_codex_service,
};
use crate::driver::codex::transport::connection::scripted_service::ScriptedService;
use crate::driver::contract::error::DriverError;
use crate::driver::session_control::{EndKeptTurnsParams, KeptRunTurns};
use crate::driver::test_registry::{new_run_id, new_session_id};
use crate::runtime_binding::test_store::test_provider_account_id;
use crate::spawned_version::ResolvedProviderExecutable;

/// The conversation the kept turn runs on.
const THREAD: &str = "conversation-1";

/// The turn the restart kept, under the id its start recorded.
const KEPT_TURN: &str = "turn-kept";

// Answers the request `sent` with `answer`, a JSON-RPC `result` or `error` member.
fn reply(script: &ScriptedService, sent: &Value, answer: Value) {
    let mut reply = answer;
    reply["id"] = sent["id"].clone();
    script.send(&reply);
}

// Reads the interrupt the connection sent next and checks it names `turn_id` on the conversation.
async fn next_interrupt(script: &mut ScriptedService, turn_id: &str) -> Value {
    let interrupt = script.next_sent().await;
    assert_eq!(interrupt["method"], "turn/interrupt");
    assert_eq!(
        interrupt["params"],
        json!({ "threadId": THREAD, "turnId": turn_id })
    );
    interrupt
}

// One stopping lead's turn the restart kept, in a new session on the test's account.
fn kept_lead_turn(stop: CancellationToken) -> EndKeptTurnsParams {
    EndKeptTurnsParams {
        session_id: new_session_id(),
        provider_account_id: test_provider_account_id(),
        conversation: THREAD.to_owned(),
        runtime_metadata: Map::new(),
        runs: vec![KeptRunTurns {
            run_id: new_run_id(),
            subagent_id: None,
            turn_ids: vec![ProviderTurnId::new(KEPT_TURN.to_owned()).expect("a turn id")],
            is_for_stop: true,
        }],
        stop,
    }
}

// The entry answers once its task holds the session's slot, before the interrupt is answered, and
// a resume's claim of the slot waits until the work lets it go, then takes it; the ending reads
// ended only once the interrupt has answered. Killed by the claim dropped or taken after the
// interrupt (the resume's claim is not held back), by the slot closed (the resume's claim is
// refused), and by the ending sent at the claim (it reads ended while the interrupt is held).
#[tokio::test(flavor = "multi_thread")]
async fn the_session_is_held_until_its_kept_turns_are_ended() {
    let folder = tempfile::tempdir().expect("a scratch folder is made");
    let mut scripted = start_scripted_codex_service();
    let driver = driver_holding(&scripted, folder.path());
    // The home's record names the daemon's own process, so the turns go over its connection.
    let own_socket = folder.path().join("own.sock");
    let own = keep_former_service(&scripted.service, folder.path(), &own_socket, false).await;
    scripted.report_process(own.record().id());
    let params = kept_lead_turn(CancellationToken::new());
    let session_id = params.session_id;

    let ending = driver.end_kept_turns(params).await;
    let interrupt = next_interrupt(&mut scripted.script, KEPT_TURN).await;
    // The stand-in outlives the test otherwise, so it ends before any assertion can fail.
    own.kill().expect("the stand-in is ended");
    let mut resume_claim = pin!(driver.slots.claim_establishing(session_id));
    assert!(
        futures::poll!(resume_claim.as_mut()).is_pending(),
        "the resume waits while the kept turn is ended"
    );
    let mut ended = pin!(ending.ended());
    assert!(
        futures::poll!(ended.as_mut()).is_pending(),
        "the ending waits while the interrupt is held"
    );
    scripted.script.answer(&interrupt, &json!({}));

    resume_claim
        .await
        .expect("the resume claims the slot once the work let it go");
    assert!(
        ended.await,
        "the ending reads ended once the interrupt answered"
    );
}

// A program resolver that counts each start that asks for Codex's command and fails it.
#[derive(Default)]
struct CountedStarts(AtomicUsize);

impl CodexProgramResolver for CountedStarts {
    fn resolve<'call>(
        &'call self,
        _home: &'call CodexServiceHome,
    ) -> BoxFuture<'call, Result<ResolvedProviderExecutable, DriverError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(DriverError::Internal("no codex runs here".into())) })
    }
}

// A service the daemon started on the home beside a draining one leaves the home's record naming
// the draining process, which still runs the turn the restart kept: the turn is interrupted there
// and nothing goes over the daemon's own connection. Killed by the daemon's own connection taken
// first (the interrupt reaches the fresh service, which never held the turn).
#[tokio::test(flavor = "multi_thread")]
async fn a_draining_record_beside_a_fresh_service_takes_the_interrupt() {
    let folder = short_socket_folder().expect("a scratch folder is made");
    let kept_socket = folder.path().join("kept.sock");
    let mut received = answer_as_kept_service(&kept_socket);
    let mut fresh = start_scripted_codex_service();
    let driver = driver_holding(&fresh, folder.path());
    let kept = keep_former_service(&fresh.service, folder.path(), &kept_socket, true).await;

    driver
        .end_kept_turns(kept_lead_turn(CancellationToken::new()))
        .await;
    driver.tasks.close();
    driver.tasks.wait().await;
    // The stand-in outlives the test otherwise, so it ends before any assertion can fail.
    kept.kill().expect("the kept service is ended");

    assert_kept_turn_interrupted(&mut received);
    assert!(
        fresh.script.sent.try_recv().is_err(),
        "nothing goes over the daemon's own connection"
    );
}

// Answers as a kept Codex service on `kept_socket`, each request it is sent told on the answer.
fn answer_as_kept_service(kept_socket: &Path) -> UnboundedReceiver<Value> {
    let listener =
        bind_test_listener(kept_socket).expect("the system binds a local socket listener");
    let (requests, received) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(stream) = listener.accept().await {
            let requests = requests.clone();
            tokio::spawn(answer_as_codex_service(
                stream,
                StandInReplies::default(),
                move |request| {
                    let _unread = requests.send(request.clone());
                },
            ));
        }
    });
    received
}

// Checks the kept turn's interrupt was among the requests `received` was told.
fn assert_kept_turn_interrupted(received: &mut UnboundedReceiver<Value>) {
    let mut sent = Vec::new();
    while let Ok(request) = received.try_recv() {
        sent.push(request);
    }
    assert!(
        sent.iter()
            .any(|request| request["method"] == "turn/interrupt"
                && request["params"] == json!({ "threadId": THREAD, "turnId": KEPT_TURN })),
        "the kept turn was not interrupted on the kept service: {sent:?}"
    );
}
