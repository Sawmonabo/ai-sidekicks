//! Messages kept past their hand: by the provider process they went to, only while that very
//! process is the session's, and by a resume whose outcome is unknown, never read again until it
//! is settled, its provider's record read only once no live process holds it.

use super::{HANDS_AT_ONCE, continued_ids, driver_handing, fixture, insert_item, set_run_state};
use sidekicks_contracts::run::state::RunState;
use sidekicks_provider::port::run_pause::ContinuedMessages;
use sidekicks_provider::process_identity::TEST_PROVIDER_PROCESS;

// A message a resume read and kept, its outcome unknown, is read by no later continue, and a
// later resume's release and the run's end both leave it kept, until its settle gives it back.
// Killed by reading a kept message again, or by forgetting it at the run's end.
#[tokio::test]
async fn a_message_a_resume_keeps_is_never_read_again_until_settled() {
    let fixture = fixture(driver_handing(HANDS_AT_ONCE)).await;
    let item = insert_item(&fixture).await;
    set_run_state(&fixture, RunState::Paused);

    let first_read = continued_ids(&fixture).await;
    {
        let hold = fixture.session_lock.hold_session(fixture.session_id).await;
        ContinuedMessages::keep(&fixture.delivery, &hold, fixture.run_id);
    }
    let second_read = continued_ids(&fixture).await;
    {
        let hold = fixture.session_lock.hold_session(fixture.session_id).await;
        ContinuedMessages::release(&fixture.delivery, &hold, fixture.run_id)
            .await
            .expect("the release answers");
    }
    let read_after_a_release = continued_ids(&fixture).await;
    set_run_state(&fixture, RunState::Stopped);
    fixture.delivery.end_run(fixture.session_id, fixture.run_id);
    let is_kept_through_the_end = fixture.delivery.is_handed(&item.id);
    {
        let hold = fixture.session_lock.hold_session(fixture.session_id).await;
        ContinuedMessages::settle_kept(&fixture.delivery, &hold, fixture.run_id, &[item.id], &[])
            .await
            .expect("the kept message is settled");
    }
    let read_after_the_settle = continued_ids(&fixture).await;

    assert_eq!(first_read, vec![item.id]);
    assert_eq!(second_read, []);
    assert_eq!(read_after_a_release, []);
    assert!(is_kept_through_the_end);
    assert_eq!(read_after_the_settle, vec![item.id]);
}

// Only a message a continue kept while no provider process held the session goes into a held
// lead's continue as its run's words, since one an unanswered resume kept while a process ran may
// be taken already; a failed continue's restore forgets only those, leaving the other kept for its
// record. Killed by the words taking every kept hand, or by the restore forgetting the other too.
#[tokio::test]
async fn only_a_message_kept_with_no_process_is_carried_as_words() {
    let fixture = fixture(driver_handing(HANDS_AT_ONCE)).await;
    set_run_state(&fixture, RunState::Paused);
    let keep_read = async || {
        let read = continued_ids(&fixture).await;
        let hold = fixture.session_lock.hold_session(fixture.session_id).await;
        ContinuedMessages::keep(&fixture.delivery, &hold, fixture.run_id);
        read
    };
    let unheld = insert_item(&fixture).await;
    fixture.process.set(None);
    let unheld_read = keep_read().await;
    let held = insert_item(&fixture).await;
    fixture.process.set(Some(TEST_PROVIDER_PROCESS));
    let held_read = keep_read().await;

    let kept = fixture
        .delivery
        .kept_input(fixture.session_id, fixture.run_id)
        .await
        .expect("the kept words read");
    fixture.delivery.forget_kept_words(fixture.run_id);

    assert_eq!((unheld_read, held_read), (vec![unheld.id], vec![held.id]));
    assert_eq!(
        kept.reservations.get(&fixture.run_id).map(Vec::as_slice),
        Some([unheld.id].as_slice())
    );
    assert_eq!(kept.lead_words.as_deref(), Some("Look again"));
    assert!(!fixture.delivery.is_handed(&unheld.id));
    assert!(fixture.delivery.is_handed(&held.id));
}
