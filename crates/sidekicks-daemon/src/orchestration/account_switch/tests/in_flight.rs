//! A switch and the sign-ins and resets that put its account in flight: the switch holds its
//! account until every move has landed, and a switch onto an account a sign-in holds moves the
//! mark at once and its sessions once the sign-in lets the account go.

use std::sync::Arc;
use std::time::Duration;

use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::driver::test_registry::first_provider;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use super::{
    HealthObservation, HealthObserver, ScriptedMove, SwitchTarget, WireInstant, actor, fixture,
};

// The longest the test waits for the switch's task.
const SWITCH_WAIT: Duration = Duration::from_secs(10);

// A switch holds its account in flight from its refusals until every move has landed, so no
// sign-in or reset starts in the home meanwhile, and lets it go with the provider's lock, before
// any moved lead's first request comes: a second switch onto the account, waiting on that lock
// while the first lands, is made. Killed by the account only checked, not put in flight (the move
// finds it free), by it kept until the first requests settle (the second switch never lets it go,
// the first request never coming), and by it let go after the lock, as a race between worker
// threads that a run may not catch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_holds_its_account_in_flight_until_every_move_has_landed() {
    let fixture = fixture().await;
    let old = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let to = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let session = fixture
        .session(
            STAND_IN_PROVIDERS[0].id,
            &old,
            None,
            PermissionLevel::Ask,
            true,
        )
        .await;
    lock(&fixture.legs.script).insert(session, ScriptedMove::FirstRequestNeverComes);
    let (open_gate, gate) = oneshot::channel();
    *lock(&fixture.legs.gate) = Some(gate);

    fixture
        .switch
        .make_current(SwitchTarget::Manual(to.clone()), actor())
        .await
        .expect("the switch is made");
    let holder_handles = fixture.switch.locks.handle_count(&first_provider());
    let second_switch = Arc::clone(&fixture.switch);
    let second_to = to.clone();
    let second = tokio::spawn(async move {
        second_switch
            .make_current(SwitchTarget::Manual(second_to), actor())
            .await
    });
    fixture
        .switch
        .locks
        .wait_for_handles_past(&first_provider(), holder_handles)
        .await;
    open_gate.send(()).expect("the first switch's move waits");
    let second = second.await.expect("the second switch's caller ends");
    // Held once both switches have let it go, each letting the account go first.
    drop(fixture.switch.locks.write(first_provider()).await);
    let is_to_in_flight = fixture.accounts_in_flight.is_in_flight(&to);

    assert!(second.is_ok(), "a second switch onto the account is made");
    // Each move found its target in flight, the second switch's too where it moved the session.
    let target_in_flight = lock(&fixture.legs.is_target_in_flight).clone();
    assert!(target_in_flight.first() == Some(&true) && !target_in_flight.contains(&false));
    assert!(!is_to_in_flight);
}

// A switch onto an account whose sign-in is open is not refused: the mark moves at the press and
// the caller is answered as for a free account, naming the session it moves, while the session
// moves only once the sign-in lets the account go, with the provider's lock free meanwhile so a
// switch elsewhere on the provider never waits behind the sign-in. Killed by the switch refused,
// by the mark held until the sign-in ends, by a move sent while the sign-in holds the account, by
// the provider's lock held through the wait, and by the moves never sent once it is let go.
#[tokio::test]
async fn a_switch_onto_an_account_signing_in_moves_the_mark_at_once() {
    let fixture = fixture().await;
    let old = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let to = fixture
        .register(ProviderAccountHealthState::ReauthRequired)
        .await;
    let session = fixture
        .session(
            STAND_IN_PROVIDERS[0].id,
            &old,
            None,
            PermissionLevel::Ask,
            true,
        )
        .await;
    let sign_in = fixture
        .accounts_in_flight
        .begin(to.clone())
        .expect("no act holds the account");

    let made = fixture
        .switch
        .make_current(SwitchTarget::Manual(to.clone()), actor())
        .await
        .expect("a switch onto an account signing in is made");

    assert!(made.mark.is_moved);
    assert_eq!(made.mark.account.account_id, to);
    assert_eq!(fixture.current().await, std::slice::from_ref(&to));
    assert_eq!(made.moving_sessions, [session]);
    drop(
        tokio::time::timeout(SWITCH_WAIT, fixture.switch.locks.write(first_provider()))
            .await
            .expect("the provider's lock is free while the sign-in holds the account"),
    );
    assert!(
        lock(&fixture.legs.calls).is_empty(),
        "a session was moved while the sign-in held the account"
    );

    fixture
        .accounts
        .record_health(
            &to,
            &HealthObservation {
                state: ProviderAccountHealthState::Authenticated,
                observed_at: WireInstant::now(),
            },
            HealthObserver::Background,
        )
        .await
        .expect("the login has been renewed");
    drop(sign_in);
    tokio::time::timeout(SWITCH_WAIT, made.settled)
        .await
        .expect("the moves land once the sign-in lets the account go")
        .expect("the switch's task ends");
    let calls = lock(&fixture.legs.calls).clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, to);
    assert_eq!(*lock(&fixture.legs.is_target_in_flight), [true]);
    let events = fixture.appended(session);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["landedProviderAccountId"], to.as_str());
    assert_eq!(events[0].1["previousLandedProviderAccountId"], old.as_str());
}
