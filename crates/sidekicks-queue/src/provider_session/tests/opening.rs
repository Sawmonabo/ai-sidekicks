//! A session's provider session opened: a resume, a restart or a create records the binding
//! its process runs under with its cursor open, a resume answered on the leg's own binding records
//! nothing, a process whose binding's row fails is closed, and a create whose provider is missing
//! keeps its own failure when the session refuses its `providerMissing` notice.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt as _;
use rstest::rstest;
use serde_json::Map;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::ProviderSessionHandle;
use sidekicks_provider::driver::test_registry::new_run_id;
use sidekicks_provider::runtime_binding::test_store::spawned_build;
use sidekicks_std::mutex_lock::lock;
use tokio::time::timeout;

use super::{Opening, WAIT, take_row, unresolvable_provider};
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::test_opening::read_provider_missing_notices;
// Opening a session whose conversation an earlier daemon left resumes it, and a restart of its
// process brings it back the same way: each records the binding it minted on its predecessor's run,
// the binding's cursor open while the driver runs (the fixture's driver checks), and an opening
// also records its run's own binding, all under the one hold it took. Killed by the run's binding
// taking the session's lock again inside the open (the test times out), by the relaunch left
// unrecorded, and by a restart that opens no cursor before its process runs.
#[rstest]
#[case::open(false)]
#[case::restart(true)]
#[tokio::test]
async fn a_resume_or_a_restart_records_its_binding_under_its_own_hold(#[case] is_restart: bool) {
    let opening = Opening::new(Box::new(|_| {}), Box::new(|| {}), |_, _| {}).await;

    if is_restart {
        timeout(WAIT, opening.sessions.restart(opening.session_id))
            .await
            .expect("the restart takes its own lock once")
            .expect("the conversation comes back");
    } else {
        timeout(
            WAIT,
            opening.sessions.open(opening.session_id, opening.run_id),
        )
        .await
        .expect("the open takes its own lock once")
        .expect("the conversation resumes");
    }

    let bindings: Vec<(String, String)> = opening
        .database
        .reader()
        .prepare("SELECT id, run_id FROM runtime_bindings ORDER BY created_at, id")
        .expect("the test reads the bindings")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("the bindings read")
        .collect::<Result<_, _>>()
        .expect("each binding reads");
    assert_eq!(
        bindings.len(),
        if is_restart { 2 } else { 3 },
        "{bindings:?}"
    );
    assert!(
        bindings
            .iter()
            .any(|(id, bound_run_id)| id == opening.handed_id().as_str()
                && bound_run_id == opening.earlier_run_id.text().as_str()),
        "the relaunch is recorded on its predecessor's run: {bindings:?}"
    );
    assert!(
        is_restart
            || bindings
                .iter()
                .any(|(id, bound_run_id)| id != opening.predecessor_id.as_str()
                    && bound_run_id == opening.run_id.text().as_str()),
        "the opening run has its own binding: {bindings:?}"
    );
    assert_eq!(
        opening.following.followed(),
        vec![opening.session_id],
        "the idle sleep follows the opened session awake"
    );
}

// A process whose binding's row fails to write is closed, on a create and on a resume alike, so
// none runs under a binding with no row. Killed by either opening leaving the process running.
#[rstest]
#[case::create(true)]
#[case::resume(false)]
#[tokio::test]
async fn a_process_whose_binding_row_fails_is_closed(#[case] is_create: bool) {
    let opening = Opening::new(Box::new(|_| {}), Box::new(|| {}), |driver, watch| {
        let (handed_ids, store) = (Arc::clone(&watch.handed_ids), Arc::clone(&watch.store));
        driver.expect_create_session().returning(move |_params| {
            let binding_id = lock(&handed_ids)
                .last()
                .cloned()
                .expect("the create's process was handed a binding");
            let store = Arc::clone(&store);
            async move {
                take_row(&store, binding_id, new_run_id()).await;
                Ok(ProviderSessionHandle {
                    provider_session_id: "provider-session".to_owned(),
                    resume_handle: "conversation-2".to_owned(),
                    spawned_version: spawned_build("2.0.0", "/opt/provider/bin"),
                    runtime_metadata: Map::new(),
                })
            }
            .boxed()
        });
    })
    .await;
    if is_create {
        opening
            .database
            .reader()
            .execute("DELETE FROM runtime_bindings", [])
            .expect("the session is left with no conversation");
    } else {
        opening.is_row_taken.store(true, Ordering::SeqCst);
    }

    let opened = opening
        .sessions
        .open(opening.session_id, opening.run_id)
        .await;

    assert!(
        matches!(opened, Err(ProviderSessionError::Cursor(_))),
        "{opened:?}"
    );
    assert_eq!(opening.closes.load(Ordering::SeqCst), 1);
}

// A create whose provider is not installed, on a session whose history refuses the
// `providerMissing` notice `session.rebuilding`, still fails as its driver failed it and posts no
// notice. Killed by letting through only a `session.notFound` refusal (the open then answers the
// notice not posted).
#[tokio::test]
async fn a_refused_provider_missing_notice_keeps_the_starts_own_failure() {
    let opening = Opening::new(Box::new(|_| {}), Box::new(|| {}), |driver, _| {
        driver
            .expect_create_session()
            .returning(|_params| async { Err(unresolvable_provider()) }.boxed());
    })
    .await;
    opening
        .database
        .reader()
        .execute("DELETE FROM runtime_bindings", [])
        .expect("the session is left with no conversation");
    opening.is_notice_refused.store(true, Ordering::SeqCst);

    let opened = opening
        .sessions
        .open(opening.session_id, opening.run_id)
        .await;

    assert!(
        matches!(
            &opened,
            Err(ProviderSessionError::Driver(
                DriverError::ExecutableUnresolvable(_)
            ))
        ),
        "{opened:?}"
    );
    assert_eq!(
        read_provider_missing_notices(&opening.database.reader()),
        Vec::new()
    );
}
