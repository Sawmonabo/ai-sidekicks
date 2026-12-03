//! `session.snapshot.list`: the inspector's list of a project session's snapshots, one per prompt a
//! run took, a turn's opening or a steer, each the checkpoint standing before that prompt and named
//! `Before` and the first words the prompt's row records, a message of files alone's in lower
//! case; a turn's start that no new prompt opened has no row. The session's row, its checkpoints
//! and their prompts come from one database read; a chat has none.

use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt as _;
use rusqlite::{Connection, OptionalExtension as _, named_params};
use sidekicks_contracts::event::session::{SessionEvent, SessionEventReadError};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionShape;
use sidekicks_contracts::session::restore::{
    SessionSnapshotList, SessionSnapshotListRequest, SessionSnapshotListResponse,
    SessionSnapshotSummary,
};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_session::auto_title::first_words_after_before;
use sidekicks_session::checkpoints::store::kept::list_checkpoints;
use sidekicks_session::run::superseded::SupersededTurnsReadError;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_store::events::session::read::{
    DamagedFromSequenceReader, SessionEventReads, SessionLogReadError,
};

/// The statements the snapshot list keeps prepared on each read connection: the session's shape,
/// its checkpoints and the prompts at their sequences.
pub(crate) const SESSION_SNAPSHOTS_STATEMENT_CAPACITY: usize = 3;

/// What `session.snapshot.list` reads through.
pub(crate) struct SessionSnapshotSources {
    /// The read pool the one read runs on.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The sequence a damaged session's log reads stop before.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
}

// Why the list did not answer: a session the daemon does not hold, or a fault in the daemon.
#[derive(Debug, thiserror::Error)]
enum SnapshotListError {
    // The session is not one the daemon holds.
    #[error(transparent)]
    Refused(#[from] DomainError),
    // The read pool did not run the read.
    #[error("the read pool did not run the snapshot list's read")]
    Pool(#[from] DatabaseReadError),
    // SQLite refused a read, or a stored column did not read as its type.
    #[error("the snapshot list's read failed")]
    Read(#[from] rusqlite::Error),
    // The checkpoints, or the rollbacks that leave some of them out, did not read.
    #[error("the snapshot list could not read the session's checkpoints")]
    Checkpoints(#[from] SupersededTurnsReadError),
    // The log refused the read of the checkpoints' prompts.
    #[error("the snapshot list could not read the checkpoints' prompts")]
    Log(#[from] SessionLogReadError),
    // A checkpoint's prompt is stored as an event that does not read.
    #[error("a checkpoint's prompt does not read as an event")]
    Event(#[from] SessionEventReadError),
    // The event at a checkpoint's sequence is neither a message of the person's nor a turn's start.
    #[error("the event at checkpoint {sequence}'s sequence is no prompt")]
    NotAPrompt {
        // The sequence the checkpoint names.
        sequence: i64,
    },
}

/// Registers `session.snapshot.list` over `sources`, refusing a session the daemon does not hold
/// `session.notFound`. Fails the start when the method is already registered.
pub(crate) fn register_session_snapshots(
    registry: &mut MethodRegistryBuilder,
    sources: SessionSnapshotSources,
) -> Result<(), RegistrationError> {
    let sources = Arc::new(sources);
    registry.register::<SessionSnapshotList, _>(
        move |request: SessionSnapshotListRequest, _context: HandlerContext| {
            let sources = Arc::clone(&sources);
            async move { Ok(list_snapshots(&sources, request.session_id).await?) }.boxed()
        },
    )
}

impl From<SnapshotListError> for HandlerError {
    fn from(error: SnapshotListError) -> Self {
        match error {
            SnapshotListError::Refused(refusal) => Self::Refused(refusal),
            fault @ (SnapshotListError::Pool(_)
            | SnapshotListError::Read(_)
            | SnapshotListError::Checkpoints(_)
            | SnapshotListError::Log(_)
            | SnapshotListError::Event(_)
            | SnapshotListError::NotAPrompt { .. }) => Self::Internal(Box::new(fault)),
        }
    }
}

// The session's snapshots in one read: none for a chat, else one per checkpoint no later rollback
// took back whose prompt the log reads, oldest prompt first; the checkpoint of a turn's start no
// new prompt opened is reached through an undo to a steer into that turn, never listed. A prompt
// the log does not read, one at or past a damaged session's read bound or in a range it skipped,
// leaves its checkpoint out.
async fn list_snapshots(
    sources: &SessionSnapshotSources,
    session_id: SessionId,
) -> Result<SessionSnapshotListResponse, SnapshotListError> {
    let read_damaged_from_sequence = Arc::clone(&sources.read_damaged_from_sequence);
    sources
        .reads
        .read(ReadLength::Long, move |reader| {
            read_snapshots(reader, &*read_damaged_from_sequence, session_id)
        })
        .await
}

// The read `list_snapshots` runs, on one snapshot of the store.
fn read_snapshots(
    reader: &Connection,
    read_damaged_from_sequence: &DamagedFromSequenceReader,
    session_id: SessionId,
) -> Result<SessionSnapshotListResponse, SnapshotListError> {
    const SESSION_SHAPE_SQL: &str = "SELECT shape FROM sessions WHERE id = @sessionId";

    let snapshot = reader.unchecked_transaction()?;
    let shape = snapshot
        .prepare_cached(SESSION_SHAPE_SQL)?
        .query_row(
            named_params! { "@sessionId": session_id.text().as_str() },
            |row| text_column(row, 0, closed_word::<SessionShape>),
        )
        .optional()?
        .ok_or_else(|| session_not_found(&session_id))?;
    match shape {
        SessionShape::Chat => {
            return Ok(SessionSnapshotListResponse {
                snapshots: Vec::new(),
            });
        }
        SessionShape::Project => {}
    }
    let checkpoints = list_checkpoints(&snapshot, read_damaged_from_sequence, session_id)?;
    let sequences: Vec<i64> = checkpoints
        .iter()
        .map(|stored| i64::from(stored.checkpoint.message_sequence))
        .collect();
    let mut prompts: HashMap<i64, _> =
        SessionEventReads::new(&snapshot, read_damaged_from_sequence)
            .read_at_sequences(&session_id, &sequences)?
            .into_iter()
            .map(|envelope| (i64::from(envelope.sequence), envelope))
            .collect();
    let mut snapshots = Vec::with_capacity(checkpoints.len());
    for stored in checkpoints {
        let sequence = i64::from(stored.checkpoint.message_sequence);
        let Some(envelope) = prompts.remove(&sequence) else {
            continue;
        };
        let event = SessionEvent::from_envelope(&envelope)?;
        if let SessionEvent::AgentTurnStarted(_) = event {
            continue;
        }
        let SessionEvent::UserMessageSent(prompt) = event else {
            return Err(SnapshotListError::NotAPrompt { sequence });
        };
        let name = NonEmptyText::new(format!(
            "Before {}",
            first_words_after_before(prompt.message.as_str(), &prompt.first_words)
        ))
        .expect("a name that starts with `Before` is never empty");
        snapshots.push(SessionSnapshotSummary {
            snapshot_id: stored.checkpoint.checkpoint_id,
            name,
            created_at: stored.created_at,
        });
    }
    Ok(SessionSnapshotListResponse { snapshots })
}
