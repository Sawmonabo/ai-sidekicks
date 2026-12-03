//! The checkpoint row a turn's start or a steer's landing writes in its own write, before the
//! person's message that opened the turn or steered it, or before a start no new message opened.

use std::sync::Arc;

use sidekicks_contracts::event::envelope::{SourceEpoch, SourcePosition};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::event_cursor::encode_event_cursor;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SessionRestoreTarget;
use sidekicks_contracts::transcript::turn_attribution::EpochPosition;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::run::turn_end::{ProviderTurnEnd, TurnOutcome};
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::events::log_service::test_fixture::open_log;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::version::SESSION_EVENT_VERSION;

use crate::checkpoints::schema::schema_parts;
use crate::checkpoints::store::kept::{list_checkpoints, read_checkpoint};
use crate::run::engine::RunEngine;
use crate::run::engine::test_fixture::{end_run_aside, insert_run, test_engine};
use crate::run::engine::tests::{minted_item, send, stored_events, turn};
use crate::run::engine::turns::steers::SteerRecord;
// Starts a turn of `run_id` opened by `opening`; answers its number, `None` once the run ended.
async fn start(engine: &RunEngine, run_id: RunId, opening: Option<QueueItemId>) -> Option<u64> {
    engine
        .start_turn(run_id, None, None, None, opening)
        .await
        .expect("the turn's start is written")
        .map(|started| started.turn_number.get())
}

// Writes the completed end of turn `turn_number` of `run_id`, asserting it is no duplicate.
async fn end(engine: &Arc<RunEngine>, run_id: RunId, turn_number: u64) {
    let is_written = engine
        .record_turn_end(
            run_id,
            ProviderTurnEnd {
                turn_number: SafeInt::new(turn_number).expect("a small turn"),
                outcome: TurnOutcome::Completed,
            },
        )
        .await
        .expect("the turn's end is written")
        .log_resend_failure(run_id);
    assert!(is_written, "turn {turn_number}'s end is no duplicate");
}

fn epoch_position(epoch: u64, position: u64) -> EpochPosition {
    EpochPosition {
        epoch: SourceEpoch(SafeInt::new(epoch).expect("a small epoch")),
        position: SourcePosition(SafeInt::new(position).expect("a small turn")),
    }
}

// Lists the session's checkpoints, asserting each reads back by its snapshot and by its message,
// and answers each one's message sequence, turn number and turn.
fn check_listed_checkpoints(
    database: &TestDatabase,
    session_id: SessionId,
    run_id: RunId,
) -> Vec<(SafeInt<0>, u64, EpochPosition)> {
    let reader = database.reader();
    let stored = list_checkpoints(&reader, |_| None, session_id).expect("the checkpoints read");
    for row in &stored {
        let checkpoint = &row.checkpoint;
        assert_eq!(checkpoint.run_id, run_id);
        let anchor_cursor = encode_event_cursor(i64::from(checkpoint.message_sequence))
            .expect("a stored sequence is a cursor");
        for target in [
            SessionRestoreTarget::Snapshot {
                snapshot_id: checkpoint.checkpoint_id.clone(),
            },
            SessionRestoreTarget::Message { anchor_cursor },
        ] {
            assert_eq!(
                read_checkpoint(&reader, |_| None, session_id, &target)
                    .expect("the checkpoint reads"),
                Some(row.clone()),
                "{target:?}"
            );
        }
    }
    stored
        .iter()
        .map(|row| {
            (
                row.checkpoint.message_sequence,
                row.checkpoint.turn_number.get(),
                row.checkpoint.turn,
            )
        })
        .collect()
}

// A steer lands at the run's next position with its checkpoint; a message the person never sent
// and a steer on an ended run write nothing. Killed by a row at the run's standing rather than its
// next position, by a row keyed on the opening's message, by the sent-message check dropped (a
// steer row with no checkpoint) and by the ended-run check dropped (the late steer written).
#[tokio::test]
async fn a_steers_write_records_its_checkpoint_at_its_position() {
    let database = TestDatabase::new(schema_parts());
    let log = open_log(&database, None).await;
    let home = tempfile::tempdir().expect("the test makes a home folder");
    let engine = test_engine(&database, Arc::clone(&log.service), home.path());
    let appender =
        SessionEventAppender::new(Arc::clone(&log.service), SESSION_EVENT_VERSION.clone());
    let session_id = test_session_id();
    let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
    insert_run(&database, session_id, run_id, "running");
    let [opening, steer, never_sent, late_steer] = [(); 4].map(|()| minted_item());
    let steered_count = || {
        stored_events(&database, &run_id)
            .into_iter()
            .filter(|(event_type, _, _)| event_type == "agent.turn.steered")
            .count()
    };

    let opening_sequence = send(&appender, session_id, run_id, opening).await;
    assert_eq!(start(&engine, run_id, Some(opening)).await, Some(1));
    let steer_sequence = send(&appender, session_id, run_id, steer).await;
    let written = engine
        .record_steer(run_id, turn(1), steer, None)
        .await
        .expect("the steer is written");
    assert!(matches!(written, SteerRecord::Written(_)), "{written:?}");
    let recorded = vec![
        (opening_sequence, 1, epoch_position(0, 1)),
        (steer_sequence, 1, epoch_position(0, 2)),
    ];
    assert_eq!(
        check_listed_checkpoints(&database, session_id, run_id),
        recorded
    );
    assert_eq!(steered_count(), 1);

    assert_eq!(
        engine
            .record_steer(run_id, turn(1), never_sent, None)
            .await
            .expect("an unsent message's landing reads"),
        SteerRecord::NotSent
    );
    send(&appender, session_id, run_id, late_steer).await;
    end_run_aside(&database.path(), &run_id);
    assert_eq!(
        engine
            .record_steer(run_id, turn(1), late_steer, None)
            .await
            .expect("a steer on an ended run reads"),
        SteerRecord::RunEnded
    );
    assert_eq!(
        check_listed_checkpoints(&database, session_id, run_id),
        recorded
    );
    assert_eq!(steered_count(), 1);
}
