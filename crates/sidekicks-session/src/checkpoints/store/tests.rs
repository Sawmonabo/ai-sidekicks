//! The checkpoint store's tests: the version an undo puts back per path, each kind of version as
//! recorded, a window's repository and ignored folders, the newest checkpoint and one checkpoint's
//! paths, the open windows and the failed edits, a path's one current shadow and the shadows a
//! window stands on, the delete of an unused shadow, a session's volume folders, and an undo's
//! outcome saved once under its key.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::ffi;
use sidekicks_contracts::event::envelope::{SourceEpoch, SourcePosition};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::transcript::turn_attribution::EpochPosition;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::{EntryIdentity, FileFacts, VolumeId};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
use sidekicks_store::database::writer::{DatabaseWriter, DatabaseWriterOptions, WriteError};

use super::shadows::{
    Shadow, ShadowContent, ShadowId, current_shadows, delete_unused_shadow_statement,
    insert_current_shadow_statement, link_window_shadow_statement, retire_current_shadow_statement,
    unlink_window_shadows_statement, unused_shadows, window_shadows,
};
use super::{
    Checkpoint, CheckpointVersion, CommandWindowId, CommandWindowOpening,
    insert_checkpoint_statement, insert_version_statement, open_command_window_statement,
    versions_after,
};
use crate::checkpoints::schema::{
    CheckpointVersionContent, CheckpointVersionLeg, CopyMode, NotKeptReason, schema_parts,
};

/// A database on the checkpoint schema, the writer every write of the test goes through, which
/// holds the schema's references, and the session and run its checkpoints name.
pub(crate) struct Fixture {
    /// The database file.
    pub(crate) database: TestDatabase,
    /// The writer of every write.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The session the checkpoints name.
    pub(crate) session_id: SessionId,
    run_id: RunId,
}

impl Fixture {
    /// A fresh database with its writer open, and a session and run of its own.
    pub(crate) async fn new() -> Self {
        let database = TestDatabase::new(schema_parts());
        let writer = Arc::new(
            DatabaseWriter::open(database.opener(), DatabaseWriterOptions::default())
                .await
                .expect("the writer opens its database"),
        );
        let session_id = test_session_id();
        let run_id = RunId::try_from(mint_uuid_v7()).expect("a minted UUID is a run id");
        Self {
            database,
            writer,
            session_id,
            run_id,
        }
    }

    /// A checkpoint of the fixture's run before the prompt at `message_sequence`.
    pub(crate) fn checkpoint(&self, message_sequence: u64) -> Checkpoint {
        Checkpoint {
            boundary: crate::checkpoints::store::CheckpointBoundary::BeforeMessage,
            checkpoint_id: SnapshotId::new(mint_uuid_v7().to_string()).expect("a snapshot id"),
            session_id: self.session_id,
            message_sequence: sequence(message_sequence),
            run_id: self.run_id,
            turn_number: SafeInt::new(1).expect("a turn number"),
            turn: EpochPosition {
                epoch: SourceEpoch(SafeInt::ZERO),
                position: SourcePosition(sequence(message_sequence)),
            },
        }
    }

    /// Writes a checkpoint before the prompt at `message_sequence` holding `versions`, in order,
    /// and returns its id.
    pub(crate) async fn record(
        &self,
        message_sequence: u64,
        versions: &[CheckpointVersion],
    ) -> SnapshotId {
        self.record_after(Vec::new(), message_sequence, versions)
            .await
    }

    /// Writes `first`, then a checkpoint as [`Fixture::record`] does, in one write.
    async fn record_after(
        &self,
        first: Vec<WriteStatement>,
        message_sequence: u64,
        versions: &[CheckpointVersion],
    ) -> SnapshotId {
        let checkpoint = self.checkpoint(message_sequence);
        let mut statements = first;
        statements.push(insert_checkpoint_statement(&checkpoint, None));
        statements.extend(
            versions
                .iter()
                .map(|version| insert_version_statement(&checkpoint.checkpoint_id, version)),
        );
        self.writer
            .write(statements)
            .await
            .expect("the checkpoint is written");
        checkpoint.checkpoint_id
    }
}

#[tokio::test]
async fn an_undo_puts_back_the_earliest_version_after_the_point() {
    let fixture = Fixture::new().await;
    fixture
        .record(
            2,
            &[version(
                "/repo/a.txt",
                copy('a', CopyMode::Executable(false)),
            )],
        )
        .await;
    let second = fixture
        .record(
            6,
            &[version(
                "/repo/a.txt",
                copy('b', CopyMode::Executable(false)),
            )],
        )
        .await;
    fixture
        .record(
            10,
            &[version(
                "/repo/a.txt",
                copy('c', CopyMode::Executable(false)),
            )],
        )
        .await;
    let reader = fixture.database.reader();

    // A point inside the first prompt's turn, and a point just before the second prompt.
    for before_sequence in [3, 6] {
        let versions = versions_after(
            &reader,
            fixture.session_id,
            &fixture.checkpoint(before_sequence),
            &[],
        )
        .expect("the versions read");
        assert_eq!(versions.len(), 1, "one version per path");
        assert_eq!(versions[0].checkpoint_id, second);
        assert_eq!(
            versions[0].version.content,
            copy('b', CopyMode::Executable(false))
        );
    }
}

// Kills: the partial unique index dropped, the retire matching another session, facts that are
// `None` stored as zeros (a failed read compared as unchanged), the volume id or time precision
// dropped, and an unlink that removes nothing.
#[tokio::test]
async fn a_path_keeps_one_current_shadow_and_an_open_window_the_one_it_linked() {
    let fixture = Fixture::new().await;
    let other_session = SessionId::try_from(mint_uuid_v7()).expect("a session id");
    let path = "/repo/large.bin";
    let first = shadow(
        fixture.session_id,
        path,
        ShadowContent::Cloned {
            clone_path: FilesystemPath::new("/volume/.ai-sidekicks-501/session/clone".to_owned())
                .expect("a test path"),
            volume_id: Some("0A1B2C3D-volume".parse::<VolumeId>().expect("a volume id")),
        },
        Some(FileFacts {
            identity: "16777232:4242"
                .parse::<EntryIdentity>()
                .expect("an identity"),
            size: 11 * 1024 * 1024,
            link_count: 1,
            modified: 1_789_999_999_000_000_001,
            changed: 1_789_999_999_500_000_002,
        }),
    );
    let others = shadow(other_session, path, failed(), None);
    let window_id = CommandWindowId::mint();
    let checkpoint = fixture.checkpoint(2);
    fixture
        .writer
        .write(vec![
            insert_checkpoint_statement(&checkpoint, None),
            open_command_window_statement(&CommandWindowOpening {
                command: "make large.bin".to_owned(),
                ..uncaptured_window(window_id, &checkpoint.checkpoint_id)
            }),
            insert_current_shadow_statement(&first),
            insert_current_shadow_statement(&others),
            link_window_shadow_statement(window_id, first.shadow_id),
        ])
        .await
        .expect("the window and its shadows are written");

    let second_current = shadow(fixture.session_id, path, failed(), None);
    let refusal = fixture
        .writer
        .write(vec![insert_current_shadow_statement(&second_current)])
        .await
        .expect_err("a second current shadow of the path is refused");
    assert_eq!(extended_code(&refusal), Some(ffi::SQLITE_CONSTRAINT_UNIQUE));

    let second = shadow(fixture.session_id, path, failed(), None);
    fixture
        .writer
        .write(vec![
            retire_current_shadow_statement(fixture.session_id, &first.path),
            insert_current_shadow_statement(&second),
        ])
        .await
        .expect("the retire lets a new shadow be current");

    let reader = fixture.database.reader();
    assert_eq!(
        current_shadows(&reader, fixture.session_id).expect("the shadows read"),
        [second]
    );
    assert_eq!(
        current_shadows(&reader, other_session).expect("the shadows read"),
        [others],
        "another session's shadow of the path stays current"
    );
    assert_eq!(
        window_shadows(&reader, window_id).expect("the window's shadows read"),
        [first],
        "the window keeps the shadow it stood on, as recorded"
    );

    fixture
        .writer
        .write(vec![unlink_window_shadows_statement(window_id)])
        .await
        .expect("the window's links are removed");
    assert!(
        window_shadows(&reader, window_id)
            .expect("the window's shadows read")
            .is_empty(),
        "the window's links are gone"
    );
}

// Kills: any of the delete's three guards or the read's dropped, and the retire left writing
// nothing when the path has no current shadow.
#[tokio::test]
async fn a_retired_shadow_is_deleted_only_while_nothing_uses_it() {
    let fixture = Fixture::new().await;
    let checkpoint = fixture.checkpoint(2);
    let window_id = CommandWindowId::mint();
    let current = shadow(fixture.session_id, "/repo/current.bin", failed(), None);
    let linked = shadow(fixture.session_id, "/repo/linked.bin", failed(), None);
    let versioned = shadow(fixture.session_id, "/repo/versioned.bin", failed(), None);
    let unused = shadow(fixture.session_id, "/repo/unused.bin", failed(), None);
    let versioned_version = version(
        "/repo/versioned.bin",
        CheckpointVersionContent::Shadow {
            shadow_id: versioned.shadow_id,
            line_count: Some(11),
        },
    );
    let mut statements = vec![
        insert_checkpoint_statement(&checkpoint, None),
        open_command_window_statement(&uncaptured_window(window_id, &checkpoint.checkpoint_id)),
    ];
    statements.extend(
        [&current, &linked, &versioned, &unused]
            .into_iter()
            .map(insert_current_shadow_statement),
    );
    statements.push(link_window_shadow_statement(window_id, linked.shadow_id));
    statements.push(insert_version_statement(
        &checkpoint.checkpoint_id,
        &versioned_version,
    ));
    statements.extend(
        [&linked, &versioned, &unused]
            .into_iter()
            .map(|retired| retire_current_shadow_statement(fixture.session_id, &retired.path)),
    );
    fixture
        .writer
        .write(statements)
        .await
        .expect("the shadows are written and three retired");

    let reader = fixture.database.reader();
    assert_eq!(
        unused_shadows(&reader, fixture.session_id).expect("the unused shadows read"),
        std::slice::from_ref(&unused)
    );
    for used in [&current, &linked, &versioned] {
        let refusal = fixture
            .writer
            .write(vec![delete_unused_shadow_statement(used.shadow_id)])
            .await
            .expect_err("a shadow still in use is not deleted");
        assert_eq!(
            refusal.refused_statement_index(),
            Some(0),
            "{}",
            used.path.as_str()
        );
    }
    fixture
        .writer
        .write(vec![delete_unused_shadow_statement(unused.shadow_id)])
        .await
        .expect("the unused shadow is deleted");
    assert_eq!(
        unused_shadows(&reader, fixture.session_id).expect("the unused shadows read"),
        Vec::<Shadow>::new()
    );

    let refusal = fixture
        .writer
        .write(vec![retire_current_shadow_statement(
            fixture.session_id,
            &test_path("/repo/never-shadowed.bin"),
        )])
        .await
        .expect_err("a retire with no current shadow is refused");
    assert_eq!(refusal.refused_statement_index(), Some(0));
}

fn sequence(value: u64) -> SafeInt<0> {
    SafeInt::new(value).expect("a test sequence is a safe integer")
}

/// An edit's version of `path` with `content`.
fn version(path: &str, content: CheckpointVersionContent) -> CheckpointVersion {
    CheckpointVersion {
        path: FilesystemPath::new(path.to_owned()).expect("a test path"),
        leg: CheckpointVersionLeg::Edit,
        content,
        parent_real_path: FilesystemPath::new("/repo".to_owned()).expect("a test path"),
        window_id: None,
        tool_call_id: None,
    }
}

/// A command window of `checkpoint_id` whose before-capture failed.
fn uncaptured_window(
    window_id: CommandWindowId,
    checkpoint_id: &SnapshotId,
) -> CommandWindowOpening {
    CommandWindowOpening {
        window_id,
        checkpoint_id: checkpoint_id.clone(),
        tree_before: None,
        head_before: None,
        commit_before: None,
        git_common_dir: None,
        ignored_folders: Vec::new(),
        repo_mount_id: None,
        command: "make".to_owned(),
        tool_call_id: None,
    }
}

fn test_path(path: &str) -> FilesystemPath {
    FilesystemPath::new(path.to_owned()).expect("a test path")
}

/// A current shadow of `path` in `session_id` holding `content` and `facts`.
fn shadow(
    session_id: SessionId,
    path: &str,
    content: ShadowContent,
    facts: Option<FileFacts>,
) -> Shadow {
    Shadow {
        shadow_id: ShadowId::mint(),
        session_id,
        path: FilesystemPath::new(path.to_owned()).expect("a test path"),
        content,
        facts,
        taken_at: jiff::Timestamp::from_nanosecond(1_790_000_000_123_456_789)
            .expect("a test instant"),
        time_precision: Duration::from_nanos(1_000),
    }
}

/// A shadow kept without a clone because its read failed.
fn failed() -> ShadowContent {
    ShadowContent::NotKept {
        reason: NotKeptReason::Failed,
    }
}

/// A copy whose hash is `digit` repeated, put back with `mode`.
fn copy(digit: char, mode: CopyMode) -> CheckpointVersionContent {
    CheckpointVersionContent::Copy {
        line_count: 1,
        hash: Sha256Hex::new(digit.to_string().repeat(64)).expect("a test hash"),
        mode,
    }
}

/// The SQLite extended code a write SQLite failed at a statement carries.
fn extended_code(error: &WriteError) -> Option<i32> {
    error
        .failed_statement()
        .and_then(|(_, failure)| failure.sqlite_error())
        .map(|failure| failure.extended_code)
}
