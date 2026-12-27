//! The mutating calls the daemon has taken and not yet finished. The gateway runs several calls at
//! once, so a write a client asked for can still be on its way when a flush or a stop arrives; the
//! flush waits for those calls before it answers, and a stop, for a bounded time, before it closes
//! the database.

use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_std::bounded_wait::wait_within;
use sidekicks_std::mutex_lock::lock;
use tokio_util::sync::CancellationToken;

use crate::registry::{Dispatch, DispatchError, HandlerContext, MethodRegistry, Reply, Request};

/// A recorded mutating call's place: ids rise in the order the gate records calls, so a call
/// recorded earlier has a smaller id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RecordedCallId(u64);

/// The gate that records every mutating call as it is dispatched, before the gateway reads the
/// connection's next call, and hands the call its id in its `HandlerContext`.
pub struct InFlightMutations {
    /// The dispatch the calls go on to.
    next: Arc<dyn Dispatch>,
    /// The frozen registry, whose entries say which method mutates.
    registry: Arc<MethodRegistry>,
    /// The recorded calls still running.
    calls: Arc<Mutex<RecordedCalls>>,
}

/// The recorded calls still running, each with its completion handle.
#[derive(Default)]
struct RecordedCalls {
    /// An idle restart has stopped admission. No call can acquire a new record.
    closed: bool,
    /// The id the next recorded call takes.
    next_id: u64,
    /// Each running call's completion handle, canceled once the call ends, in the order recorded.
    running: BTreeMap<RecordedCallId, CancellationToken>,
}

/// The service's final synchronous admission decision. Dropping without closing
/// lets subsequent calls proceed normally.
pub struct IdleCalls<'a>(MutexGuard<'a, RecordedCalls>);

impl IdleCalls<'_> {
    /// Stop admitting mutations before the closed frame is sent.
    pub fn close(mut self) {
        self.0.closed = true;
    }
}

/// One recorded call: dropped when the call's future finishes or is dropped, which forgets it and
/// settles its completion handle.
struct RecordedCall {
    calls: Arc<Mutex<RecordedCalls>>,
    id: RecordedCallId,
    completion: CancellationToken,
}

impl InFlightMutations {
    /// Whether the serving socket can take another connection.
    pub fn is_accepting(&self) -> bool {
        !lock(&self.calls).closed
    }

    /// Capture before reading state that can be changed by a call, including terminal input.
    pub fn position(&self) -> Option<RecordedCallId> {
        let calls = lock(&self.calls);
        (!calls.closed).then_some(RecordedCallId(calls.next_id))
    }

    /// Keep the idle interval through the final decision, only if no call raced the reading.
    pub fn idle_at(&self, position: RecordedCallId) -> Option<IdleCalls<'_>> {
        let calls = lock(&self.calls);
        (!calls.closed && calls.next_id == position.0 && calls.running.is_empty())
            .then_some(IdleCalls(calls))
    }

    /// The gate over `next`; `registry` is the frozen registry whose entries say which method
    /// mutates.
    pub fn new(next: Arc<dyn Dispatch>, registry: Arc<MethodRegistry>) -> Self {
        Self {
            next,
            registry,
            calls: Arc::new(Mutex::new(RecordedCalls::default())),
        }
    }

    /// Resolves once every mutating call recorded before `caller` has finished, answered or
    /// failed; `caller` is the waiting call's own `recorded_call`, and `None` (a wait outside a
    /// recorded call) waits for every call running now. A call recorded later never extends the
    /// wait, so a busy daemon still answers its flush and two flushes never wait on each other.
    pub async fn wait_for_pending(&self, caller: Option<RecordedCallId>) {
        for completion in self.running_calls(caller) {
            completion.cancelled().await;
        }
    }

    /// As `wait_for_pending`, giving up after `bound`; answers how many of those calls were still
    /// running then, `0` when every one finished in time.
    pub async fn wait_for_pending_within(
        &self,
        caller: Option<RecordedCallId>,
        bound: Duration,
    ) -> usize {
        let running = self.running_calls(caller);
        let all_finished = pin!(async {
            for completion in &running {
                completion.cancelled().await;
            }
        });
        match wait_within(all_finished, bound, None).await {
            Some(()) => 0,
            None => running
                .iter()
                .filter(|completion| !completion.is_cancelled())
                .count(),
        }
    }

    /// The completion handles of the calls running now that were recorded before `caller`.
    fn running_calls(&self, caller: Option<RecordedCallId>) -> Vec<CancellationToken> {
        let calls = lock(&self.calls);
        let running = match caller {
            Some(caller) => calls.running.range(..caller),
            None => calls.running.range(..),
        };
        running.map(|(_, completion)| completion.clone()).collect()
    }
}

impl Dispatch for InFlightMutations {
    fn dispatch(
        &self,
        request: Request,
        mut context: HandlerContext,
    ) -> BoxFuture<'static, Result<Reply, DispatchError>> {
        let is_mutating = self
            .registry
            .descriptor_for(&request.method, &context)
            .is_some_and(|descriptor| descriptor.is_mutating);
        if !is_mutating {
            return self.next.dispatch(request, context);
        }
        let Some(recorded) = record(Arc::clone(&self.calls)) else {
            return async { Err(DispatchError::Canceled) }.boxed();
        };
        context.recorded_call = Some(recorded.id);
        let call = self.next.dispatch(request, context);
        async move {
            let _recorded = recorded;
            call.await
        }
        .boxed()
    }
}

impl Drop for RecordedCall {
    fn drop(&mut self) {
        lock(&self.calls).running.remove(&self.id);
        self.completion.cancel();
    }
}

/// Records a call as running and answers its record, which forgets it when dropped.
fn record(calls: Arc<Mutex<RecordedCalls>>) -> Option<RecordedCall> {
    let completion = CancellationToken::new();
    let id = {
        let mut recorded = lock(&calls);
        if recorded.closed {
            return None;
        }
        let id = RecordedCallId(recorded.next_id);
        recorded.next_id += 1;
        recorded.running.insert(id, completion.clone());
        id
    };
    Some(RecordedCall {
        calls,
        id,
        completion,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::pin::pin;
    use std::sync::{Arc, Mutex, OnceLock, Weak};
    use std::time::Duration;

    use futures::FutureExt as _;
    use serde_json::json;
    use sidekicks_contracts::method::{Method, MethodDescriptor, ProcedureType};
    use sidekicks_contracts::schema::received_check;
    use sidekicks_contracts::typescript::TypeName;
    use sidekicks_contracts::wire::attachment::check_received;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use super::InFlightMutations;
    use crate::call_fixtures::{Nothing, context, request};
    use crate::registry::{Dispatch, HandlerContext, MethodRegistryBuilder, Request};

    struct Write;

    impl Method for Write {
        type Params = Nothing;
        type Result = Nothing;
        const DESCRIPTOR: MethodDescriptor = MethodDescriptor {
            method: "test.write",
            procedure_type: ProcedureType::Mutation,
            is_mutating: true,
            params: TypeName::of::<Nothing>(),
            result: TypeName::of::<Nothing>(),
            emission: None,
            refusals: &[],
            received_check: received_check::<Nothing>,
            check_params: check_received::<Nothing>,
            keyed: false,
            takes_call_slot: true,
        };
    }

    /// A mutation whose handler waits for the mutating calls before it, as `daemon.flush` does.
    struct Flush;

    impl Method for Flush {
        type Params = Nothing;
        type Result = Nothing;
        const DESCRIPTOR: MethodDescriptor = MethodDescriptor {
            method: "test.flush",
            ..Write::DESCRIPTOR
        };
    }

    fn call(method: &str) -> Request {
        request(method, Some(&json!({})))
    }

    fn write() -> Request {
        call("test.write")
    }

    #[tokio::test(start_paused = true)]
    async fn waits_hold_for_prior_mutations_and_do_not_follow_later_calls() {
        let first_release = CancellationToken::new();
        let later_release = CancellationToken::new();
        let releases = Mutex::new(VecDeque::from([
            first_release.clone(),
            later_release.clone(),
        ]));
        let (started, mut has_started) = mpsc::unbounded_channel();
        let gate: Arc<OnceLock<Weak<InFlightMutations>>> = Arc::default();
        let handler_gate = Arc::clone(&gate);
        let mut builder = MethodRegistryBuilder::new();
        builder
            .register::<Write, _>(move |nothing, _context| {
                let release = releases
                    .lock()
                    .expect("no test thread panics holding it")
                    .pop_front()
                    .expect("the test queues a release per call");
                started.send(()).expect("the test listens");
                async move {
                    release.cancelled().await;
                    Ok(nothing)
                }
                .boxed()
            })
            .expect("the write registers");
        builder
            .register::<Flush, _>(move |nothing, context: HandlerContext| {
                let in_flight = handler_gate
                    .get()
                    .and_then(Weak::upgrade)
                    .expect("the gate is built");
                async move {
                    in_flight.wait_for_pending(context.recorded_call).await;
                    Ok(nothing)
                }
                .boxed()
            })
            .expect("the flush registers");
        let registry = Arc::new(builder.freeze());
        let in_flight = Arc::new(InFlightMutations::new(
            Arc::clone(&registry) as Arc<dyn Dispatch>,
            registry,
        ));
        assert!(
            gate.set(Arc::downgrade(&in_flight)).is_ok(),
            "the gate is set once"
        );

        let first = in_flight.dispatch(write(), context(1));
        let mut flush = pin!(in_flight.dispatch(call("test.flush"), context(1)));
        let later_flush = in_flight.dispatch(call("test.flush"), context(2));
        let first = tokio::spawn(first);
        has_started.recv().await.expect("the first call starts");
        let mut wait = pin!(in_flight.wait_for_pending(None));
        assert!(futures::poll!(wait.as_mut()).is_pending(), "the wait began");
        assert!(
            tokio::time::timeout(Duration::from_secs(1), flush.as_mut())
                .await
                .is_err(),
            "the flush waits for the write dispatched before it"
        );

        let later = tokio::spawn(in_flight.dispatch(write(), context(1)));
        has_started.recv().await.expect("the later call starts");
        first_release.cancel();
        first
            .await
            .expect("the first call ran")
            .expect("the first call answers");
        let ((), flushed, later_flushed) = tokio::time::timeout(
            Duration::from_secs(1),
            futures::future::join3(wait, flush, later_flush),
        )
        .await
        .expect("the waits end before the later write and without a flush waiting for itself");
        flushed.expect("the flush answers");
        later_flushed.expect("the later flush answers");

        assert_eq!(
            in_flight
                .wait_for_pending_within(None, Duration::from_millis(10))
                .await,
            1,
            "the later call is still running at the bound"
        );
        later_release.cancel();
        later
            .await
            .expect("the later call ran")
            .expect("the later call answers");
    }
}
