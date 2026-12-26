//! The machine's one sign-in slot: held by a sign-in at this machine until it ends or a newer start
//! there ends it, and freed by a start whose flow could not start.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::channel::mpsc;
use futures::future::BoxFuture;
use futures::{FutureExt as _, StreamExt as _};
use sidekicks_contracts::provider::account::record::{
    ProviderAccountId, ProviderAccountNotification, ProviderSignInOutcome,
};
use sidekicks_contracts::provider::account::sign_in::{
    NewAccountSignIn, ProviderAccountSignInRequest, ProviderSignInArm,
};
use sidekicks_store::database::writer::test_file::TestDatabase;

use super::{
    RecordingPublisher, RecordingWatcher, ScriptedFlow, ScriptedLegs, Status, next_notification,
};
use crate::account::credential_home::CredentialHome;
use crate::account::credential_home::test_legs::RecordedSignOuts;
use crate::account::registry::open_test_registry;
use crate::account::sign_in::{ProviderSignInBroker, SignInOrigin};
use crate::driver::contract::account::{
    ProviderAccountLegs, ProviderSignInHandle, ProviderSignInLegs, ProviderSignInObservation,
    ProviderSignInStart,
};
use crate::driver::contract::error::DriverError;
use crate::driver::schema::schema_parts;
use crate::driver::stand_in_providers::stand_in_descriptor_of;
use crate::driver::test_registry::{first_provider, second_provider};

/// Legs whose first start fails as a flow that could not start, and whose every later start runs
/// as `inner`'s.
struct FirstStartFails {
    inner: ScriptedLegs,
    has_failed: AtomicBool,
}

impl ProviderSignInLegs for FirstStartFails {
    fn start_sign_in<'call>(
        &'call self,
        provider_account_id: ProviderAccountId,
        home: CredentialHome,
        arm: ProviderSignInArm,
        start: &'call mut ProviderSignInStart,
    ) -> BoxFuture<'call, Result<ProviderSignInHandle, DriverError>> {
        if !self.has_failed.swap(true, Ordering::SeqCst) {
            return async { Err(DriverError::Internal("the flow could not start".into())) }.boxed();
        }
        self.inner
            .start_sign_in(provider_account_id, home, arm, start)
    }

    fn finish_sign_in(
        &self,
        provider_account_id: ProviderAccountId,
        home: Option<CredentialHome>,
    ) -> BoxFuture<'_, Result<Option<ProviderSignInObservation>, DriverError>> {
        self.inner.finish_sign_in(provider_account_id, home)
    }
}

// Both providers send their flows to one receiver.
fn machine_slot_legs() -> (ScriptedLegs, mpsc::UnboundedReceiver<ScriptedFlow>) {
    let (flow_sender, flows) = mpsc::unbounded();
    let legs = ScriptedLegs {
        status: Status::Read {
            is_account_named: true,
        },
        flows: flow_sender,
        homes: Mutex::new(Vec::new()),
    };
    (legs, flows)
}

// The two providers share scripted legs so the test can observe cross-provider replacement.
async fn broker_over(
    legs: Arc<dyn ProviderSignInLegs>,
) -> (
    ProviderSignInBroker,
    mpsc::UnboundedReceiver<ProviderAccountNotification>,
    (TestDatabase, tempfile::TempDir),
) {
    let database = TestDatabase::new(schema_parts());
    let data_folder = tempfile::tempdir().expect("a data folder");
    let (registry, _writer) = open_test_registry(
        &database,
        data_folder.path(),
        Arc::new(stand_in_descriptor_of),
    )
    .await;
    let (published_sender, published) = mpsc::unbounded();
    let broker = ProviderSignInBroker::new(
        Arc::new(registry),
        HashMap::from([
            (first_provider(), Arc::clone(&legs)),
            (second_provider(), legs),
        ]),
        [first_provider(), second_provider()]
            .into_iter()
            .map(|provider| {
                (
                    provider,
                    Arc::new(RecordedSignOuts::default()) as Arc<dyn ProviderAccountLegs>,
                )
            })
            .collect(),
        Arc::new(RecordingPublisher(published_sender)),
        Arc::new(RecordingWatcher::default()),
        Arc::default(),
        Arc::default(),
    );
    (broker, published, (database, data_folder))
}

fn new_account() -> ProviderAccountSignInRequest {
    ProviderAccountSignInRequest::New(NewAccountSignIn {
        provider: second_provider(),
        arm: None,
    })
}

// While one account's sign-in at this machine holds the machine's one slot, a start from another
// device runs beside it, and another account's start at this machine is not refused: it ends the
// open attempt through the provider's own cancel, which settles failed with no reason, its minted
// home removed, and then starts. Killed by no slot (the open attempt is left beside the new one),
// by the slot applied to a start from another device, by the newer start refused, and by the
// replaced attempt settled canceled or with a reason, or keeping its home.
#[tokio::test]
async fn a_start_at_this_machine_ends_the_open_one_holding_the_machine_s_slot() {
    let (legs, mut flows) = machine_slot_legs();
    let (broker, mut published, _kept) = broker_over(Arc::new(legs)).await;

    let open = broker
        .start(
            ProviderAccountSignInRequest::New(NewAccountSignIn {
                provider: first_provider(),
                arm: None,
            }),
            SignInOrigin::ThisMachine,
        )
        .await
        .expect("the first sign-in at this machine starts");
    let open_flow = flows.next().await.expect("the first flow started");
    broker
        .start(new_account(), SignInOrigin::AnotherDevice)
        .await
        .expect("a sign-in from another device starts while the slot is held");
    let _device_flow = flows.next().await.expect("the other device's flow started");

    let newer = broker
        .start(new_account(), SignInOrigin::ThisMachine)
        .await
        .expect("a newer sign-in at this machine replaces the open one");
    let newer_flow = flows.next().await.expect("the newer flow started");

    let ProviderAccountNotification::SignInCompleted {
        attempt_id,
        outcome,
        failure_reason,
        ..
    } = next_notification(&mut published).await
    else {
        panic!("the replaced attempt reports its end");
    };
    assert_eq!(attempt_id, open.attempt_id);
    assert_eq!(outcome, ProviderSignInOutcome::Failed);
    assert_eq!(failure_reason, None);
    assert!(
        !open_flow.home.exists(),
        "the replaced new account keeps no home"
    );
    assert_ne!(newer.attempt_id, open.attempt_id);
    assert_ne!(newer_flow.account_id, open_flow.account_id);
    assert!(
        published.try_recv().is_err(),
        "the other device's attempt still runs"
    );
}

// A start at this machine whose flow could not start frees the machine's slot. Killed by a failed
// start's attempt left listed, which the next start at this machine waits on for good.
#[tokio::test]
async fn a_failed_start_at_this_machine_frees_the_machine_s_slot() {
    let (inner, mut flows) = machine_slot_legs();
    let legs = FirstStartFails {
        inner,
        has_failed: AtomicBool::new(false),
    };
    let (broker, _published, _kept) = broker_over(Arc::new(legs)).await;

    broker
        .start(new_account(), SignInOrigin::ThisMachine)
        .await
        .expect_err("the first flow could not start");
    broker
        .start(new_account(), SignInOrigin::ThisMachine)
        .await
        .expect("the next sign-in at this machine starts");
    flows.next().await.expect("the next flow started");
}
