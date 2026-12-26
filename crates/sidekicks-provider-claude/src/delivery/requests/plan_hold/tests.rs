use std::error::Error;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sidekicks_contracts::plan::{PlanHoldEndedReason, PlanId};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::plan_verdict::PlanVerdict;
use sidekicks_provider::driver::diagnostics::RecordedEvents;
use sidekicks_provider::port::plan::{
    HandOffPlan, PlanIntake, PlanPort, PlanRequests, ProviderPlan, ProviderPlanHoldEnd,
};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Semaphore;

use super::{PLAN_KEPT_REASON, PLAN_UNSHOWN_REASON};
use crate::session::scripted::{ScriptedSession, settle};

// A plan request reaches only the plan record, under the id the driver minted, and a verdict that
// lands while the record is still being written finds it by that id and answers it once; the
// take's return then answers nothing more and reports no end of the hold. Killed by leaving the
// fall-through to the approval pipeline in, by the lookup waiting on the take's end, by a second
// answer once the take returns, and by the verdict's close read as a withdrawal.
#[tokio::test(start_paused = true)]
async fn a_verdict_while_the_take_runs_answers_the_plan_once() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let record = PlanRecord::registered(&session, true);

    session.request("plan", &plan_exit());
    settle().await;

    let taken = record.taken();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].text, "1. Read the code.\n2. Change it.");
    assert!(taken[0].request_withdrawn.is_some());
    let plan_id = taken[0].plan_id;
    let (request_id, admission) = session
        .requests
        .held_plan_request(session.session_id, plan_id)
        .expect("found from admission, while the take runs");
    assert_eq!(request_id, "plan");
    assert_eq!(session.ports.calls(), [], "no permission ask");
    session
        .requests
        .answer_held_plan(&session.live, &request_id, admission, PlanVerdict::Keep {})
        .await
        .expect("the verdict's answer is written");
    record.release_takes();
    settle().await;

    assert_eq!(session.ports.calls(), []);
    assert_eq!(
        session.channel.answers(),
        [denial("plan", PLAN_KEPT_REASON)]
    );
    assert_eq!(
        record.hold_ends(),
        [],
        "the verdict's close is no withdrawal"
    );
    assert!(
        session
            .requests
            .held_plan_request(session.session_id, plan_id)
            .is_none()
    );
}

// A withdrawal while the take runs is reported once the take returns, and only once; one after the
// take is reported at once. Killed by the take's withdrawal mark missing, and by a second report
// from the withdrawal itself.
#[tokio::test(start_paused = true)]
async fn a_withdrawn_plan_is_reported_once_whenever_it_was_withdrawn() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let record = PlanRecord::registered(&session, true);

    session.request("during", &plan_exit());
    settle().await;
    session.cancel("during");
    settle().await;
    assert_eq!(record.hold_ends(), [], "nothing before the take returns");
    let during = record.taken()[0].plan_id;
    record.release_takes();
    settle().await;
    assert_eq!(record.hold_ends(), [withdrawn(&session, during)]);

    session.request("after", &plan_exit());
    settle().await;
    let after = record.taken()[1].plan_id;
    session.cancel("after");
    settle().await;
    assert_eq!(
        record.hold_ends(),
        [withdrawn(&session, during), withdrawn(&session, after)]
    );
    assert_eq!(session.requests.open_request_count(session.session_id), 0);
}

#[tokio::test(start_paused = true)]
async fn a_plan_whose_record_write_fails_is_refused_at_once() {
    let recorded = RecordedEvents::default();
    let _recording = recorded.record_until_dropped();
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let record = PlanRecord::registered(&session, false);
    record.fail_takes();

    session.request("plan", &plan_exit());
    settle().await;

    assert_eq!(
        session.channel.answers(),
        [denial("plan", PLAN_UNSHOWN_REASON)]
    );
    assert_eq!(session.requests.open_request_count(session.session_id), 0);
    assert!(
        recorded
            .counters()
            .contains(&"driver.plan.notRecorded".to_owned()),
        "{:?}",
        recorded.counters()
    );
}

// Two plans whose records commit in the reverse of their asking: the plan committed last waits with
// its request held, and the one its record set aside is answered to wait. Killed by choosing the
// plans to answer by the order they were asked.
#[tokio::test(start_paused = true)]
async fn the_plan_recorded_last_stands_whatever_order_they_were_asked() {
    let session = ScriptedSession::new().await;
    session.hold_lead_turn("lead");
    let record = PlanRecord::registered(&session, true);
    session.request("first", &plan_exit());
    session.request("second", &plan_exit());
    settle().await;
    let (first, second) = (record.taken()[0].plan_id, record.taken()[1].plan_id);

    record.release_take(1);
    settle().await;
    assert!(
        session.channel.answers().is_empty(),
        "the second set nothing aside"
    );
    record.release_take(0);
    settle().await;

    assert_eq!(record.waiting(), [first]);
    assert_eq!(
        session.channel.answers(),
        [denial("second", PLAN_KEPT_REASON)]
    );
    assert_eq!(
        session
            .requests
            .held_plan_request(session.session_id, first)
            .map(|(request_id, _admission)| request_id)
            .as_deref(),
        Some("first")
    );
    assert!(
        session
            .requests
            .held_plan_request(session.session_id, second)
            .is_none()
    );
    assert_eq!(session.requests.open_request_count(session.session_id), 1);
}

// A plan record that keeps each plan taken, each hold ended and the plans waiting, whose takes
// wait while held, each on a gate of its own, and fail once told to. A take that passes its gate
// commits: it sets aside every plan still waiting, as the record's write does.
#[derive(Default)]
struct PlanRecord {
    requests: Arc<PlanRequests>,
    taken: Mutex<Vec<ProviderPlan>>,
    hold_ends: Mutex<Vec<ProviderPlanHoldEnd>>,
    waiting: Mutex<Vec<PlanId>>,
    is_holding: Mutex<bool>,
    take_gates: Mutex<Vec<Arc<Semaphore>>>,
    is_failing: Mutex<bool>,
}

impl PlanRecord {
    // A record registered on `session`'s requests, whose takes wait until released when `is_held`.
    fn registered(session: &ScriptedSession, is_held: bool) -> Arc<Self> {
        let record = Arc::new(Self::default());
        if is_held {
            record.hold_takes();
        }
        let port: Arc<dyn PlanPort> = record.clone();
        assert!(session.requests.dependencies.plans.register(port).is_ok());
        record
    }

    // Holds every take started from now until released.
    fn hold_takes(&self) {
        *lock(&self.is_holding) = true;
    }

    fn fail_takes(&self) {
        *lock(&self.is_failing) = true;
    }

    // Lets every held take through, and every later one.
    fn release_takes(&self) {
        *lock(&self.is_holding) = false;
        for gate in lock(&self.take_gates).iter() {
            gate.close();
        }
    }

    // Lets the take started `index`th through, the first being 0.
    fn release_take(&self, index: usize) {
        lock(&self.take_gates)[index].close();
    }

    fn taken(&self) -> Vec<ProviderPlan> {
        lock(&self.taken).clone()
    }

    fn hold_ends(&self) -> Vec<ProviderPlanHoldEnd> {
        lock(&self.hold_ends).clone()
    }

    fn waiting(&self) -> Vec<PlanId> {
        lock(&self.waiting).clone()
    }
}

impl PlanPort for PlanRecord {
    fn read_hand_off_plan(
        &self,
        _session_id: SessionId,
        _provider: ProviderId,
    ) -> BoxFuture<'_, Result<Option<HandOffPlan>, Box<dyn Error + Send + Sync>>> {
        async { Ok(None) }.boxed()
    }

    fn requests(&self) -> &Arc<PlanRequests> {
        &self.requests
    }

    fn take_plan(
        &self,
        plan: ProviderPlan,
    ) -> BoxFuture<'_, Result<PlanIntake, Box<dyn Error + Send + Sync>>> {
        let plan_id = plan.plan_id;
        let session_id = plan.session_id;
        lock(&self.taken).push(plan);
        let gate = lock(&self.is_holding).then(|| {
            let gate = Arc::new(Semaphore::new(0));
            lock(&self.take_gates).push(Arc::clone(&gate));
            gate
        });
        let is_failing = *lock(&self.is_failing);
        async move {
            if let Some(gate) = gate {
                // The gate only ever closes, which lets the take through.
                let _closed = gate.acquire().await;
            }
            if is_failing {
                return Err("the plan record could not be written".into());
            }
            self.requests
                .record(session_id, async {
                    Ok(std::mem::replace(&mut *lock(&self.waiting), vec![plan_id]))
                })
                .await
        }
        .boxed()
    }

    fn end_plan_hold(
        &self,
        hold_end: ProviderPlanHoldEnd,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        lock(&self.hold_ends).push(hold_end);
        async { Ok(()) }.boxed()
    }
}

fn plan_exit() -> Value {
    json!({
        "subtype": "can_use_tool",
        "tool_name": "ExitPlanMode",
        "tool_use_id": "call-1",
        "input": {"plan": "1. Read the code.\n2. Change it."},
    })
}

fn withdrawn(session: &ScriptedSession, plan_id: PlanId) -> ProviderPlanHoldEnd {
    ProviderPlanHoldEnd {
        session_id: session.session_id,
        plan_id,
        reason: PlanHoldEndedReason::Withdrawn,
    }
}

fn denial(request_id: &str, message: &str) -> (String, Value) {
    (
        request_id.to_owned(),
        json!({"behavior": "deny", "message": message}),
    )
}
