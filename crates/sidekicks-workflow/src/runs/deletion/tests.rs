use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, params};
use sidekicks_contracts::wire::instant::instant;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::retention::WorkflowRunPurgePreviewResponse;
use sidekicks_contracts::workflow::run::status::{WorkflowRunStatus, WorkflowStepStatus};
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_store::data_folder::workflow_run_folder;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::schema::session_directory::insert_session_row;
use sidekicks_store::database::writer::test_file::TestDatabase;
use sidekicks_store::events::log_service::test_fixture::open_log;
use sidekicks_workspace::git::worktree::test_rows::{RunContextRow, insert_worktree_rows};

use super::{
    RUNS_PER_DELETE_WRITE, RunGuard, WORKFLOW_RUN_DELETION_STATEMENT_CAPACITY, WorkflowRunDeletion,
    WorkflowRunDeletionError, WorkflowRunNotDeletable, read_removable_runs,
};
use crate::test_rows::{
    TEST_SESSION_ID, TestStep, insert_run, insert_step, insert_workflow_version,
};

const DEFINITION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e50";
const VERSION_ID: &str = "0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d4e51";
const OTHER_SESSION_ID: &str = "00000000-0000-7000-8000-000000000002";
const GIT_COMMON_DIR: &str = "/repos/app/.git";
const OLD: &str = "2026-10-01T00:00:00.000Z";
const NEW: &str = "2026-10-20T00:00:00.000Z";
const ENDED: &str = "2026-10-02T00:00:00.000Z";
const CUTOFF: &str = "2026-10-10T00:00:00.000Z";

/// A run still going is refused with nothing written and its folder kept; an ended run goes with
/// its step and its execution context, children before the run as the foreign keys hold them, its
/// deleted event is appended, and its own folder goes with the workflow's runs folder it leaves
/// empty. Mutations: drop the going-status guard; delete the run before its steps; drop the
/// event's append, the steps' delete or the execution context's delete from the run's write; leave
/// the run's folder or the emptied runs folder; remove the folder of a refused run.
#[tokio::test]
async fn a_delete_refuses_a_going_run_and_removes_an_ended_one_with_its_event() {
    let database = TestDatabase::new(crate::schema::schema_parts());
    let (deletion, rows) = open_deletion(&database).await;
    let going = run_id(1);
    let ended = run_id(2);
    insert_run(
        &rows,
        &going,
        VERSION_ID,
        WorkflowRunStatus::Running,
        OLD,
        None,
    );
    insert_run(
        &rows,
        &ended,
        VERSION_ID,
        WorkflowRunStatus::Succeeded,
        OLD,
        Some(ENDED),
    );
    for run in [&going, &ended] {
        insert_step(
            &rows,
            run,
            &TestStep {
                execution_index: 0,
                status: WorkflowStepStatus::Succeeded,
                wait_cause: None,
                wait_account_id: None,
                resume_at: None,
            },
        );
    }
    RunContextRow {
        run_id: &ended,
        git_common_dir: Some(GIT_COMMON_DIR),
        ..RunContextRow::BOUND_ROOT
    }
    .insert(&rows)
    .expect("the test stores the run's context");
    let going_folder = make_run_folder(&database, 1);

    let refused = deletion
        .delete(workflow_run_id(1))
        .await
        .expect_err("a running run is refused");
    assert!(matches!(
        refused,
        WorkflowRunDeletionError::NotDeletable(WorkflowRunNotDeletable::Going {
            status: WorkflowRunStatus::Running,
            ..
        })
    ));
    assert_eq!(run_row_count(&rows, &going), 2);
    assert_eq!(deleted_event_runs(&rows), Vec::<String>::new());
    assert!(is_there(&going_folder));
    std::fs::remove_dir_all(&going_folder).expect("the test clears the going run's folder");
    let ended_folder = make_run_folder(&database, 2);

    let deleted = deletion
        .delete(workflow_run_id(2))
        .await
        .expect("an ended run is deleted");
    assert_eq!(deleted, workflow_run_id(2));
    assert_eq!(run_row_count(&rows, &ended), 0);
    assert_eq!(deleted_event_runs(&rows), vec![ended]);
    let runs_folder = ended_folder.parent().expect("the runs folder");
    assert!(!is_there(&ended_folder));
    assert!(!is_there(runs_folder));
}

/// The preview counts exactly the runs the bulk delete then removes, across two sessions, and what
/// it leaves: a kept run, a waiting run and a failed run parked on its step, a chain's first run
/// while a later run of the chain runs, and a run newer than the bound. A deleted run's own folder
/// goes and a left run's stays, with the runs folder that still holds it. Mutations: drop the chain
/// condition or the Keep mark from what bulk delete removes; leave a deleted run's folder; remove
/// the runs folder while a left run's folder is in it.
#[tokio::test]
async fn a_bulk_delete_removes_what_its_preview_counted() {
    let database = TestDatabase::new(crate::schema::schema_parts());
    let (deletion, rows) = open_deletion(&database).await;
    let ended = |number, started_at| {
        insert_run(
            &rows,
            &run_id(number),
            VERSION_ID,
            WorkflowRunStatus::Succeeded,
            started_at,
            Some(ENDED),
        );
    };
    ended(1, OLD);
    ended(2, OLD);
    rows.execute(
        "UPDATE workflow_runs SET session_id = ?1 WHERE id = ?2",
        params![OTHER_SESSION_ID, run_id(2)],
    )
    .expect("the test moves a run to another session");
    ended(3, OLD);
    rows.execute(
        "UPDATE workflow_runs SET kept = 1 WHERE id = ?1",
        [run_id(3)],
    )
    .expect("the test keeps a run");
    insert_run(
        &rows,
        &run_id(4),
        VERSION_ID,
        WorkflowRunStatus::Waiting,
        OLD,
        None,
    );
    insert_run(
        &rows,
        &run_id(5),
        VERSION_ID,
        WorkflowRunStatus::Failed,
        OLD,
        None,
    );
    ended(6, OLD);
    insert_run(
        &rows,
        &run_id(7),
        VERSION_ID,
        WorkflowRunStatus::Running,
        NEW,
        None,
    );
    rows.execute(
        "UPDATE workflow_runs SET chain_root_run_id = ?1, chain_run_count = NULL,
           chain_kept_going = NULL WHERE id = ?2",
        params![run_id(6), run_id(7)],
    )
    .expect("the test chains a later run onto a first run");
    ended(8, NEW);
    let page_size = u16::try_from(RUNS_PER_DELETE_WRITE).expect("the page size fits the test ids");
    let older_runs = [1, 2]
        .into_iter()
        .chain(9..=page_size + 7)
        .collect::<Vec<_>>();
    for &number in &older_runs[2..] {
        ended(number, OLD);
    }
    let cutoff = instant(CUTOFF);
    let first_page = read_removable_runs(&rows, Some(&cutoff), None).expect("the first page reads");
    assert_eq!(first_page.len(), RUNS_PER_DELETE_WRITE);
    let last = first_page.last().expect("the first page holds runs");
    let second_page = read_removable_runs(
        &rows,
        Some(&cutoff),
        Some((last.session_id, last.workflow_run_id)),
    )
    .expect("the second page reads");
    let second_page_runs: Vec<_> = second_page.iter().map(|run| run.workflow_run_id).collect();
    assert_eq!(second_page_runs, [workflow_run_id(2)]);
    let deleted_folder = make_run_folder(&database, 1);
    let kept_folder = make_run_folder(&database, 3);

    let preview = deletion
        .preview_delete_older_than(&instant(CUTOFF))
        .await
        .expect("the preview reads");
    let counts = |preview: &WorkflowRunPurgePreviewResponse| {
        (
            preview.delete_count.get(),
            preview.kept_count.get(),
            preview.waiting_count.get(),
        )
    };
    assert_eq!(counts(&preview), (u64::from(page_size) + 1, 1, 2));

    let deleted = deletion
        .delete_older_than(&instant(CUTOFF))
        .await
        .expect("the bulk delete commits");
    let mut deleted_ids = deleted;
    deleted_ids.sort_by_key(|id| id.text().as_str().to_owned());
    let ids: Vec<_> = older_runs.iter().copied().map(workflow_run_id).collect();
    assert_eq!(deleted_ids, ids);
    for number in 1..=page_size + 7 {
        let is_deleted = older_runs.contains(&number);
        assert_eq!(
            run_row_count(&rows, &run_id(number)),
            i64::from(!is_deleted),
            "run {number}"
        );
    }
    let mut event_runs = deleted_event_runs(&rows);
    event_runs.sort();
    assert_eq!(
        event_runs,
        older_runs.into_iter().map(run_id).collect::<Vec<_>>()
    );
    assert!(!is_there(&deleted_folder));
    assert!(is_there(&kept_folder.join("notes.txt")));

    let after = deletion
        .preview_delete_older_than(&instant(CUTOFF))
        .await
        .expect("the preview reads");
    assert_eq!(counts(&after), (0, 1, 2));
}

#[tokio::test]
async fn a_cutoff_between_milliseconds_takes_the_runs_started_before_it() {
    let database = TestDatabase::new(crate::schema::schema_parts());
    let (deletion, rows) = open_deletion(&database).await;
    for (number, started_at) in [
        (1, "2026-10-10T00:00:00.000Z"),
        (2, "2026-10-10T00:00:00.001Z"),
    ] {
        insert_run(
            &rows,
            &run_id(number),
            VERSION_ID,
            WorkflowRunStatus::Succeeded,
            started_at,
            Some(NEW),
        );
    }
    let exact = deletion
        .preview_delete_older_than(&instant("2026-10-10T00:00:00.0000000000Z"))
        .await
        .expect("the exact cutoff reads");
    assert_eq!(exact.delete_count.get(), 0);
    let cutoff = "2026-10-10T00:00:00.0000000001Z";
    let preview = deletion
        .preview_delete_older_than(&instant(cutoff))
        .await
        .expect("the subnanosecond cutoff reads");
    assert_eq!(preview.delete_count.get(), 1);
    let deleted: Vec<WorkflowRunId> = deletion
        .delete_older_than(&instant(cutoff))
        .await
        .expect("the bulk delete commits");
    assert_eq!(deleted, [workflow_run_id(1)]);
    assert_eq!(run_row_count(&rows, &run_id(2)), 1);
}

/// A bulk delete write whose guard refuses a run kept since its page was read drops that run and
/// writes the rest again: the kept run stays with its rows and no event, and the others go with
/// theirs. Mutation: answer the guard's refusal instead of dropping the run.
#[tokio::test]
async fn a_run_kept_since_its_page_was_read_is_left_and_the_rest_go() {
    let database = TestDatabase::new(crate::schema::schema_parts());
    let (deletion, rows) = open_deletion(&database).await;
    for number in 1..=3 {
        insert_run(
            &rows,
            &run_id(number),
            VERSION_ID,
            WorkflowRunStatus::Succeeded,
            OLD,
            Some(ENDED),
        );
    }
    let cutoff = instant(CUTOFF);
    let page = read_removable_runs(&rows, Some(&cutoff), None).expect("the page reads");
    assert_eq!(page.len(), 3);
    rows.execute(
        "UPDATE workflow_runs SET kept = 1 WHERE id = ?1",
        [run_id(2)],
    )
    .expect("the test keeps a run");

    let deleted = deletion
        .delete_still_removable_runs(
            page,
            RunGuard::StillRemovable {
                older_than: Some(&cutoff),
            },
            &mut super::RunDeletionFailures::default(),
        )
        .await
        .expect("the runs still removable are deleted");
    assert_eq!(deleted, vec![workflow_run_id(1), workflow_run_id(3)]);
    for number in 1..=3 {
        assert_eq!(
            run_row_count(&rows, &run_id(number)),
            i64::from(number == 2),
            "run {number}"
        );
    }
    assert_eq!(deleted_event_runs(&rows), vec![run_id(1), run_id(3)]);
}

/// The deletion over a test database holding the event, workflow and run context tables and the
/// rows a run's context points at, foreign keys on, its data folder the database's own folder, and
/// a connection the test writes and reads rows through.
async fn open_deletion(database: &TestDatabase) -> (WorkflowRunDeletion, Connection) {
    let event_log = open_log(database, None).await;
    let pool = Arc::new(DatabaseReadPool::new(
        database.path(),
        WORKFLOW_RUN_DELETION_STATEMENT_CAPACITY,
    ));
    let rows = database.reader();
    for session in [TEST_SESSION_ID, OTHER_SESSION_ID] {
        insert_session_row(&rows, session, None, None);
    }
    insert_worktree_rows(&rows);
    insert_workflow_version(&rows, DEFINITION_ID, VERSION_ID, "Nightly");
    let data_folder = data_folder(database);
    (
        WorkflowRunDeletion::new(
            pool,
            event_log.writer,
            event_log.service,
            RemovalRoot::open(&data_folder).expect("the test holds its data folder"),
            super::test_packing(),
            Arc::new(crate::engine::ports::RefusingPorts),
        ),
        rows,
    )
}

/// The data folder the test's deletion removes runs' folders from.
fn data_folder(database: &TestDatabase) -> PathBuf {
    database
        .path()
        .parent()
        .expect("the database file sits in its folder")
        .to_path_buf()
}

/// Makes run `number`'s own folder, holding a file, as a start makes it for a session with no
/// folder, and answers it.
fn make_run_folder(database: &TestDatabase, number: u16) -> PathBuf {
    let definition_id = WorkflowDefinitionId::new(DEFINITION_ID).expect("the test's workflow id");
    let folder = workflow_run_folder(
        &data_folder(database),
        &definition_id,
        &workflow_run_id(number),
    );
    std::fs::create_dir_all(&folder).expect("the test makes the run's folder");
    std::fs::write(folder.join("notes.txt"), "kept").expect("the test writes into the folder");
    folder
}

fn is_there(folder: &Path) -> bool {
    folder.try_exists().expect("the test reads the folder")
}

fn run_id(number: u16) -> String {
    format!("0199c1a2-7b3e-7c4d-8e5f-0a1b2c3d{number:04}")
}

fn workflow_run_id(number: u16) -> WorkflowRunId {
    WorkflowRunId::new(&run_id(number)).expect("the test's run id")
}

fn count(rows: &Connection, sql: &str, run_id: &str) -> i64 {
    rows.query_row(sql, [run_id], |row| row.get(0))
        .expect("the test counts rows")
}

fn run_row_count(rows: &Connection, run_id: &str) -> i64 {
    count(
        rows,
        "SELECT (SELECT COUNT(*) FROM workflow_runs WHERE id = ?1)
           + (SELECT COUNT(*) FROM workflow_steps WHERE workflow_run_id = ?1)
           + (SELECT COUNT(*) FROM run_execution_contexts WHERE run_id = ?1)",
        run_id,
    )
}

// The runs named by the log's deleted events, in sequence order per session.
fn deleted_event_runs(rows: &Connection) -> Vec<String> {
    let mut statement = rows
        .prepare(
            "SELECT json_extract(payload, '$.workflowRunId') FROM session_events
             WHERE type = 'workflow.run.deleted' ORDER BY session_id, sequence",
        )
        .expect("the test reads the log");
    statement
        .query_map([], |row| row.get(0))
        .expect("the test reads the log")
        .collect::<rusqlite::Result<_>>()
        .expect("the log reads")
}
