//! The status line under each running tool call, as its driver publishes it: the provider's own
//! words for the call's progress, live and keyed per call, never stored. A subscriber follows a
//! whole session and reads each held line at once, then each call's newest after a change, at
//! most one a second per call; a closed call's line is cleared with a `null`, and a session's
//! lines go once the session is no longer open, one published after that dropped.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::tool_call_status::{
    TOOL_CALL_STATUS_MAX_LEN, ToolCallStatusKey, ToolCallStatusUpdate,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::stream::latest_value::{
    KeyedLatestValueOutlet, KeyedLatestValueOutlets, LatestValueOutletId,
};
use sidekicks_provider::port::tool_call_status_publisher::ToolCallStatusPublisher;
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use tokio::runtime::Handle;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;

use super::{OpenSessions, ReadingFollowError, is_session_ended};

// A provider can report several times a second, and the line needs at most one update a second.
const STATUS_SEND_INTERVAL: Duration = Duration::from_secs(1);

type ToolCallStatus = FreeFormText<TOOL_CALL_STATUS_MAX_LEN>;

/// Each running tool call's newest status line and each session's subscribers: the status lines'
/// intake that the daemon registers for the drivers.
pub struct ToolCallStatuses {
    pool: Arc<DatabaseReadPool>,
    held: Arc<HeldStatuses>,
    open_sessions: Arc<OpenSessions>,
}

// Each session's statuses behind one lock, and the runtime a held-back line's send is timed on.
struct HeldStatuses {
    runtime: Handle,
    sessions: Mutex<StatusesBySession>,
}

// Each session's entry, every entry and armed send stamped from one counter, so a detach or a
// send that outlived what it was armed for never reaches what is held after it.
struct StatusesBySession {
    next_stamp: u64,
    by_session: HashMap<SessionId, SessionStatuses>,
}

// One session's lines and subscribers; kept while it holds either.
struct SessionStatuses {
    stamp: u64,
    by_call: HashMap<ToolCallStatusKey, HeldStatus>,
    outlets: KeyedLatestValueOutlets<ToolCallStatusKey, ToolCallStatusUpdate>,
}

// One call's newest line, when a line was last sent, and the send held back to the second's end.
struct HeldStatus {
    newest: ToolCallStatus,
    last_sent: Instant,
    held_back_send: Option<HeldBackSend>,
}

// A send armed for the end of the current second; dropping it aborts the send.
struct HeldBackSend {
    stamp: u64,
    task: AbortOnDropHandle<()>,
}

impl ToolCallStatuses {
    /// Statuses that hold none until a driver publishes one, reading sessions on `pool`, holding
    /// lines only for the sessions `open_sessions` holds and letting a session's go as it leaves
    /// it. It times a held-back send on the runtime it is built in, so it is built inside the
    /// daemon's runtime.
    pub fn new(pool: Arc<DatabaseReadPool>, open_sessions: &Arc<OpenSessions>) -> Self {
        let held = Arc::new(HeldStatuses {
            runtime: Handle::current(),
            sessions: Mutex::new(StatusesBySession {
                next_stamp: 0,
                by_session: HashMap::new(),
            }),
        });
        let released = Arc::clone(&held);
        open_sessions.register_release(move |session_id| released.release(session_id));
        Self {
            pool,
            held,
            open_sessions: Arc::clone(open_sessions),
        }
    }

    /// Sends each held line of `session_id`'s tool calls through `outlet` at once, then each call's
    /// newer line and its clear, until the answered detach runs or the session closes or is
    /// purged, and ends at once for a session not open. Refused
    /// `session.notFound` for a session this daemon holds no row for, following nothing; fails
    /// when the session cannot be read.
    pub async fn follow(
        &self,
        session_id: SessionId,
        outlet: KeyedLatestValueOutlet<ToolCallStatusKey, ToolCallStatusUpdate>,
    ) -> Result<impl FnOnce() + Send + use<>, ReadingFollowError> {
        let is_ended = self
            .pool
            .read(ReadLength::Short, move |reader| {
                is_session_ended(reader, &session_id)
            })
            .await?;
        let attached = self.open_sessions.attach_if_open(session_id, is_ended, || {
            self.held.attach(session_id, outlet)
        });
        let held = Arc::downgrade(&self.held);
        Ok(move || {
            if let (Some((stamp, id)), Some(held)) = (attached, held.upgrade()) {
                held.detach(session_id, stamp, id);
            }
        })
    }
}

impl ToolCallStatusPublisher for ToolCallStatuses {
    fn publish_tool_call_status(
        &self,
        session_id: SessionId,
        call: ToolCallStatusKey,
        status: ToolCallStatus,
    ) {
        self.open_sessions.publish_if_open(session_id, || {
            self.held.publish(session_id, call, status);
        });
    }

    fn clear_tool_call_status(&self, session_id: SessionId, call: ToolCallStatusKey) {
        self.held.clear(session_id, &call);
    }
}

impl HeldStatuses {
    // Holds `status` as the call's newest line: sent at once when the call sent none in the last
    // second, otherwise sent by one send armed for that second's end.
    fn publish(
        self: &Arc<Self>,
        session_id: SessionId,
        key: ToolCallStatusKey,
        status: ToolCallStatus,
    ) {
        let now = Instant::now();
        let mut sessions = self.lock();
        let StatusesBySession {
            next_stamp,
            by_session,
        } = &mut *sessions;
        let session = by_session
            .entry(session_id)
            .or_insert_with(|| SessionStatuses::new(take_stamp(next_stamp)));
        let Some(held) = session.by_call.get_mut(&key) else {
            session.outlets.send(&key, &update(&key, Some(&status)));
            session.by_call.insert(
                key,
                HeldStatus {
                    newest: status,
                    last_sent: now,
                    held_back_send: None,
                },
            );
            return;
        };
        held.newest = status;
        let send_at = held.last_sent + STATUS_SEND_INTERVAL;
        if now >= send_at {
            // A send armed for this instant would be a second send in one second.
            held.held_back_send = None;
            held.last_sent = now;
            session
                .outlets
                .send(&key, &update(&key, Some(&held.newest)));
        } else if held.held_back_send.is_none() {
            let stamp = take_stamp(next_stamp);
            let statuses = Arc::downgrade(self);
            let task = self.runtime.spawn(async move {
                tokio::time::sleep_until(send_at).await;
                if let Some(statuses) = statuses.upgrade() {
                    statuses.send_held_back(session_id, &key, stamp);
                }
            });
            held.held_back_send = Some(HeldBackSend {
                stamp,
                task: AbortOnDropHandle::new(task),
            });
        }
    }

    // Sends the call's newest line, when the held-back send armed with `stamp` is still the one
    // its call holds; a cleared call or a send replaced since sends nothing.
    fn send_held_back(&self, session_id: SessionId, key: &ToolCallStatusKey, stamp: u64) {
        let mut sessions = self.lock();
        let Some(session) = sessions.by_session.get_mut(&session_id) else {
            return;
        };
        let Some(held) = session.by_call.get_mut(key) else {
            return;
        };
        if held
            .held_back_send
            .as_ref()
            .is_none_or(|send| send.stamp != stamp)
        {
            return;
        }
        if let Some(send) = held.held_back_send.take() {
            // This very task runs the send, so it is let go rather than aborted.
            drop(send.task.detach());
        }
        held.last_sent = Instant::now();
        session.outlets.send(key, &update(key, Some(&held.newest)));
    }

    // Removes the call's line, which aborts its held-back send, and sends its clear at once; a
    // call holding no line changes nothing.
    fn clear(&self, session_id: SessionId, key: &ToolCallStatusKey) {
        let released = {
            let mut sessions = self.lock();
            let Some(session) = sessions.by_session.get_mut(&session_id) else {
                return;
            };
            let Some(held) = session.by_call.remove(key) else {
                return;
            };
            session.outlets.send(key, &update(key, None));
            let emptied = session
                .is_empty()
                .then(|| sessions.by_session.remove(&session_id));
            (held, emptied)
        };
        drop(released);
    }

    // Attaches `outlet` to `session_id`'s entry, made if absent, after sending it each held line,
    // and answers the entry's stamp and the outlet's id its detach takes.
    fn attach(
        &self,
        session_id: SessionId,
        outlet: KeyedLatestValueOutlet<ToolCallStatusKey, ToolCallStatusUpdate>,
    ) -> (u64, LatestValueOutletId) {
        let mut sessions = self.lock();
        let StatusesBySession {
            next_stamp,
            by_session,
        } = &mut *sessions;
        let session = by_session
            .entry(session_id)
            .or_insert_with(|| SessionStatuses::new(take_stamp(next_stamp)));
        for (key, held) in &session.by_call {
            let mut replay = update(key, Some(&held.newest));
            replay.is_replay = true;
            outlet.send(key.clone(), replay);
        }
        (session.stamp, session.outlets.attach(outlet))
    }

    // Removes the subscriber `id` of `session_id`'s entry stamped `stamp`, and the entry once it
    // holds neither a line nor a subscriber.
    fn detach(&self, session_id: SessionId, stamp: u64, id: LatestValueOutletId) {
        let released = {
            let mut sessions = self.lock();
            let Some(session) = sessions.by_session.get_mut(&session_id) else {
                return;
            };
            if session.stamp != stamp {
                return;
            }
            session.outlets.detach(id);
            session
                .is_empty()
                .then(|| sessions.by_session.remove(&session_id))
        };
        drop(released);
    }

    // Drops `session_id`'s lines, held-back sends and subscribers, whose streams then finish.
    fn release(&self, session_id: SessionId) {
        let released = self.lock().by_session.remove(&session_id);
        // Outside the lock: each dropped outlet wakes its feed.
        drop(released);
    }

    fn lock(&self) -> MutexGuard<'_, StatusesBySession> {
        // Every change keeps each session's statuses whole.
        lock(&self.sessions)
    }
}

impl SessionStatuses {
    fn new(stamp: u64) -> Self {
        Self {
            stamp,
            by_call: HashMap::new(),
            outlets: KeyedLatestValueOutlets::default(),
        }
    }

    fn is_empty(&self) -> bool {
        self.by_call.is_empty() && self.outlets.is_empty()
    }
}

fn take_stamp(next_stamp: &mut u64) -> u64 {
    let stamp = *next_stamp;
    *next_stamp += 1;
    stamp
}

fn update(key: &ToolCallStatusKey, status: Option<&ToolCallStatus>) -> ToolCallStatusUpdate {
    ToolCallStatusUpdate {
        call: key.clone(),
        is_replay: false,
        status: status.cloned(),
    }
}

#[cfg(test)]
mod tests {
    use sidekicks_contracts::provider::tool_call::ToolCallId;
    use sidekicks_contracts::run::id::RunId;
    use sidekicks_ipc::registry::HandlerError;
    use sidekicks_ipc::stream::latest_value::KeyedLatestValueFeed;
    use sidekicks_store::database::schema::session_directory::insert_session_row;
    use sidekicks_store::database::writer::test_file::{
        TestDatabase, test_run_id, test_session_id,
    };
    use sidekicks_store::events::log_service::test_fixture::{TestLog, open_log};
    use tokio::time::timeout;

    use super::*;
    use crate::questions::schema::schema_parts;
    use crate::readings::READINGS_STATEMENT_CAPACITY;

    type StatusFeed = KeyedLatestValueFeed<ToolCallStatusKey, ToolCallStatusUpdate, BoxedDetach>;
    type BoxedDetach = Box<dyn FnOnce() + Send>;

    struct Fixture {
        statuses: Arc<ToolCallStatuses>,
        session_id: SessionId,
        // Keeps the database and its log open for the test.
        _database: TestDatabase,
        _log: TestLog,
    }

    async fn fixture() -> Fixture {
        let database = TestDatabase::new(schema_parts());
        let session_id = test_session_id();
        let log = open_log(&database, None).await;
        insert_session_row(&database.reader(), session_id.text().as_str(), None, None);
        let pool = Arc::new(DatabaseReadPool::new(
            database.path(),
            READINGS_STATEMENT_CAPACITY,
        ));
        let open_sessions = OpenSessions::new(&log.followers);
        open_sessions
            .take_in_stored(&pool)
            .await
            .expect("the open sessions read");
        Fixture {
            statuses: Arc::new(ToolCallStatuses::new(pool, &open_sessions)),
            session_id,
            _database: database,
            _log: log,
        }
    }

    async fn open_feed(statuses: &Arc<ToolCallStatuses>, session_id: SessionId) -> StatusFeed {
        let statuses = Arc::clone(statuses);
        KeyedLatestValueFeed::open(|outlet| async move {
            let detach: BoxedDetach = Box::new(
                statuses
                    .follow(session_id, outlet)
                    .await
                    .map_err(HandlerError::from)?,
            );
            Ok(detach)
        })
        .await
        .expect("the follow opens")
    }

    async fn read(feed: &mut StatusFeed) -> ToolCallStatusUpdate {
        timeout(Duration::from_secs(5), feed.recv())
            .await
            .expect("a status arrives")
            .expect("the feed never fails")
            .expect("the feed stays open")
    }

    fn call(run_id: RunId, id: &str) -> ToolCallStatusKey {
        ToolCallStatusKey {
            run_id,
            tool_call_id: ToolCallId::new(id.to_owned()).expect("a short id"),
            task_id: FreeFormText::new("task".to_owned()).expect("a short id"),
            opening_server: None,
            opening_tool_name: None,
        }
    }

    fn line(text: &str) -> ToolCallStatus {
        FreeFormText::new(text.to_owned()).expect("a short line")
    }

    fn sent(run_id: RunId, id: &str, text: Option<&str>) -> ToolCallStatusUpdate {
        ToolCallStatusUpdate {
            call: call(run_id, id),
            is_replay: false,
            status: text.map(line),
        }
    }

    // Catches a send armed before a call's clear that still sends once the call publishes again:
    // with the clear's abort and the send's stamp check both removed, the send armed for the old
    // second's end sends `d` then, 700 ms early.
    #[tokio::test(start_paused = true)]
    async fn a_send_armed_before_a_clear_never_sends_a_line_published_after_it() {
        let fixture = fixture().await;
        let (statuses, session_id) = (&fixture.statuses, fixture.session_id);
        let run_id = test_run_id();
        let mut feed = open_feed(statuses, session_id).await;
        let start = Instant::now();
        statuses.publish_tool_call_status(session_id, call(run_id, "k1"), line("a"));
        assert_eq!(read(&mut feed).await, sent(run_id, "k1", Some("a")));

        tokio::time::advance(Duration::from_millis(500)).await;
        statuses.publish_tool_call_status(session_id, call(run_id, "k1"), line("b"));
        tokio::time::advance(Duration::from_millis(100)).await;
        statuses.clear_tool_call_status(session_id, call(run_id, "k1"));
        assert_eq!(read(&mut feed).await, sent(run_id, "k1", None));

        tokio::time::advance(Duration::from_millis(100)).await;
        statuses.publish_tool_call_status(session_id, call(run_id, "k1"), line("c"));
        assert_eq!(read(&mut feed).await, sent(run_id, "k1", Some("c")));
        assert_eq!(Instant::now(), start + Duration::from_millis(700));

        tokio::time::advance(Duration::from_millis(100)).await;
        statuses.publish_tool_call_status(session_id, call(run_id, "k1"), line("d"));
        assert_eq!(read(&mut feed).await, sent(run_id, "k1", Some("d")));
        assert_eq!(Instant::now(), start + Duration::from_millis(1_700));
    }
}
