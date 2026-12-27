//! The undo's release: a send during the undo waits on every route and follows the edited message,
//! the edit reserved as the opening of the run that reads its opening later whatever the order
//! says meanwhile, a run that ends first never records it admitted, back-to-back undos open the run
//! once with the newer edit first, a resume pressed during the undo runs once at the release, a
//! start or continue already under way waits out the undo, a hold dropped unreleased still lets
//! the session go, and a retry under its key keeps its own. An edited message kept when the daemon
//! stopped mid-undo is in `retry`.

use std::sync::Arc;

use rstest::rstest;
use rusqlite::params;
use serde_json::Value;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::{AgentQueueItemReorderRequest, MessageText, QueueItemId};
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_contracts::session::restore::{
    SessionRestoreFileOutcome, SessionRestoreRequest, SessionRestoreResend, SessionRestoreScope,
    SessionRestoreStops, SessionRestoreTarget, SnapshotId,
};
use sidekicks_contracts::wire::id::{ClientUuid, mint_uuid_v7};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::list::UniqueList;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_provider::driver::ports::MessageGivenBackListener;
use sidekicks_provider::driver::test_registry::bind_run_to_first_provider;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_session::checkpoints::resends::stage_resend_statement;
use sidekicks_session::checkpoints::restore_cuts::{
    FilesPutBack, record_cursor_statement, record_cut_statement, record_files_statement,
};
use sidekicks_session::checkpoints::store::restores::RestoreIdentity;
use sidekicks_session::checkpoints::store::{Checkpoint, CheckpointBoundary};
use sidekicks_session::queue_store::{QueueItemReader, QueueItemRecord};
use sidekicks_session::run::engine::undo::RollbackCompanions;
use tokio::time::{sleep, timeout};

use super::super::{DriverCalls, HELD_WATCH, WAIT, client_key, fixture, recording_driver};
use super::{Fixture, applied_in_place, applied_on_fork, device, scene};
use crate::error::QueueError;
use crate::service::undo::reach::ReachRead;
use crate::service::undo::{ProviderCut, UndoHold};

/// What was under way when the undo held the session.
#[derive(Clone, Copy, Debug)]
enum UnderWay {
    /// A send's start of the run it queued.
    Start,
    /// A send's continue of the run resting interrupted.
    Continue,
}

/// The lead run a send made during an undo goes to.
#[derive(Clone, Copy, Debug)]
enum HeldRoute {
    /// The run is live: the send is handed into it.
    Live,
    /// The run rests interrupted: the send continues it.
    Interrupted,
    /// No run is live or interrupted: the send queues a run of its own.
    NoRun,
    /// The run is live and the edit is refused, the session being purged since the cut.
    RefusedResend,
}

// A send during an undo is taken and waits on every route: nothing reaches the driver and no start
// or continue begins while the session is held. At the release the edit is sent after the cut and
// placed ahead of the held send, and the driver opens with the edit, then the held send: steered
// into a live run, opening an interrupted run's continue or the queued run's start. A refused edit
// still lets the hold go and hands the held send, and answers the refusal. Killed by the hold
// left unread in the interrupted run's continue or in a run's start (one under way while held),
// by the hold let go at the cut, by the edit placed after the held send, by the session's lock
// held across the undo (the send never answers), and by the release skipped on a refused edit.
#[rstest]
#[case::live(HeldRoute::Live)]
#[case::interrupted(HeldRoute::Interrupted)]
#[case::no_run(HeldRoute::NoRun)]
#[case::refused_resend(HeldRoute::RefusedResend)]
#[tokio::test]
async fn a_send_during_an_undo_waits_and_follows_the_edit(#[case] route: HeldRoute) {
    let scene = scene(applied_in_place()).await;
    let fixture = &scene.fixture;
    match route {
        HeldRoute::Interrupted => fixture.rest_interrupted(scene.run_id).await,
        HeldRoute::NoRun => fixture.set_run_state(scene.run_id, "completed"),
        HeldRoute::Live | HeldRoute::RefusedResend => {}
    }
    let key = client_key();
    let hold = fixture
        .queue
        .hold_for_undo(fixture.session_id, key.clone())
        .await;
    let held_send = timeout(WAIT, fixture.send())
        .await
        .expect("a send during the undo answers")
        .expect("a send during the undo is taken");
    let held_run_id = fixture
        .stored_item(held_send)
        .target_run_id
        .expect("the held send waits for a run");
    let is_starting_while_held = fixture.queue.admission.is_starting(held_run_id);
    let reach = scene.reach().await;
    let edit = resend_of(
        fixture,
        &key,
        scene.run_id,
        Some((&hold, &reach)),
        "Look closer",
    )
    .await;
    if matches!(route, HeldRoute::RefusedResend) {
        fixture
            .database
            .reader()
            .execute(
                "UPDATE sessions SET state = ?2 WHERE id = ?1",
                params![
                    fixture.session_id.text().as_str(),
                    <&'static str>::from(SessionState::PurgeRequested)
                ],
            )
            .expect("the test moves the session");
    }
    sleep(HELD_WATCH).await;
    fixture.queue.delivery.settle(fixture.session_id).await;
    let starts_while_held = scene.calls.starts();
    let steers_while_held = scene.calls.steers();

    let released = fixture
        .queue
        .release_undo_hold(hold, Some(edit.clone()), device())
        .await;
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the release's work settles");
    fixture.queue.delivery.settle(fixture.session_id).await;

    assert!(starts_while_held.is_empty(), "{starts_while_held:?}");
    assert!(steers_while_held.is_empty(), "{steers_while_held:?}");
    assert!(!is_starting_while_held, "no start begins while held");
    assert!(!fixture.queue.delivery.is_lead_held(fixture.session_id));
    if matches!(route, HeldRoute::RefusedResend) {
        assert!(
            matches!(
                released,
                Err(QueueError::Refused(DomainError {
                    code: RefusalCode::SessionChangeRefused,
                    ..
                }))
            ),
            "{released:?}"
        );
        assert_eq!(fixture.sent_after_cut(), Vec::<QueueItemId>::new());
        assert_eq!(scene.calls.steers(), [(held_send, false)]);
        assert!(
            scene.calls.starts().is_empty(),
            "{:?}",
            scene.calls.starts()
        );
        return;
    }
    released.expect("the release sends the edit");
    let resent = fixture.resent(&key);
    assert_eq!(fixture.sent_after_cut().first(), Some(&resent.id));
    assert!(
        fixture.stored_item(resent.id).position < fixture.stored_item(held_send).position,
        "the edit is placed ahead of the held send"
    );
    if matches!(route, HeldRoute::Live) {
        let steers_after_release = scene.calls.steers();
        let items_after_release = fixture.count_items();
        let again = fixture
            .queue
            .hold_for_undo(fixture.session_id, key.clone())
            .await;
        fixture
            .queue
            .release_undo_hold(again, Some(edit), device())
            .await
            .expect("a repeated release answers the first edit");
        fixture.queue.delivery.settle(fixture.session_id).await;
        assert_eq!(
            steers_after_release,
            [(resent.id, false), (held_send, false)]
        );
        assert_eq!(fixture.count_items(), items_after_release);
        assert_eq!(scene.calls.steers(), steers_after_release);
    } else {
        // The interrupted run's continue and the queued run's start open with the edit.
        assert_eq!(resent.target_run_id, Some(held_run_id));
        assert_eq!(
            scene.calls.starts().first(),
            Some(&(held_run_id, resent.id))
        );
    }
}

// Two messages the provider was handed and gave back unsent when the undo restarted it on a fork
// wait under the undo's hold and reach the restarted process once each, in send order, only at the
// hold's release. Killed by a give-back that hands them again before the release, and by a second
// hand of either.
#[tokio::test]
async fn the_untaken_prompts_are_handed_to_the_fork_once_at_the_holds_release() {
    let fork_binding_id = mint_runtime_binding_id();
    let scene = scene(applied_on_fork(&fork_binding_id, "fork-conversation")).await;
    let fixture = &scene.fixture;
    let first = fixture.send().await.expect("the first message is taken");
    let second = fixture.send().await.expect("the second message is taken");
    fixture.queue.delivery.settle(fixture.session_id).await;
    let handed_before = scene.calls.steers();
    let hold = fixture
        .queue
        .hold_for_undo(fixture.session_id, client_key())
        .await;
    let reach = scene.reach().await;
    fixture
        .queue
        .cut_conversation(
            &hold,
            &reach,
            RollbackCompanions::default(),
            ProviderCut::ToMake,
            None,
        )
        .await
        .expect("the cut applies on the fork");
    // As the driver gives them back once the old process is stopped.
    for message_id in [first, second] {
        fixture
            .queue
            .delivery
            .message_given_back(fixture.session_id, &message_id.to_string());
    }
    sleep(HELD_WATCH).await;
    fixture.queue.delivery.settle(fixture.session_id).await;
    let handed_while_held = scene.calls.steers();

    fixture
        .queue
        .release_undo_hold(hold, None, device())
        .await
        .expect("the release lets the session go");
    fixture.queue.delivery.settle(fixture.session_id).await;

    assert_eq!(handed_before, [(first, false), (second, false)]);
    assert_eq!(handed_while_held, handed_before);
    assert_eq!(
        scene.calls.steers(),
        [
            (first, false),
            (second, false),
            (first, false),
            (second, false)
        ]
    );
}

// A paused run stopped after the release reserved its edit, before its resume read it, never
// records the edit admitted into it: the edit moves with the held send to the next run, which
// opens with it. Killed by the run's end settling the reservation as a started opening (the edit
// admitted into the stopped run, the next run opening with the held send).
#[tokio::test]
async fn a_run_ended_before_it_reads_its_reserved_edit_never_admits_it() {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let run_id = fixture.insert_run("paused").await;
    bind_run_to_first_provider(&fixture.database, run_id);
    let key = client_key();
    let hold = fixture
        .queue
        .hold_for_undo(fixture.session_id, key.clone())
        .await;
    let held_send = timeout(WAIT, fixture.send())
        .await
        .expect("a send during the undo answers")
        .expect("a send during the undo is taken");
    let edit = resend_of(&fixture, &key, run_id, None, "Look closer").await;
    let resume = fixture.queue.resume_pause.arm();
    let ending = async {
        resume.reached.await.expect("the release's resume is held");
        fixture.set_run_state(run_id, "stopped");
        fixture
            .queue
            .lifecycle
            .settle_ended_run(fixture.session_id, run_id);
        fixture
            .queue
            .lifecycle
            .reconcile(fixture.session_id)
            .await
            .expect("the drain answers")
            .expect("the session reads again");
        resume.release.send(()).expect("the resume waits");
    };

    let (released, ()) = timeout(WAIT, async {
        tokio::join!(
            fixture.queue.release_undo_hold(hold, Some(edit), device()),
            ending
        )
    })
    .await
    .expect("the release answers");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the next run's start settles");

    released.expect("the release sends the edit");
    let resent = fixture.resent(&key);
    let next_run_id = resent.target_run_id.expect("the edit waits for a run");
    assert_ne!(next_run_id, run_id);
    assert_eq!(
        fixture.stored_item(held_send).target_run_id,
        Some(next_run_id)
    );
    assert_eq!(calls.starts(), [(next_run_id, resent.id)]);
    assert!(calls.resumes().is_empty(), "{:?}", calls.resumes());
}

// Two undos back to back on a paused run: the first release's resume, held until the second undo
// cut the conversation and reserved its own edit, is refused as stale and leaves that reservation;
// one resume then carries the second edit first, the held send and the first edit after it, each
// once, whatever the order says. Killed by the refused resume dropping the run's reservation
// whatever it names, and by a second reservation that does not replace the first.
#[tokio::test]
async fn back_to_back_undos_resume_a_paused_run_once_with_the_newer_edit_first() {
    let scene = scene(applied_in_place()).await;
    let fixture = &scene.fixture;
    let run_id = scene.run_id;
    fixture.set_run_state(run_id, "paused");
    let first_key = client_key();
    let first_hold = fixture
        .queue
        .hold_for_undo(fixture.session_id, first_key.clone())
        .await;
    let held_send = timeout(WAIT, fixture.send())
        .await
        .expect("a send during the undo answers")
        .expect("a send during the undo is taken");
    let edit = resend_of(fixture, &first_key, run_id, None, "Look closer").await;
    let first_resume = fixture.queue.resume_pause.arm();
    let second_resume = fixture.queue.resume_pause.arm();

    let queue = Arc::clone(&fixture.queue);
    let first_release = tokio::spawn(async move {
        queue
            .release_undo_hold(first_hold, Some(edit), device())
            .await
    });
    timeout(WAIT, first_resume.reached)
        .await
        .expect("the first release reaches its resume")
        .expect("the first release's resume is held");
    let second_key = client_key();
    let second_hold = fixture
        .queue
        .hold_for_undo(fixture.session_id, second_key.clone())
        .await;
    let reach = scene.reach().await;
    let edit = resend_of(
        fixture,
        &second_key,
        run_id,
        Some((&second_hold, &reach)),
        "Look once more",
    )
    .await;
    let queue = Arc::clone(&fixture.queue);
    let second_release = tokio::spawn(async move {
        queue
            .release_undo_hold(second_hold, Some(edit), device())
            .await
    });
    timeout(WAIT, second_resume.reached)
        .await
        .expect("the second release reaches its resume")
        .expect("the second release's resume is held");
    first_resume
        .release
        .send(())
        .expect("the first resume waits");
    let first_released = timeout(WAIT, first_release)
        .await
        .expect("the first release answers")
        .expect("the first release's task ends");
    let first_edit = fixture.resent(&first_key).id;
    let second_edit = fixture.resent(&second_key).id;
    fixture
        .reorder_lead(vec![held_send, first_edit, second_edit])
        .await;
    second_resume
        .release
        .send(())
        .expect("the second resume waits");
    let second_released = timeout(WAIT, second_release)
        .await
        .expect("the second release answers")
        .expect("the second release's task ends");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the resume settles");

    first_released.expect("the first release sends its edit");
    second_released.expect("the second release sends its edit");
    assert_eq!(
        scene.calls.resumes(),
        [(run_id, vec![second_edit, held_send, first_edit])]
    );
}

// An undo retried under the key of one that was canceled holds the session apart from it: the
// canceled hold's release, which runs on the queue's task once the retry holds, leaves the retry's
// hold in place, and the send made meanwhile is handed only at the retry's release. Killed by
// holds kept by the undo's key, where that late release ends the retry's hold.
#[tokio::test]
async fn a_retry_under_a_canceled_undos_key_keeps_its_own_hold() {
    let scene = scene(applied_in_place()).await;
    let fixture = &scene.fixture;
    let key = client_key();
    let canceled = fixture
        .queue
        .hold_for_undo(fixture.session_id, key.clone())
        .await;
    let held_send = timeout(WAIT, fixture.send())
        .await
        .expect("a send during the undo answers")
        .expect("a send during the undo is taken");

    drop(canceled);
    let retry = fixture
        .queue
        .hold_for_undo(fixture.session_id, key.clone())
        .await;
    let releases = &fixture.queue.releases;
    releases.close();
    timeout(WAIT, releases.wait())
        .await
        .expect("the canceled hold's release settles");
    releases.reopen();
    let is_held_after_late_release = fixture.queue.delivery.is_lead_held(fixture.session_id);
    fixture
        .queue
        .release_undo_hold(retry, None, device())
        .await
        .expect("the retry lets the session go");
    fixture.queue.delivery.settle(fixture.session_id).await;

    assert!(is_held_after_late_release);
    assert!(!fixture.queue.delivery.is_lead_held(fixture.session_id));
    let steers = scene.calls.steers();
    assert!(
        steers.iter().any(|(item_id, _)| *item_id == held_send),
        "{steers:?}"
    );
}

// A start or continue a send began before the undo held the session, held just before its read
// of the run's opening, waits out the undo: nothing opens while the session is held, and at the
// release the run opens with the edit and the earlier send is handed after it. Killed by an
// opening read that reads no undo hold (the run opens with the earlier send while held), and by a
// release that keeps the session's holders, so their signal never closes and the waiting read
// never wakes (the run never opens). An opening read that returns
// instead of waiting is not caught here, since the release's own start or continue then opens the
// run, and is judged by reading.
#[rstest]
#[case::start(UnderWay::Start)]
#[case::continue_run(UnderWay::Continue)]
#[tokio::test]
async fn an_opening_read_under_way_waits_out_the_undo(#[case] under_way: UnderWay) {
    let calls = Arc::new(DriverCalls::default());
    let fixture = fixture(recording_driver(&calls)).await;
    let resting_run_id = match under_way {
        UnderWay::Continue => {
            let run_id = fixture.insert_run("running").await;
            fixture.rest_interrupted(run_id).await;
            Some(run_id)
        }
        UnderWay::Start => None,
    };
    let head_read = fixture.queue.admission.head_read_pause.arm();
    let earlier_send = timeout(WAIT, fixture.send())
        .await
        .expect("the send answers")
        .expect("the send is taken");
    let run_id = resting_run_id.unwrap_or_else(|| {
        fixture
            .stored_item(earlier_send)
            .target_run_id
            .expect("the send queued a run")
    });
    timeout(WAIT, head_read.reached)
        .await
        .expect("the opening read is reached")
        .expect("the opening read is held");
    let key = client_key();
    let hold = fixture
        .queue
        .hold_for_undo(fixture.session_id, key.clone())
        .await;
    head_read.release.send(()).expect("the opening read waits");
    sleep(HELD_WATCH).await;
    let starts_while_held = calls.starts();
    let edit = resend_of(&fixture, &key, run_id, None, "Look closer").await;

    fixture
        .queue
        .release_undo_hold(hold, Some(edit), device())
        .await
        .expect("the release sends the edit");
    timeout(WAIT, fixture.queue.stop())
        .await
        .expect("the run opens once the undo lets go");

    assert!(starts_while_held.is_empty(), "{starts_while_held:?}");
    let resent = fixture.resent(&key);
    assert_eq!(calls.starts(), [(run_id, resent.id)]);
    assert_eq!(calls.steers(), [(earlier_send, false)]);
}
/// The unmodified checkout used by the queue fixtures. Freeze it with the cut
/// so release sees the same authorization as a restore with no paths to change.
pub(super) fn accepted_edit(identity: &RestoreIdentity, point: &Checkpoint) -> RollbackCompanions {
    let plan = serde_json::from_value(serde_json::json!({
        "point": point, "included": [], "compared": [],
        "batch": {"paths": [], "head": null, "incomplete": false},
        "plan": {
            "session_id": point.session_id, "sources": [], "origins": {}, "versions": [],
            "incomplete_anchor": false, "anchor_paths": [], "after_images": {}, "shadows": {},
            "volumes": [], "is_git": false, "bring_back": false, "head_moves": [],
            "unmerged": [], "branch_moved": [], "also_changed_by": [],
            "commands_ran_after_point": false, "ignored_folders": [], "uncovered": []
        }
    }))
    .expect("an empty file selection");
    let mut companions = RollbackCompanions::default();
    companions.write.statements.extend([
        identity.record(None),
        identity
            .freeze_files(point, &plan)
            .expect("the plan serializes"),
    ]);
    companions
}

/// The verified result that permits admission of the edit.
pub(super) fn verified_files() -> FilesPutBack {
    FilesPutBack::Restored(SessionRestoreFileOutcome {
        restored_file_count: SafeInt::ZERO,
        restored_line_count: SafeInt::ZERO,
        skipped: Vec::new(),
    })
}

/// Record the edit under its original key. Release-only cases start at an applied cut.
async fn resend_of(
    fixture: &Fixture,
    key: &ClientUuid,
    run_id: RunId,
    cut: Option<(&UndoHold, &ReachRead)>,
    text: &str,
) -> SessionRestoreResend {
    let edit = SessionRestoreResend {
        content: MessageText::new(text.to_owned()).expect("a test message"),
        attachments: None,
        skills: None,
        file_mentions: Vec::new(),
        output_speed_for_turn: None,
    };
    let session_id = fixture.session_id;
    let point = cut
        .map(|(_, reach)| reach.reach.checkpoint.clone())
        .unwrap_or_else(|| Checkpoint {
            boundary: CheckpointBoundary::BeforeMessage,
            checkpoint_id: SnapshotId::new(mint_uuid_v7().to_string()).expect("a snapshot id"),
            session_id,
            message_sequence: SafeInt::new(1).expect("a message sequence"),
            run_id,
            turn_number: SafeInt::new(1).expect("the first turn"),
            turn: super::epoch_position(0, 1),
        });
    let identity = RestoreIdentity::new(
        &SessionRestoreRequest {
            session_id,
            client_idempotency_key: key.clone(),
            target: SessionRestoreTarget::Snapshot {
                snapshot_id: point.checkpoint_id.clone(),
            },
            scope: SessionRestoreScope::ConversationAndFiles,
            stops: SessionRestoreStops::default(),
            include_also_changed: Vec::new(),
            compared_files: Vec::new(),
            restart_agreed: None,
            resend: Some(edit.clone()),
        },
        &device(),
        None,
    );
    let queue = &fixture.queue;
    queue
        .writer
        .write(vec![stage_resend_statement(&identity, &edit)])
        .await
        .expect("the edit is kept");
    let mut accepted = accepted_edit(&identity, &point);
    if let Some((hold, reach)) = cut {
        queue
            .cut_conversation(hold, reach, accepted, ProviderCut::ToMake, Some(&edit))
            .await
            .expect("the cut applies");
    } else {
        accepted.write.statements.extend([
            record_cut_statement(session_id, key, &point, &[], Some(&edit)),
            record_cursor_statement(session_id, key, &Ok(())),
        ]);
        queue
            .writer
            .write(accepted.write.statements)
            .await
            .expect("the cut is recorded");
    }
    queue
        .writer
        .write(vec![record_files_statement(
            session_id,
            key,
            &verified_files(),
        )])
        .await
        .expect("the files are verified");
    edit
}

impl Fixture {
    /// The edited message the undo `key` sent.
    fn resent(&self, key: &ClientUuid) -> QueueItemRecord {
        QueueItemReader::new(&self.database.reader())
            .get_by_idempotency_key(&self.session_id, key)
            .expect("the test reads the edit")
            .expect("the edit is stored")
    }

    /// The items of the messages sent after the session's last conversation cut, in log order.
    fn sent_after_cut(&self) -> Vec<QueueItemId> {
        let reader = self.database.reader();
        let mut statement = reader
            .prepare(
                "SELECT type, payload FROM session_events WHERE session_id = ?1 ORDER BY sequence",
            )
            .expect("the test reads the log");
        let events: Vec<(String, String)> = statement
            .query_map([self.session_id.text().as_str()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("the test reads the log")
            .collect::<Result<_, _>>()
            .expect("each event reads as text");
        let cut_at = events
            .iter()
            .rposition(|(event_type, _)| event_type == "agent.run.rolledBack")
            .expect("the cut is recorded");
        events[cut_at + 1..]
            .iter()
            .filter(|(event_type, _)| event_type == "user.message.sent")
            .map(|(_, payload)| {
                let payload: Value = serde_json::from_str(payload).expect("a stored payload");
                serde_json::from_value(payload["queueItemId"].clone()).expect("a sent item's id")
            })
            .collect()
    }

    /// Puts the lead's waiting messages in `order` as a person does.
    async fn reorder_lead(&self, order: Vec<QueueItemId>) {
        self.queue
            .reorder(AgentQueueItemReorderRequest {
                session_id: self.session_id,
                child_handle: None,
                queue_item_ids: UniqueList::new(order).expect("the order names each once"),
            })
            .await
            .expect("the queue takes the order");
    }

    /// Makes `run_id` the session's lead run resting interrupted, as the lifecycle leaves one a
    /// person interrupted.
    async fn rest_interrupted(&self, run_id: RunId) {
        self.set_run_state(run_id, "interrupted");
        self.insert_interrupted_end(run_id, None);
        self.settle_end(run_id).await;
    }
}
