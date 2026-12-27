//! The service's lifecycle verbs: the flush a quit sends, the stop and restart Settings › Runtime
//! and the command line send, and the answer to main's ping on a quiet link.

use std::sync::{Arc, OnceLock, Weak};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::daemon::lifecycle::{
    DaemonFlush, DaemonFlushResponse, DaemonLifecycleAccepted, DaemonPing, DaemonRestart,
    DaemonStop,
};
use sidekicks_contracts::method::Method;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::BoolLiteral;
use sidekicks_ipc::in_flight_mutations::{InFlightMutations, RecordedCallId};
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_store::database::writer::DatabaseWriter;

use crate::daemon::process::stop::DaemonStopReason;

/// The socket owns the gate and its registry. Registered handlers borrow it only for a call.
pub(crate) type ServingAdmission = Arc<OnceLock<Weak<InFlightMutations>>>;

/// Resolves once every write pending at the call is durable; stops nothing. It takes the call's
/// own in-flight record, so a wait on the pending mutations excludes the flush itself.
pub(crate) type FlushWrites = Arc<
    dyn Fn(Option<RecordedCallId>) -> BoxFuture<'static, Result<(), HandlerError>> + Send + Sync,
>;

/// What the lifecycle verbs act on: the running daemon.
#[derive(Clone)]
pub(crate) struct LifecycleMethodsDeps {
    /// The flush of the pending writes.
    pub(crate) flush: FlushWrites,
    /// Starts the daemon's stop for the reason given; it runs once the call's reply is queued, so
    /// the reply is written before the stop closes the connection. The stop waits for the writes
    /// already under way within its drain bound.
    pub(crate) accept_stop: Arc<dyn Fn(DaemonStopReason) + Send + Sync>,
}

/// The serving socket's flush: waits for every mutating call `in_flight` recorded before the
/// flush's own, then for every write those calls sent `writer` to commit. `in_flight` is set once
/// the socket's gate chain is built over the frozen registry, before the socket takes a call.
pub(crate) fn flush_writes(
    in_flight: ServingAdmission,
    writer: Arc<DatabaseWriter>,
) -> FlushWrites {
    Arc::new(move |caller| {
        let in_flight = in_flight.get().and_then(Weak::upgrade);
        let writer = Arc::clone(&writer);
        async move {
            in_flight
                .ok_or(HandlerError::Canceled)?
                .wait_for_pending(caller)
                .await;
            writer.flush().await;
            Ok(())
        }
        .boxed()
    })
}

/// Registers `daemon.flush`, `daemon.stop`, `daemon.restart` and `daemon.ping`. A stop goes ahead
/// with no wait for the other connected clients; a restart ends the daemon as a stop does, and its
/// caller starts it again. Fails the start when a method is already registered.
pub(crate) fn register_lifecycle_methods(
    registry: &mut MethodRegistryBuilder,
    deps: &LifecycleMethodsDeps,
) -> Result<(), RegistrationError> {
    let flush = Arc::clone(&deps.flush);
    registry.register::<DaemonFlush, _>(move |_: EmptyPayload, context: HandlerContext| {
        let flushed = flush(context.recorded_call);
        async move {
            flushed.await?;
            Ok(DaemonFlushResponse {
                flushed: BoolLiteral,
            })
        }
        .boxed()
    })?;
    register_stop::<DaemonStop>(registry, deps, DaemonStopReason::Stop)?;
    register_stop::<DaemonRestart>(registry, deps, DaemonStopReason::Restart)?;
    // The answer arriving is the whole of it.
    registry.register::<DaemonPing, _>(|_: EmptyPayload, _context: HandlerContext| {
        async { Ok(EmptyPayload {}) }.boxed()
    })
}

// Registers a verb that accepts the daemon's stop for `reason`.
fn register_stop<M>(
    registry: &mut MethodRegistryBuilder,
    deps: &LifecycleMethodsDeps,
    reason: DaemonStopReason,
) -> Result<(), RegistrationError>
where
    M: Method<Params = EmptyPayload, Result = DaemonLifecycleAccepted> + 'static,
{
    let accept_stop = Arc::clone(&deps.accept_stop);
    registry.register::<M, _>(move |_: EmptyPayload, context: HandlerContext| {
        let accept_stop = Arc::clone(&accept_stop);
        context.after_reply.set(move || accept_stop(reason));
        async {
            Ok(DaemonLifecycleAccepted {
                accepted: BoolLiteral,
            })
        }
        .boxed()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use futures::FutureExt as _;
    use serde_json::{Value, json};
    use sidekicks_contracts::daemon::lifecycle::{DaemonFlush, DaemonRestart, DaemonStop};
    use sidekicks_contracts::method::Method as _;
    use sidekicks_contracts::session::controls::methods::SessionMaxStepsUpdate;
    use sidekicks_ipc::call_fixtures::{context, request};
    use sidekicks_ipc::in_flight_mutations::InFlightMutations;
    use sidekicks_ipc::registry::{Dispatch, DispatchError, MethodRegistryBuilder, Reply};
    use sidekicks_session::console_state::read_session_max_steps_per_turn;
    use sidekicks_std::mutex_lock::lock;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
    use sidekicks_store::events::log_service::test_fixture::open_log;
    use tokio::sync::oneshot;

    use super::{LifecycleMethodsDeps, flush_writes, register_lifecycle_methods};
    use crate::daemon::process::stop::DaemonStopReason;
    use crate::daemon::schema::schema_parts;
    use crate::ipc::handlers::session::max_steps::register_session_max_steps;

    fn answer(reply: Result<Reply, DispatchError>) -> Value {
        let Ok(Reply::Result(answer)) = reply else {
            panic!("the call answers");
        };
        serde_json::from_slice(&answer.json).expect("the answer is JSON")
    }

    #[tokio::test]
    async fn stop_and_restart_take_effect_only_after_their_reply() {
        let stops = Arc::new(Mutex::new(Vec::new()));
        let recorded_stops = Arc::clone(&stops);
        let mut builder = MethodRegistryBuilder::new();
        register_lifecycle_methods(
            &mut builder,
            &LifecycleMethodsDeps {
                flush: Arc::new(|_| async { Ok(()) }.boxed()),
                accept_stop: Arc::new(move |reason| lock(&recorded_stops).push(reason)),
            },
        )
        .expect("the lifecycle verbs register");
        let registry = builder.freeze();
        let mut accepted = Vec::new();
        for (method, reason) in [
            (DaemonStop::DESCRIPTOR.method, DaemonStopReason::Stop),
            (DaemonRestart::DESCRIPTOR.method, DaemonStopReason::Restart),
        ] {
            let context = context(1);
            let after_reply = context.after_reply.clone();
            let reply = registry
                .dispatch(request(method, Some(&json!({}))), context)
                .await;
            assert_eq!(answer(reply), json!({ "accepted": true }));
            assert_eq!(*lock(&stops), accepted, "{method} waits for its reply");
            after_reply.run();
            accepted.push(reason);
            assert_eq!(*lock(&stops), accepted);
        }
    }

    #[tokio::test]
    async fn a_flush_waits_for_session_writes_and_leaves_the_daemon_running() {
        let database = TestDatabase::new(schema_parts());
        let (release, released) = oneshot::channel();
        let log = open_log(&database, Some(released)).await;
        let session_id = test_session_id();
        insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
        let gate = Arc::new(OnceLock::new());
        let mut builder = MethodRegistryBuilder::new();
        register_session_max_steps(&mut builder, Arc::clone(&log.writer))
            .expect("the session settings method registers");
        register_lifecycle_methods(
            &mut builder,
            &LifecycleMethodsDeps {
                flush: flush_writes(Arc::clone(&gate), log.writer),
                accept_stop: Arc::new(|_reason| panic!("a flush must leave the daemon running")),
            },
        )
        .expect("the lifecycle verbs register");
        let registry = Arc::new(builder.freeze());
        let in_flight = Arc::new(InFlightMutations::new(
            Arc::clone(&registry) as Arc<dyn Dispatch>,
            registry,
        ));
        assert!(
            gate.set(Arc::downgrade(&in_flight)).is_ok(),
            "the gate is set once"
        );
        let mut update = in_flight.dispatch(
            request(
                SessionMaxStepsUpdate::DESCRIPTOR.method,
                Some(&json!({ "sessionId": session_id, "maxStepsPerTurn": 3 })),
            ),
            context(1),
        );
        assert!(
            futures::poll!(&mut update).is_pending(),
            "the write is held"
        );
        let flush_call = context(2);
        let after_reply = flush_call.after_reply.clone();
        let mut flush = in_flight.dispatch(
            request(DaemonFlush::DESCRIPTOR.method, Some(&json!({}))),
            flush_call,
        );
        assert!(
            futures::poll!(&mut flush).is_pending(),
            "flush waits for the write"
        );
        release
            .send(Ok(()))
            .expect("the writer is holding its writes");

        let flushed = tokio::time::timeout(Duration::from_secs(10), async {
            let (updated, flushed) = tokio::join!(update, flush);
            assert_eq!(answer(updated)["maxStepsPerTurn"], 3);
            flushed
        })
        .await
        .expect("flush answers without waiting on itself");
        assert_eq!(answer(flushed), json!({ "flushed": true }));
        after_reply.run();
        let stored = read_session_max_steps_per_turn(&database.reader(), &session_id)
            .expect("the setting reads")
            .expect("the flush leaves the setting committed");
        assert_eq!(stored.get(), 3);
    }
}
