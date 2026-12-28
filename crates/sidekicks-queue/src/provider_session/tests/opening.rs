//! A session's provider session opened: a resume, a restart or a create records the binding
//! its process runs under with its cursor open, a resume answered on the leg's own binding records
//! nothing, a process whose binding's row fails is closed, and a create whose provider is missing
//! keeps its own failure when the session refuses its `providerMissing` notice.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use rstest::rstest;
use rusqlite::params;
use serde_json::{Map, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::account::sign_in::{AccountsInFlight, InFlightGuard};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ObservedBinding, SessionProcessState,
};
use sidekicks_provider::driver::idle_sleep::SessionSleepState;
use sidekicks_provider::driver::registry::test_token;
use sidekicks_provider::driver::session_control::ProviderSessionHandle;
use sidekicks_provider::driver::session_control::RequestedEffort;
use sidekicks_provider::driver::test_registry::{first_provider, new_run_id, second_provider};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_provider::runtime_binding::test_store::{spawned_build, test_provider_account_id};
use sidekicks_provider::runtime_binding::writer::RuntimeBindingWriter as _;
use sidekicks_session::idle_sleep::openings::SessionProcessWaker;
use sidekicks_session::run::agent::SessionLead;
use sidekicks_session::run::engine::test_fixture::insert_run;
use sidekicks_std::keyed_lock::read_write::KeyedReadWriteLock;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::{Opening, WAIT, queue_on_test_account, take_row, unresolvable_provider};
use crate::agent_switch::RunTarget;
use crate::provider_session::OpeningTarget;
use crate::provider_session::account_starts::SessionAccountStarts;
use crate::provider_session::errors::ProviderSessionError;
use crate::provider_session::test_opening::read_provider_missing_notices;

// A move during the first sign-in must send the start to the new account's wait. Both opening
// and restarting then resume on that account and record their own binding.
#[rstest]
#[case::open(false, false)]
#[case::restart(true, false)]
#[case::shutdown(false, true)]
#[tokio::test]
async fn a_resume_or_a_restart_records_its_binding_under_its_own_hold(
    #[case] is_restart: bool,
    #[case] is_stopping: bool,
) {
    let switch = Arc::new(SigningIn::default());
    let target = ProviderAccountId::new("account-2".to_owned()).expect("a second account");
    let opening = Opening::new(
        Box::new({
            let target = target.clone();
            let switch = Arc::clone(&switch);
            move |params| {
                assert_eq!(params.provider_account_id, target);
                assert!(
                    switch.locks.try_write(first_provider()).is_none(),
                    "an account move cannot change the predecessor before the relaunch commits",
                );
            }
        }),
        Box::new(|| {}),
        |_, _| {},
    )
    .await;
    switch.register(&opening);
    let first = switch
        .accounts
        .begin(test_provider_account_id())
        .expect("the first sign-in holds the original account");
    let started = timeout(WAIT, async {
        let mut start = pin!(async {
            if is_restart {
                opening.sessions.restart(opening.session_id).await
            } else {
                opening
                    .sessions
                    .open(opening.session_id, opening.run_id, None)
                    .await
            }
        });
        switch.wait_for_start(start.as_mut()).await;
        opening
            .sessions
            .binding_cursors()
            .move_account(opening.predecessor_id.clone().into(), target.clone())
            .await
            .expect("the binding moves while the original account is busy");
        let second = switch
            .accounts
            .begin(target)
            .expect("a sign-in starts on the new account");
        drop(first);
        switch.wait_for_start(start.as_mut()).await;
        let _original_free = switch
            .accounts
            .begin(test_provider_account_id())
            .expect("the start released the old account before waiting for the new one");
        let lock = opening.changes.transition_lock();
        let Ok(hold) = lock.try_acquire(opening.session_id) else {
            panic!("the start held the session lock while waiting on the new account");
        };
        drop(second);
        if is_stopping {
            let held_alone = lock.queue_handle_count(opening.session_id);
            tokio::select! {
                () = lock.wait_for_queue_past(opening.session_id, held_alone) => {}
                _ = start.as_mut() => panic!("the start bypassed the session lock"),
            }
            opening.sessions.deps.stop.cancel();
        }
        drop(hold);
        start.await
    })
    .await
    .expect("the start finishes once the new account is free");
    if is_stopping {
        assert!(matches!(
            started,
            Err(ProviderSessionError::DaemonStopping { .. })
        ));
        assert!(lock(&opening.handed_ids).is_empty(), "no driver started");
        return;
    }
    started.expect("the conversation resumes");
    assert!(switch.locks.try_write(first_provider()).is_some());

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
        if is_create {
            driver
                .expect_observed_binding_for()
                .withf(|_, model| model == "test-model")
                .times(1)
                .returning(|_, _| ObservedBinding::default());
        }
        driver.expect_create_session().returning(move |_params| {
            let binding_id = lock(&handed_ids)
                .last()
                .cloned()
                .expect("the create's process was handed a binding");
            let store = Arc::clone(&store);
            async move {
                take_row(&store, binding_id, new_run_id()).await;
                Ok(ProviderSessionHandle {
                    resolved_model: None,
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
        .open(opening.session_id, opening.run_id, None)
        .await;

    assert!(
        matches!(opened, Err(ProviderSessionError::Cursor(_))),
        "{opened:?}"
    );
    assert_eq!(opening.closes.load(Ordering::SeqCst), 1);
}

fn hand_over_target(opening: &Opening, provider: &ProviderId) -> RunTarget {
    RunTarget {
        is_fresh: false,
        lead: SessionLead {
            agent_id: opening.lead_id,
            binding: serde_json::from_value(json!({
                "providerName": provider,
                "providerAccountId": null,
                "modelId": "target-model",
                "effort": "low",
                "outputSpeed": "fast",
                "largerWindow": 200_000,
                "options": [{"id": "targetOption", "value": true}]
            }))
            .expect("the destination binding reads"),
        },
        account: test_provider_account_id(),
    }
}

// A session with a conversation on the first provider, then a newer one on the second, whose lead
// is bound to the first again, waits on the first account and resumes its own conversation.
#[rstest]
#[case::open(false)]
#[case::wake(true)]
#[tokio::test]
async fn a_switch_back_resumes_that_providers_own_conversation(#[case] is_wake: bool) {
    let opening = Opening::new(
        Box::new(move |params| {
            assert_eq!(params.provider_account_id, test_provider_account_id());
            if !is_wake {
                assert_eq!(params.model.as_str(), "target-model");
                assert_eq!(
                    params.output_speed.as_ref().expect("speed").as_str(),
                    "fast"
                );
                assert_eq!(params.options[0].id.as_str(), "targetOption");
                assert_eq!(
                    params.effort,
                    Some(RequestedEffort::Level(test_token("low")))
                );
                assert_eq!(params.larger_window.expect("window").get(), 200_000);
            }
        }),
        Box::new(|| {}),
        |_, _| {},
    )
    .await;
    let second_run_id = new_run_id();
    insert_run(
        &opening.database,
        opening.session_id,
        second_run_id,
        "completed",
    );
    opening
        .database
        .reader()
        .execute(
            "UPDATE session_events
                SET payload = json_set(payload, '$.admittedProviderAccountId', 'account-3')
              WHERE run_id = ?1",
            [opening.run_id.text().as_str()],
        )
        .expect("the admission names neither conversation's account");
    // The lead's own run, so only the provider's condition keeps its conversation out.
    queue_on_test_account(
        &opening.database,
        opening.session_id,
        &opening.lead_id,
        second_run_id,
        3,
    );
    opening
        .database
        .reader()
        .execute(
            "INSERT INTO runtime_bindings (id, run_id, provider_name, contract_version,
               cli_version_raw, cli_version_semver, resume_handle, spawn_config, runtime_metadata,
               created_at, updated_at)
             SELECT ?1, ?2, ?3, contract_version, cli_version_raw, cli_version_semver,
                    resume_handle, json_set(spawn_config, '$.providerAccountId', 'account-2'),
                    runtime_metadata, ?4, ?4
               FROM runtime_bindings WHERE id = ?5",
            params![
                mint_runtime_binding_id().as_str(),
                second_run_id.text().as_str(),
                second_provider().as_str(),
                WireInstant::now().as_str(),
                opening.predecessor_id.as_str(),
            ],
        )
        .expect("the session ran on the second provider after the first");

    if is_wake {
        let state = after_sign_in(
            &opening,
            opening.sessions.wake_process(opening.session_id, None),
        )
        .await
        .expect("the switch back wakes");
        assert_eq!(state, SessionSleepState::Awake);
    } else {
        let mut target = hand_over_target(&opening, &first_provider());
        target.account = ProviderAccountId::new("account-4".to_owned()).expect("a new default");
        after_sign_in(
            &opening,
            opening
                .sessions
                .open(
                    opening.session_id,
                    opening.run_id,
                    Some(OpeningTarget::HandOver(&target, None)),
                )
                .boxed(),
        )
        .await
        .expect("the switch back resumes");
    }

    let relaunched: (String, String) = opening
        .database
        .reader()
        .query_row(
            "SELECT run_id, provider_name FROM runtime_bindings WHERE id = ?1",
            [opening.handed_id().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("the resumed binding reads");
    assert_eq!(
        relaunched,
        (
            opening.earlier_run_id.text().as_str().to_owned(),
            first_provider().as_str().to_owned()
        ),
        "the first provider's own conversation is the one resumed"
    );
}

// The old process may exit during sign-in. Only a surviving process needs a close when
// the hand-over starts on the new provider, before the lead's binding moves.
#[rstest]
#[case::survived(SessionProcessState::Live, 1)]
#[case::exited(SessionProcessState::Down, 0)]
#[tokio::test]
async fn an_opening_handed_a_provider_opens_on_it_before_the_binding_moves(
    #[case] state: SessionProcessState,
    #[case] old_closes: usize,
) {
    let opening = Opening::new(Box::new(|_| {}), Box::new(|| {}), |driver, _| {
        driver
            .expect_session_process_state()
            .times(1)
            .return_const(state);
        driver.expect_create_session().times(1).returning(|params| {
            assert_eq!(params.provider_account_id, test_provider_account_id());
            assert_eq!(params.model.as_str(), "target-model");
            assert_eq!(
                params.output_speed.as_ref().expect("speed").as_str(),
                "fast"
            );
            assert_eq!(params.options[0].id.as_str(), "targetOption");
            assert_eq!(
                params.effort,
                Some(RequestedEffort::Level(test_token("low")))
            );
            assert_eq!(params.larger_window.expect("window").get(), 200_000);
            async {
                Ok(ProviderSessionHandle {
                    resolved_model: None,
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

    let _sweep = opening.attach_sweep();
    opening.sessions.record_test_opening(opening.session_id);
    opening
        .database
        .reader()
        .execute(
            "UPDATE runtime_bindings
                SET spawn_config = json_set(spawn_config, '$.providerAccountId', 'account-2')",
            [],
        )
        .expect("the old provider runs on a different account");
    opening
        .database
        .reader()
        .execute(
            "UPDATE session_events
            SET payload = json_set(payload, '$.admittedProviderAccountId', 'account-3')
          WHERE run_id = ?1",
            [opening.run_id.text().as_str()],
        )
        .expect("the old admission names a different account");
    opening
        .database
        .reader()
        .execute(
            "UPDATE provider_accounts SET provider = ?1 WHERE account_id = ?2",
            [
                second_provider().as_str(),
                test_provider_account_id().as_str(),
            ],
        )
        .expect("the target provider has the current account");
    let target = hand_over_target(&opening, &second_provider());
    after_sign_in(
        &opening,
        opening
            .sessions
            .open(
                opening.session_id,
                opening.run_id,
                Some(OpeningTarget::HandOver(&target, None)),
            )
            .boxed(),
    )
    .await
    .expect("the session opens on the handed provider");

    let provider: String = opening
        .database
        .reader()
        .query_row(
            "SELECT provider_name FROM runtime_bindings WHERE run_id = ?1",
            [opening.run_id.text().as_str()],
            |row| row.get(0),
        )
        .expect("the run's binding reads");
    assert_eq!(provider, second_provider().as_str());
    assert_eq!(opening.resumed_runs.taken().len(), 0, "nothing is resumed");
    assert_eq!(
        opening.closes.load(Ordering::SeqCst),
        old_closes,
        "only a surviving process needs a close"
    );
    opening
        .sessions
        .close_failed_hand_over(opening.session_id, &second_provider())
        .await
        .expect("the target refused its first turn");
    assert_eq!(
        opening.closes.load(Ordering::SeqCst),
        old_closes + 1,
        "the failed target stopped"
    );
    assert!(!opening.sessions.is_opened(opening.session_id));
    let stored = opening
        .sessions
        .read_stored_resume(opening.session_id)
        .await
        .expect("the old binding is readable")
        .expect("the old conversation remains");
    assert_eq!(stored.binding_id, opening.predecessor_id);
    assert_eq!(stored.resume.provider_account_id.as_str(), "account-2");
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
        .open(opening.session_id, opening.run_id, None)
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

// The test's switch tells the test when a start reaches the account held for sign-in.
#[derive(Default)]
struct SigningIn {
    accounts: Arc<AccountsInFlight>,
    locks: KeyedReadWriteLock<ProviderId>,
    waiting: Notify,
}

impl SigningIn {
    fn register(self: &Arc<Self>, opening: &Opening) {
        opening
            .sessions
            .register_account_starts(Arc::clone(self) as Arc<_>)
            .expect("the account switch is registered once");
    }

    async fn wait_for_start(&self, start: impl Future) {
        tokio::select! {
            () = self.waiting.notified() => {}
            _ = start => panic!("the start did not wait for its account"),
        }
    }
}

impl SessionAccountStarts for SigningIn {
    fn check_capacity(
        &self,
        _: SessionId,
        _: &sidekicks_contracts::agent::definition::binding::AgentProviderBinding,
    ) -> Option<BoxFuture<'static, ()>> {
        None
    }

    fn provider_locks(&self) -> &KeyedReadWriteLock<ProviderId> {
        &self.locks
    }

    fn watch_hand_over(
        &self,
        _: SessionId,
        _: &SessionLead,
    ) -> Option<crate::provider_session::account_starts::HandOverFollow> {
        None
    }

    fn pending_move(
        &self,
        _: sidekicks_provider::driver::contract::account::MoveTarget,
        _: &ProviderId,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        None
    }

    fn hold_account_free(
        &self,
        account: ProviderAccountId,
    ) -> BoxFuture<'_, Result<Option<Arc<InFlightGuard>>, DomainError>> {
        async move {
            let guard = self
                .accounts
                .take_when_free(|| {
                    let held = self.accounts.begin(account.clone());
                    if held.is_none() {
                        self.waiting.notify_one();
                    }
                    held
                })
                .await;
            Ok(Some(Arc::new(guard)))
        }
        .boxed()
    }

    fn follow_if_account_gone(&self, _: ProviderId, _: ProviderAccountId) {
        panic!("the target account is still registered");
    }
}

// A start may wait for the target account but must not block a process exit during the wait.
async fn after_sign_in<Answer>(opening: &Opening, start: impl Future<Output = Answer>) -> Answer {
    let switch = Arc::new(SigningIn::default());
    switch.register(opening);
    let sign_in = switch
        .accounts
        .begin(test_provider_account_id())
        .expect("the sign-in holds the target account");
    timeout(WAIT, async {
        let mut start = pin!(start);
        switch.wait_for_start(start.as_mut()).await;
        opening
            .sessions
            .forget_gone_process(opening.session_id)
            .await
            .expect("a process exit is handled while sign-in holds the account");
        drop(sign_in);
        start.await
    })
    .await
    .expect("sign-in leaves the session lock free and the start finishes")
}
