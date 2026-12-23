//! The latest readings the drivers publish, each held until its run, tool call or session ends: a
//! session's context reading, a run's turn readings and the status line under each running tool
//! call. A session's context reading is also kept in the database until the session closes, so a
//! subscriber after a restart reads it before the provider's process publishes again. A subscriber
//! reads the held reading at once and then only the newest after each change, so a slow one never
//! reads a queue of stale readings. The readings hold only the sessions open now, in one set they
//! share: a session is taken in when it is created, at the daemon's start while its row reads
//! open, and when a rebuild writes its row open; it goes, with all the readings held for it, when
//! it closes, is purged or a rebuild writes its row ended. A reading published for a session not
//! held is dropped, and a follow of one ends at once.

use std::collections::HashSet;
use std::error::Error;
use std::sync::{Arc, LazyLock, RwLock, Weak};

use rusqlite::Connection;
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::mutex_lock::{read, write};
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::schema::session_directory::read_session_state;
use sidekicks_store::database::stored_column::text_column;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};

pub mod context;
mod latest;
pub mod tool_call_status;
pub mod turn;

/// The statements the readings prepare on the shared read pool: a session's row, a run's state and
/// a session's kept context reading.
pub const READINGS_STATEMENT_CAPACITY: usize = 3;

// The sessions whose row reads open: neither closed nor being purged.
static SELECT_OPEN_SESSIONS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT id FROM sessions WHERE state NOT IN ('{closed}', '{purge_requested}')",
        closed = <&'static str>::from(SessionState::Closed),
        purge_requested = <&'static str>::from(SessionState::PurgeRequested),
    )
});

/// Why a subscriber to a reading could not be followed.
#[derive(Debug, thiserror::Error)]
pub enum ReadingFollowError {
    /// The session or the run is not one this daemon holds (`session.notFound`,
    /// `agent.run.notFound`).
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused the read of the session, the run or the session's kept context reading.
    #[error("the session, run or kept reading a reading follows could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

impl From<ReadingFollowError> for HandlerError {
    /// A refusal answers by its code; any other failure is a fault in the daemon.
    fn from(error: ReadingFollowError) -> Self {
        match error {
            ReadingFollowError::Refused(refusal) => Self::Refused(refusal),
            fault @ (ReadingFollowError::Read(_) | ReadingFollowError::Pool(_)) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

/// Whether `session_id`, read on `reader`, closed or is being purged, so a follow of it ends at
/// once, as one that heard the close does; this daemon may have started after it closed. Refused
/// `session.notFound` for a session with no directory row; fails when SQLite refuses the read.
fn is_session_ended(
    reader: &Connection,
    session_id: &SessionId,
) -> Result<bool, ReadingFollowError> {
    match read_session_state(reader, session_id)? {
        None => Err(session_not_found(session_id).into()),
        Some(state) => Ok(!is_open(state)),
    }
}

// Whether a session in `state` is open: neither closed nor being purged.
fn is_open(state: SessionState) -> bool {
    match state {
        SessionState::Provisioning | SessionState::Active | SessionState::Archived => true,
        SessionState::Closed | SessionState::PurgeRequested => false,
    }
}

/// The sessions the readings hold readings for: those open now, one set every reading shares, so
/// nothing is held for a session that closed and the set never outgrows the open sessions.
pub struct OpenSessions {
    // Read by every publish, across sessions, so publishes run side by side and only a session's
    // create, close or purge waits for them; each reading orders its own publishes under its own
    // lock.
    held: RwLock<OpenSessionsAndReleases>,
    // Takes a session in at its create and lets it go at its close; dropped with the set.
    _lifetimes: FollowerAttachment,
}

// The open sessions and how each reading lets go of what it holds for one.
#[derive(Default)]
struct OpenSessionsAndReleases {
    open: HashSet<SessionId>,
    changes: Vec<Box<dyn Fn(SessionId) + Send + Sync>>,
    releases: Vec<Box<dyn Fn(SessionId) + Send + Sync>>,
}

/// Why the start's read of the open sessions failed.
#[derive(Debug, thiserror::Error)]
pub enum OpenSessionsReadError {
    /// SQLite refused the read of the sessions.
    #[error("the open sessions could not be read")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
}

impl OpenSessions {
    /// A set holding no session until [`Self::take_in_stored`] or a create `followers` hears, and
    /// letting each go at the close `followers` hears.
    pub fn new(followers: &Arc<SessionEventFollowers>) -> Arc<Self> {
        Arc::new_cyclic(|sessions: &Weak<Self>| {
            let sessions = sessions.clone();
            let lifetimes = followers.follow_all(move |event| {
                let Some(sessions) = sessions.upgrade() else {
                    return Ok(());
                };
                let session_id = event.envelope.session_id();
                let event_type = event.envelope.event_type();
                if event_type == SessionEventType::SessionCreated {
                    sessions.take_in(session_id);
                } else if event_type == SessionEventType::SessionClosed {
                    sessions.close(session_id);
                }
                Ok(())
            });
            Self {
                held: RwLock::default(),
                _lifetimes: lifetimes,
            }
        })
    }

    /// Takes in every session whose row reads open on `pool`: neither closed nor being purged. Run
    /// at the daemon's start before any driver can publish and before anything can create or close
    /// a session, so no open or close is missed or undone. A row whose id does not read is logged
    /// and left out. Fails when SQLite refuses the read.
    pub async fn take_in_stored(
        &self,
        pool: &DatabaseReadPool,
    ) -> Result<(), OpenSessionsReadError> {
        let open = pool
            .read(
                ReadLength::Long,
                |reader| -> Result<_, OpenSessionsReadError> {
                    let mut statement = reader.prepare(&SELECT_OPEN_SESSIONS_SQL)?;
                    let rows = statement
                        .query_map([], |row| text_column(row, 0, |text| SessionId::new(&text)))?;
                    let mut open = Vec::new();
                    for row in rows {
                        match row {
                            Ok(session_id) => open.push(session_id),
                            Err(fault) => tracing::warn!(
                                error = &fault as &(dyn Error + 'static),
                                "a session's stored id does not read, so its readings are not held"
                            ),
                        }
                    }
                    Ok(open)
                },
            )
            .await?;
        write(&self.held).open.extend(open);
        Ok(())
    }

    /// Lets go everything the readings hold for `session_id`, which was purged, as its close
    /// does, and drops any reading published for it afterwards.
    pub fn forget_purged_session(&self, session_id: SessionId) {
        self.close(session_id);
    }

    /// Follows a rebuild that wrote `session_id`'s row back in `state`: an open row takes the
    /// session in, an ended one lets it go as a close does. Called once the rebuild's write
    /// committed, while the rebuild holds the session's appends, so no create or close lands
    /// between the two.
    pub(crate) fn follow_rebuilt_row(&self, session_id: SessionId, state: SessionState) {
        if is_open(state) {
            self.take_in(session_id);
        } else {
            self.close(session_id);
        }
    }

    /// Snapshot the open sessions and follow subsequent changes without a gap. The callback
    /// runs under the set's lock on the writer's pump and must defer work, including reads.
    pub fn follow_lifetimes(
        &self,
        changed: impl Fn(SessionId) + Send + Sync + 'static,
    ) -> Vec<SessionId> {
        let mut held = write(&self.held);
        held.changes.push(Box::new(changed));
        held.open.iter().copied().collect()
    }

    /// Read the current lifetime after a deferred change, including any intervening close.
    pub fn is_open(&self, session_id: SessionId) -> bool {
        read(&self.held).open.contains(&session_id)
    }

    /// Adds `release`, which lets go what one reading holds for a session as it closes; it runs
    /// under the set's lock, on the log writer's pump for a close, so it does only quick work.
    fn register_release(&self, release: impl Fn(SessionId) + Send + Sync + 'static) {
        write(&self.held).releases.push(Box::new(release));
    }

    /// Runs `publish` while `session_id` is open; a close meanwhile waits for it, so its release
    /// drops what it held. `publish` takes no other open-sessions lock.
    fn publish_if_open(&self, session_id: SessionId, publish: impl FnOnce()) {
        let held = read(&self.held);
        if held.open.contains(&session_id) {
            publish();
        }
    }

    /// Attaches a subscriber through `attach` while `session_id` is open, answering what it
    /// attached; for a session not held, or `is_ended` as its row read, `attach` is dropped unrun,
    /// which drops the outlet it holds and ends the stream at once, as a close does for a
    /// subscriber attached before it. The row reads ended before the set lets the session go
    /// while a purge that marked it still runs.
    fn attach_if_open<Attached>(
        &self,
        session_id: SessionId,
        is_ended: bool,
        attach: impl FnOnce() -> Attached,
    ) -> Option<Attached> {
        if is_ended {
            return None;
        }
        let mut attached = None;
        self.publish_if_open(session_id, || attached = Some(attach()));
        attached
    }

    fn take_in(&self, session_id: SessionId) {
        let mut held = write(&self.held);
        if held.open.insert(session_id) {
            for changed in &held.changes {
                changed(session_id);
            }
        }
    }

    // Lets `session_id` go and every reading let go what it holds for it, under the lock every
    // publish shares, so nothing published for it afterwards is held.
    fn close(&self, session_id: SessionId) {
        let mut held = write(&self.held);
        if held.open.remove(&session_id) {
            for changed in &held.changes {
                changed(session_id);
            }
        }
        for release in &held.releases {
            release(session_id);
        }
    }
}

/// The detach of a subscriber `detach` holds, which does nothing for one never attached.
fn detach_if_attached<Detach: FnOnce() + Send>(
    detach: Option<Detach>,
) -> impl FnOnce() + Send + use<Detach> {
    move || {
        if let Some(detach) = detach {
            detach();
        }
    }
}
