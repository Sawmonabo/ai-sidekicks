use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use serde_json::{Value, json};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{
    DaemonTurnAdmission, DaemonTurnBinding, DaemonTurnBindingError, DaemonTurnBindingResolver,
    DaemonTurnProcess, HelperReservation, NativeHelperStart,
};
use sidekicks_provider::driver::session_control::{
    DriverGoalResult, SessionGoalAction, SessionGoalParams, SessionGoalTarget,
};

use super::{CodexSessionGoals, no_turn_words};
use crate::run::routes::CodexGoalReplaceEnd;
use crate::run::start::CODEX_TURN_START_TIMEOUT;
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::slots::CodexSessionSlots;
use crate::session::test_fixture::{TEST_THREAD, TestCodexSession, TestDaemonTurnBindings};

/// How long a test waits for a set to settle before it counts it as stuck.
const SET_BOUND: Duration = Duration::from_secs(10);

/// Opens each turn's binding as the fixture's bindings do, once the session's record is up in
/// `slots`, as the queue's open of a session with no process brings it up.
struct OpeningBindings {
    slots: Arc<CodexSessionSlots>,
    inbound: CodexSessionInboundSender,
    bindings: Arc<TestDaemonTurnBindings>,
}

impl DaemonTurnBindingResolver for OpeningBindings {
    fn helper_admission(
        &self,
    ) -> Option<&dyn sidekicks_provider::driver::run_control::HelperAdmission> {
        self.bindings.helper_admission()
    }

    fn reserve_approved_helper(
        &self,
        start: NativeHelperStart,
    ) -> BoxFuture<'_, HelperReservation> {
        self.bindings.reserve_approved_helper(start)
    }

    fn open_daemon_turn_binding(
        &self,
        run_id: RunId,
        session_id: SessionId,
        provider: ProviderId,
        process: DaemonTurnProcess,
    ) -> BoxFuture<'_, Result<DaemonTurnBinding, DaemonTurnBindingError>> {
        async move {
            self.slots
                .claim_establishing(session_id)
                .await
                .expect("the session's slot is free")
                .install(self.inbound.clone());
            self.bindings
                .open_daemon_turn_binding(run_id, session_id, provider, process)
                .await
        }
        .boxed()
    }

    fn admit_daemon_turn(
        &self,
        session_id: SessionId,
        provider: ProviderId,
    ) -> BoxFuture<'_, Result<DaemonTurnAdmission, DaemonTurnBindingError>> {
        self.bindings.admit_daemon_turn(session_id, provider)
    }
}

/// Where a goal set goes: a session with a process, or one the goal's own run opens.
#[derive(Clone, Copy, Debug)]
enum SetPath {
    Open,
    NoProcess,
}

/// Goals on `session` reached as `path` says: through its own slots, or through slots no record
/// holds until the goal's binding brings the session up.
async fn goals_for(session: &TestCodexSession, path: SetPath) -> CodexSessionGoals {
    let (slots, bindings): (_, Arc<dyn DaemonTurnBindingResolver>) = match path {
        SetPath::Open => (
            Arc::clone(&session.slots),
            Arc::clone(&session.daemon_turn_bindings) as _,
        ),
        SetPath::NoProcess => {
            let binding_id = session.record_binding().await;
            session.daemon_turn_bindings.open_on(binding_id);
            let slots = Arc::new(CodexSessionSlots::new());
            let bindings = Arc::new(OpeningBindings {
                slots: Arc::clone(&slots),
                inbound: session.task.record.inbound.clone(),
                bindings: Arc::clone(&session.daemon_turn_bindings),
            });
            (slots, bindings as _)
        }
    };
    CodexSessionGoals::new(
        slots,
        Arc::clone(&session.task.calls.runs.config_forks),
        Arc::clone(&session.run_start),
        Arc::clone(&session.task.run_routes),
        Arc::clone(&session.engine) as _,
        bindings,
    )
}

// The goal Codex answers a set of `objective` with, fresh and active.
fn new_goal(objective: &str) -> Value {
    json!({
        "threadId": TEST_THREAD,
        "objective": objective,
        "status": "active",
        "tokenBudget": null,
        "tokensUsed": 0,
        "timeUsedSeconds": 0,
        "createdAt": 3,
        "updatedAt": 3,
    })
}

// Codex's update of the session's goal to `goal`.
fn goal_updated(goal: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "thread/goal/updated",
        "params": {"threadId": TEST_THREAD, "goal": goal},
    })
}

// The goal rows the session drew.
fn goal_rows(session: &TestCodexSession) -> Vec<Value> {
    session
        .session_event_payloads()
        .into_iter()
        .filter(|row| row.get("goal").is_some())
        .collect()
}

// On a paused clock, which jumps to the earliest timer, so this bound has to outlast the
// turn-start deadline. Kills: a set whose turn never started answered `Applied` on either
// path; Codex's goal left as the refused set made it, or put back other than it was; the put-back
// sent with no replace mark, or one that draws its row; the refused set's own update drawn as it
// came, before the turn wait ended.
#[rstest]
#[case::open_with_a_goal_before(SetPath::Open, true)]
#[case::no_process_with_no_goal_before(SetPath::NoProcess, false)]
#[tokio::test(start_paused = true)]
async fn a_goal_set_whose_turn_never_starts_is_not_applied_and_puts_the_goal_back(
    #[case] path: SetPath,
    #[case] had_goal: bool,
) {
    let mut session = TestCodexSession::start().await;
    let goals = goals_for(&session, path).await;
    let session_id = session.task.record.session_id;
    let set = goals.run(SessionGoalParams {
        selected: None,
        target: SessionGoalTarget::lead(session_id),
        action: SessionGoalAction::Set {
            text: "ship the checkout fix".to_owned(),
            is_saved: false,
        },
    });
    let previous = had_goal.then(previous_goal);
    let task = &mut session.task;
    let script = &mut session.scripted.script;
    let service = async {
        let features = script.next_sent().await;
        script.answer(
            &features,
            &json!({"data": [{"name": "goals", "enabled": true}]}),
        );
        let read = script.next_sent().await;
        assert_eq!(read["method"], "thread/goal/get");
        assert_eq!(read["params"]["threadId"], TEST_THREAD);
        script.answer(&read, &json!({ "goal": previous }));
        let mut sent = script.next_sent().await;
        if had_goal {
            // A replace clears the goal before it sets the new one.
            assert_eq!(sent["method"], "thread/goal/clear");
            script.answer(&sent, &json!({ "cleared": true }));
            sent = script.next_sent().await;
        }
        assert_eq!(sent["method"], "thread/goal/set");
        script.answer(&sent, &json!({ "goal": new_goal("ship the checkout fix") }));
        script.send(&goal_updated(&new_goal("ship the checkout fix")));
        // Codex starts no turn; the put-back comes once the turn-start deadline passed.
        let check = script.next_sent().await;
        assert_eq!(check["method"], "thread/goal/get");
        script.answer(
            &check,
            &json!({ "goal": new_goal("ship the checkout fix") }),
        );
        let restore = script.next_sent().await;
        let mark = goals.run_routes.goal_replace(session_id);
        let receipt = if had_goal {
            json!({ "goal": previous })
        } else {
            json!({ "cleared": true })
        };
        script.answer(&restore, &receipt);
        (restore, mark)
    };
    let bound = CODEX_TURN_START_TIMEOUT * 2;
    let (answered, (restore, mark)) = tokio::time::timeout(
        bound,
        Box::pin(async { tokio::join!(task.drive(set), service) }),
    )
    .await
    .expect("the set settles once the turn-start deadline passed");

    assert!(
        matches!(
            &answered,
            Ok(DriverGoalResult::Degraded { fallback_action: Some(words) })
                if words.as_str() == no_turn_words()
        ),
        "{answered:?}"
    );
    assert_eq!(restore["params"]["threadId"], TEST_THREAD);
    assert_eq!(restore["params"]["origin"], "user");
    assert!(
        mark.is_some_and(|mark| mark.end == CodexGoalReplaceEnd::Undrawn),
        "the put-back went with no mark that keeps its rows undrawn"
    );
    assert_eq!(goal_rows(&session), Vec::<Value>::new());
    if had_goal {
        assert_eq!(restore["method"], "thread/goal/set");
        assert_eq!(restore["params"]["objective"], "keep the build green");
        assert_eq!(restore["params"]["status"], "paused");
        assert_eq!(restore["params"]["tokenBudget"], 50_000);
    } else {
        assert_eq!(restore["method"], "thread/goal/clear");
    }
}

// The goal a replace finds on the conversation, with usage and a budget of its own.
fn previous_goal() -> Value {
    json!({
        "threadId": TEST_THREAD,
        "objective": "keep the build green",
        "status": "paused",
        "tokenBudget": 50_000,
        "tokensUsed": 1_200,
        "timeUsedSeconds": 30,
        "createdAt": 1,
        "updatedAt": 2,
    })
}

// A set Codex refuses after the replace's clear puts the old goal back with its objective, status
// and budget, and draws no row: neither the clear, nor the old goal's update after the refusal,
// nor the put-back's own; the replace ends on the put-back's update, so a clear after it draws.
// Kills: the put-back's update drawn (the mark not re-marked, or drawn as the new goal's); the old
// goal's update after the refusal drawn (the re-mark taken only after the put-back was sent); the
// mark ended on the old goal's update rather than the put-back's, or never.
#[tokio::test]
async fn a_replace_whose_set_is_refused_puts_the_old_goal_back_and_draws_no_row() {
    let mut session = TestCodexSession::start().await;
    let goals = goals_for(&session, SetPath::Open).await;
    let set = goals.run(SessionGoalParams {
        selected: None,
        target: SessionGoalTarget::lead(session.task.record.session_id),
        action: SessionGoalAction::Set {
            text: "ship the checkout fix".to_owned(),
            is_saved: false,
        },
    });
    let mut put_back_goal = previous_goal();
    put_back_goal["tokensUsed"] = json!(0);
    put_back_goal["timeUsedSeconds"] = json!(0);
    put_back_goal["createdAt"] = json!(3);
    put_back_goal["updatedAt"] = json!(3);
    let task = &mut session.task;
    let script = &mut session.scripted.script;
    let service = async {
        let features = script.next_sent().await;
        script.answer(
            &features,
            &json!({"data": [{"name": "goals", "enabled": true}]}),
        );
        let read = script.next_sent().await;
        script.answer(&read, &json!({ "goal": previous_goal() }));
        let clear = script.next_sent().await;
        assert_eq!(clear["method"], "thread/goal/clear");
        script.answer(&clear, &json!({ "cleared": true }));
        script.send(&json!({
            "jsonrpc": "2.0",
            "method": "thread/goal/cleared",
            "params": {"threadId": TEST_THREAD},
        }));
        let sent = script.next_sent().await;
        assert_eq!(sent["method"], "thread/goal/set");
        script.send(&json!({
            "jsonrpc": "2.0",
            "id": sent["id"],
            "error": {"code": -32600, "message": "the goal is refused"},
        }));
        script.send(&json!({
            "jsonrpc": "2.0",
            "method": "thread/goal/updated",
            "params": {"threadId": TEST_THREAD, "goal": previous_goal()},
        }));
        let check = script.next_sent().await;
        assert_eq!(check["method"], "thread/goal/get");
        script.answer(&check, &json!({ "goal": null }));
        let put_back = script.next_sent().await;
        script.answer(&put_back, &json!({ "goal": put_back_goal }));
        script.send(&json!({
            "jsonrpc": "2.0",
            "method": "thread/goal/updated",
            "params": {"threadId": TEST_THREAD, "goal": put_back_goal},
        }));
        put_back
    };
    let (answered, put_back) = tokio::time::timeout(
        SET_BOUND,
        Box::pin(async { tokio::join!(task.drive(set), service) }),
    )
    .await
    .expect("the refused replace settles");

    let Err(CodexError::Driver(DriverError::Refused(refusal))) = &answered else {
        panic!("expected a refused replacement, got {answered:?}");
    };
    let fields = refusal
        .detail
        .as_deref()
        .expect("the refusal explains the recovery");
    assert_eq!(fields["providerFailureDetail"], "the goal is refused");
    assert_eq!(
        fields["fallbackAction"],
        "Previous goal restored · Usage may have reset"
    );
    assert_eq!(put_back["method"], "thread/goal/set");
    assert_eq!(put_back["params"]["objective"], "keep the build green");
    assert_eq!(put_back["params"]["status"], "paused");
    assert_eq!(put_back["params"]["tokenBudget"], 50_000);
    // A clear after the put-back's update draws only once that update ended the replace.
    session.scripted.script.send(&json!({
        "jsonrpc": "2.0",
        "method": "thread/goal/cleared",
        "params": {"threadId": TEST_THREAD},
    }));
    while session.session_event_payloads().is_empty() {
        session.task.handle_next().await;
    }
    let rows = session.session_event_payloads();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0].get("goal").is_none(), "{rows:?}");
}
