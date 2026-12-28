//! Two switches by the person while the driver holds the first's moves for a turn to end: the
//! second joins the held moves, a switch back among them, and the transcript records each
//! session's landing once.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::contract::account::{SessionToMove, SwitchMovesAccepted};
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::oneshot;

use super::{SwitchTarget, actor, fixture_switching_through};

// The first switch's moves, held until a second switch joins them: where they land, and the
// sessions the second names too.
type HeldLanding = oneshot::Sender<(ProviderAccountId, HashSet<SessionId>)>;

// Switch legs that hold a switch as a driver holds one until a turn ends, telling the daemon at
// once that its moves wait; a second switch joins it, and both land on the second's account, each
// session the second names too answered to the first as replaced.
#[derive(Default)]
pub(super) struct HoldingSwitchLegs {
    held: Mutex<Option<HeldLanding>>,
}

impl HoldingSwitchLegs {
    pub(super) async fn join(
        &self,
        sessions: &[SessionToMove],
        to: ProviderAccountId,
        accepted: SwitchMovesAccepted,
    ) -> (ProviderAccountId, HashSet<SessionId>) {
        accepted
            .send(())
            .expect("the daemon waits for the moves to be held");
        let named: HashSet<SessionId> = sessions
            .iter()
            .map(|session| session.target.session_id)
            .collect();
        let held = lock(&self.held).take();
        if let Some(first) = held {
            first
                .send((to.clone(), named))
                .expect("the first switch waits");
            (to, HashSet::new())
        } else {
            let (landing, landed) = oneshot::channel();
            *lock(&self.held) = Some(landing);
            landed.await.expect("a second switch joins the held one")
        }
    }
}

// A second switch asked while the driver holds the first's moves begins at once and joins them:
// each session lands once, on the newest account, with one `changed` naming it and nothing for
// the switch it replaced. Killed by the provider's lock held through the hold (the second switch
// never begins, so neither lands), by a replaced move recorded as `changeFailed`, and by one
// recorded as a second `changed`.
#[tokio::test]
async fn two_switches_during_held_moves_record_each_landing_once_on_the_newest_account() {
    let fixture = fixture_switching_through(Some(HoldingSwitchLegs::default())).await;
    let old = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let first = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let newest = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let mut sessions = Vec::new();
    for _ in 0..2 {
        sessions.push(
            fixture
                .session(
                    STAND_IN_PROVIDERS[0].id,
                    &old,
                    None,
                    PermissionLevel::Ask,
                    true,
                )
                .await,
        );
    }

    let replaced = fixture
        .switch
        .make_current(SwitchTarget::Manual(first), actor())
        .await
        .expect("the first switch is made");
    let newer = tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .switch
            .make_current(SwitchTarget::Manual(newest.clone()), actor()),
    )
    .await
    .expect("the second switch begins while the first's moves are held")
    .expect("the second switch is made");
    for settled in [replaced.settled, newer.settled] {
        tokio::time::timeout(Duration::from_secs(10), settled)
            .await
            .expect("every move lands")
            .expect("the switch's task ends");
    }

    for session in sessions {
        let events = fixture.appended(session);
        let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds, ["agent.providerBinding.changed"], "{events:?}");
        assert_eq!(events[0].1["landedProviderAccountId"], newest.as_str());
    }
}

// A switch back onto the account the sessions still run on, asked while the driver holds their
// move away from it, names them and lands them back: each records one `changed` onto the account
// it never left, and the previous payer is the account the session still runs on. Killed
// by the switch back reading each session by its binding alone, which skips them, so the held move
// never joins and lands nowhere, and by the held move's account named as the one left (a refused
// login then sends the session to the account switched away from).
#[tokio::test]
async fn a_switch_back_during_held_moves_lands_each_session_on_the_account_it_ran_on() {
    let fixture = fixture_switching_through(Some(HoldingSwitchLegs::default())).await;
    let ran_on = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let other = fixture
        .register(ProviderAccountHealthState::Authenticated)
        .await;
    let session = fixture
        .session(
            STAND_IN_PROVIDERS[0].id,
            &ran_on,
            None,
            PermissionLevel::Ask,
            true,
        )
        .await;

    let away = fixture
        .switch
        .make_current(SwitchTarget::Manual(other.clone()), actor())
        .await
        .expect("the switch away is made");
    let back = fixture
        .switch
        .make_current(SwitchTarget::Manual(ran_on.clone()), actor())
        .await
        .expect("the switch back is made");
    assert_eq!(back.moving_sessions, [session]);
    for settled in [away.settled, back.settled] {
        tokio::time::timeout(Duration::from_secs(10), settled)
            .await
            .expect("every move lands")
            .expect("the switch's task ends");
    }

    let events = fixture.appended(session);
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(kinds, ["agent.providerBinding.changed"], "{events:?}");
    assert_eq!(events[0].1["landedProviderAccountId"], ran_on.as_str());
    assert_eq!(
        events[0].1["previousLandedProviderAccountId"],
        ran_on.as_str()
    );
    let targets: Vec<_> = lock(&fixture.legs.calls)
        .iter()
        .map(|(target, _)| target.clone())
        .collect();
    assert_eq!(targets, [other, ran_on]);
}
