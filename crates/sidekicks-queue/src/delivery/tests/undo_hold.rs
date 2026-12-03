//! The undo's hold: every way a message reaches the provider sends nothing of a held session until
//! the release, a hand queued before the hold sends nothing, a hand inside its driver call is
//! waited out, and each undo holds under a hold of its own.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::time::timeout;

use super::hands::driver_holding_first_steer;
use super::{
    Fixture, HANDS_AT_ONCE, WAIT, count_steers, driver_handing, fixture, hand, insert_item, settle,
};
use crate::delivery::UndoHoldId;

// The undo's hold waits out a hand of the session already inside its driver call and answers once
// that call returns. Killed by a hold that does not wait for the hand in flight.
#[tokio::test]
async fn an_undos_hold_waits_out_a_hand_inside_its_driver_call() {
    let (driver, mut steered, release_steer) = driver_holding_first_steer(HANDS_AT_ONCE);
    let fixture = fixture(driver).await;
    insert_item(&fixture).await;
    hand(&fixture).await;
    timeout(WAIT, steered.recv())
        .await
        .expect("the hand steers");

    let hold = fixture.session_lock.hold_session(fixture.session_id).await;
    let mut holding = pin!(
        fixture
            .delivery
            .hold_for_undo(&hold, fixture.delivery.mint_undo_hold_id())
    );
    let early = timeout(Duration::from_millis(100), &mut holding).await;
    release_steer
        .send(())
        .expect("the steer waits to be released");
    let settled = timeout(WAIT, holding).await;

    assert!(
        early.is_err(),
        "the hold waits while the steer is in flight"
    );
    assert!(settled.is_ok(), "the hold answers once the steer returns");
}

// Two undos hold one session each under its own hold: the first's release keeps the session held,
// so a hand sends nothing, the second's lets it go, and a release again of the same hold changes
// nothing. Killed by one hold per session, which the first release would end.
#[tokio::test]
async fn a_session_two_undos_hold_stays_held_until_both_let_go() {
    let mut driver = driver_handing(HANDS_AT_ONCE);
    let steers: Arc<AtomicUsize> = count_steers(&mut driver);
    let fixture = fixture(driver).await;
    insert_item(&fixture).await;
    let first = hold_for_undo(&fixture).await;
    let second = hold_for_undo(&fixture).await;

    let first_released = fixture
        .delivery
        .release_undo_hold(fixture.session_id, first)
        .is_some();
    hand(&fixture).await;
    settle(&fixture).await;
    let steers_while_held = steers.load(Ordering::SeqCst);
    let second_released = fixture
        .delivery
        .release_undo_hold(fixture.session_id, second)
        .is_some();
    let released_again = fixture
        .delivery
        .release_undo_hold(fixture.session_id, second)
        .is_some();

    assert!(!first_released);
    assert_eq!(steers_while_held, 0);
    assert!(second_released);
    assert!(!released_again);
    assert!(!fixture.delivery.is_held_for_undo(fixture.session_id));
}

/// Holds the fixture's session under a fresh undo hold and answers it, failing the test if the
/// hold waits.
async fn hold_for_undo(fixture: &Fixture) -> UndoHoldId {
    let hold_id = fixture.delivery.mint_undo_hold_id();
    let hold = fixture.session_lock.hold_session(fixture.session_id).await;
    timeout(WAIT, fixture.delivery.hold_for_undo(&hold, hold_id))
        .await
        .expect("no hand is inside its driver call");
    hold_id
}
