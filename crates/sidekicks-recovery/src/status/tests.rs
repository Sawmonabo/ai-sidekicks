//! The runs that need the person, as the status read lists them beside the damaged sessions.

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use sidekicks_contracts::daemon::recovery::{DaemonRecoveryHaltedRun, DaemonRecoverySession};
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::run::control::RunFailureCategory;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength, read_pool_size,
};
use sidekicks_store::database::writer::test_file::{TestDatabase, test_run_id, test_session_id};

use super::{RECOVERY_STATUS_STATEMENT_CAPACITY, RecoveryStatusTracker};
use crate::test_pass::insert_runs;

// Bounds every wait the pool and the read must answer, so a hang fails the test.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

// A database with the daemon's tables and no run, and the read pool the status read checks halts
// through.
fn test_reads() -> (TestDatabase, DatabaseReadPool) {
    let database = TestDatabase::new(sidekicks_approval::schema::schema_parts());
    drop(database.opener()().expect("the test database opens with its tables"));
    let reads = DatabaseReadPool::new(database.path(), RECOVERY_STATUS_STATEMENT_CAPACITY);
    (database, reads)
}

// The status read's entry for `session_id`, `None` when it is not listed.
async fn entry_of(
    tracker: &RecoveryStatusTracker,
    reads: &DatabaseReadPool,
    session_id: &SessionId,
) -> Option<DaemonRecoverySession> {
    tracker
        .read(reads)
        .await
        .sessions
        .into_iter()
        .find(|session| session.session_id == *session_id)
}

// A halt on a diverged resume that carries no failure.
fn diverged_halt(run_id: RunId) -> DaemonRecoveryHaltedRun {
    DaemonRecoveryHaltedRun {
        run_id,
        recovery_condition: RecoveryCondition::RecoveryNeeded,
        failure_category: None,
    }
}

// A halt whose run has since ended in the store is not listed and the read forgets it, while a
// halt whose run is still live and a failed resume's mark, whose run had ended when it was made,
// stay. Killed by the check skipped, by every halt with a stored run forgotten, and by a failed
// resume's mark checked as a halt.
#[tokio::test]
async fn a_halt_whose_run_ended_is_forgotten() {
    let (database, reads) = test_reads();
    let tracker = RecoveryStatusTracker::new();
    tracker.mark_pass_ended();
    let session = test_session_id();
    let ended = test_run_id();
    let failed = test_run_id();
    let live = test_run_id();
    insert_runs(
        &database,
        session,
        &[
            (ended, "interrupted"),
            (failed, "failed"),
            (live, "waitingForInput"),
        ],
    );
    tracker.mark_run_halted(&session, diverged_halt(ended));
    let failed_resume = DaemonRecoveryHaltedRun {
        run_id: failed,
        recovery_condition: RecoveryCondition::ReauthRequired,
        failure_category: Some(RunFailureCategory::ProviderFailure),
    };
    tracker.mark_run_halted(&session, failed_resume.clone());
    tracker.mark_run_halted(&session, diverged_halt(live));

    let mut listed = vec![failed_resume, diverged_halt(live)];
    listed.sort_by_key(|run| run.run_id);
    assert_eq!(
        entry_of(&tracker, &reads, &session)
            .await
            .and_then(|entry| entry.halted_runs),
        Some(listed)
    );
    assert!(!tracker.lock().halted_runs[&session].contains_key(&ended));
    assert_eq!(tracker.read_session_write_refusal(&session), None);
}

// A failed resume marked on a run while the read waits for a connection, after it took the run's
// diverged halt to check and before it finds that run ended, stays listed. Killed by the re-lock
// forgetting an ended halt whatever its mark is by then.
#[tokio::test]
async fn a_mark_made_while_the_read_waits_is_kept() {
    let (database, reads) = test_reads();
    let reads = Arc::new(reads);
    let tracker = RecoveryStatusTracker::new();
    tracker.mark_pass_ended();
    let session = test_session_id();
    let run = test_run_id();
    insert_runs(&database, session, &[(run, "interrupted")]);
    tracker.mark_run_halted(&session, diverged_halt(run));

    // Reads blocked on a channel hold every connection.
    let (started_sender, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (releases, holds): (Vec<_>, Vec<_>) = (0..read_pool_size())
        .map(|_| {
            let (release, released) = std::sync::mpsc::channel::<()>();
            let (reads, started) = (Arc::clone(&reads), started_sender.clone());
            let hold = tokio::spawn(async move {
                reads
                    .read(ReadLength::Short, move |_connection| {
                        started.send(()).expect("the test listens");
                        released.recv().expect("the test releases the read");
                        Ok::<_, DatabaseReadError>(())
                    })
                    .await
            });
            (release, hold)
        })
        .unzip();
    for _ in 0..read_pool_size() {
        tokio::time::timeout(ANSWER_WAIT, started.recv())
            .await
            .expect("each held read finds a connection")
            .expect("a held read starts");
    }
    // One poll takes the halts to check and leaves the read waiting for a connection.
    let mut status = Box::pin(tracker.read(&reads));
    let first_poll = std::future::poll_fn(|context| Poll::Ready(status.as_mut().poll(context)));
    assert!(first_poll.await.is_pending());

    let failed_resume = DaemonRecoveryHaltedRun {
        run_id: run,
        recovery_condition: RecoveryCondition::ReauthRequired,
        failure_category: Some(RunFailureCategory::ProviderFailure),
    };
    tracker.mark_run_halted(&session, failed_resume.clone());
    for release in releases {
        release.send(()).expect("the held read waits");
    }
    for hold in holds {
        tokio::time::timeout(ANSWER_WAIT, hold)
            .await
            .expect("the held read ends")
            .expect("the held read's task ends")
            .expect("the held read runs");
    }
    let status = tokio::time::timeout(ANSWER_WAIT, status)
        .await
        .expect("the read ends once a connection is free");
    assert_eq!(
        status
            .sessions
            .into_iter()
            .find(|entry| entry.session_id == session)
            .and_then(|entry| entry.halted_runs),
        Some(vec![failed_resume])
    );
}
