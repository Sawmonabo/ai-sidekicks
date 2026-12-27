//! Which session each conversation on one Codex service belongs to. Every frame and server request
//! a service sends names its thread, so this is where a shared service's traffic is told apart: a
//! session's own thread, and every child thread a helper opened beneath it. A frame can name a
//! thread before it is registered: a start's or a fork's ahead of its reply, a spawned helper's
//! ahead of the spawn item. Such frames are held, within a frame count, a byte bound and a
//! timeout, until it is; a held frame no registration took is reported at its deadline. A
//! released thread is remembered with the session it ran for, so its last exported records still
//! reach that session. A throwaway conversation of the driver's own, which no session holds, has
//! its frames dropped until Codex closes it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::value::RawValue;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::app_server_protocol::{
    THREAD_CLOSED_METHOD, THREAD_STARTED_METHOD, THREAD_STATUS_CHANGED_METHOD,
};
use crate::session::inbound::CodexNotification;
use crate::transport::connection::CodexAppServerConnection;

mod copy;

/// Lifecycle broadcasts every connection sees for every conversation on the service, the person's
/// own, a throwaway title conversation and one a stopped daemon left loaded on a joined service
/// among them; held only while a claim is open, and never a fault when no session holds the
/// conversation: a session that takes one back reads where it stands from Codex's resume reply.
const CODEX_UNHELD_THREAD_BROADCASTS: [&str; 3] = [
    THREAD_STARTED_METHOD,
    THREAD_CLOSED_METHOD,
    THREAD_STATUS_CHANGED_METHOD,
];

/// How many released threads one service remembers; past it the oldest is forgotten and logged.
/// A thread's last exported record follows its release within one log batch interval.
const RELEASED_THREADS_KEPT: usize = 64;

/// How many of the driver's own throwaway conversations one service remembers; past it the oldest
/// is forgotten, its later frames then held and reported as any unclaimed frame.
const OWN_THREADS_KEPT: usize = 64;

/// The most the hold keeps of its frames' params, in bytes, the oldest pushed out past it: one
/// `item/completed` can carry a command's whole output.
pub(crate) const CODEX_HELD_FRAME_MAX_BYTES: usize = 4 * 1024 * 1024;

/// A frame the service sent naming a thread no session has registered yet.
#[derive(Clone, Debug)]
pub(crate) struct CodexHeldThreadFrame {
    /// The notification, including any payer evidence from its place on the socket.
    pub(crate) notification: CodexNotification,
    /// The thread the frame names.
    pub(crate) thread_id: String,
}

// A thread the service released and the session it was bound to.
struct CodexReleasedThread {
    thread: String,
    session: SessionId,
}

/// The admitted names and lifetime of one read-only copy.
pub(crate) struct CopyHook {
    /// The gate closes when the copy is released.
    pub(crate) owner: Arc<CancellationToken>,
    /// Tool spellings used to build this gate.
    pub(crate) collaboration: crate::hooks::collaboration::CollaborationTools,
}

// Routing starts at registration. The command gate opens only after Codex
// confirms the hook on the copy, and expires with this particular registration.
struct SideQuestionThread {
    collaboration: crate::hooks::collaboration::CollaborationTools,
    openings: Vec<copy::Opening>,
    owner: Arc<CancellationToken>,
    primary: Weak<CodexAppServerConnection>,
}

/// Where a frame naming a thread goes, settled under one lock of the index.
pub(crate) enum CodexThreadFrameRoute {
    /// The thread is registered: the frame goes to this session.
    Session(SessionId, CodexHeldThreadFrame),
    /// The frame is held, and the bounds pushed out these older frames, oldest first.
    Held(Vec<CodexHeldThreadFrame>),
}

/// Where the held frames no registration took within the timeout go: the supervisor reports each
/// as unrouted. It is called only with a non-empty list, and never under the index's lock.
pub(crate) type UnclaimedThreadFrameReport = Arc<dyn Fn(Vec<CodexHeldThreadFrame>) + Send + Sync>;

/// The thread-to-session index of one service, and the bounded, timed hold for frames that name a
/// thread not registered yet: a start's or a fork's in flight, whose `thread/started` can come
/// before its reply, or a spawned helper's, whose frames can come before the spawn item. It keeps
/// no lock of its own: the supervisor owns the `Mutex` around it.
pub(crate) struct CodexServiceThreads {
    max_held_frames: usize,
    max_held_bytes: usize,
    held_frame_timeout: Duration,
    report_unclaimed: UnclaimedThreadFrameReport,
    session_by_thread: BTreeMap<String, SessionId>,
    side_question_threads: BTreeMap<String, SideQuestionThread>,
    /// The threads this service released, oldest first, each once.
    released: VecDeque<CodexReleasedThread>,
    /// The driver's own throwaway conversations not yet closed, oldest first, each once.
    own_threads: VecDeque<String>,
    /// The held frames in arrival order, each with when it arrived.
    held_frames: VecDeque<(Instant, CodexHeldThreadFrame)>,
    /// The bytes of the held frames' params.
    held_bytes: usize,
    claims_in_flight: usize,
    /// Each open claim of a session's own `thread/start`, with the config warnings Codex sent
    /// while it was in flight.
    starts: Vec<CodexThreadStart>,
    /// Held by the session start in flight on the service's connection until its reply, so the
    /// next start is sent only then.
    start_gate: Arc<AsyncMutex<()>>,
    /// When the oldest held frame falls due, `None` while nothing is held or a claim is open.
    expiry: watch::Sender<Option<Instant>>,
    /// Bumped at every registration, so a reader waiting on a thread's owner wakes to look again.
    registrations: watch::Sender<u64>,
}

/// An open claim on one service's thread index, closed when dropped. Dropping the last open claim
/// reports the frames held past the timeout; it locks the index, so it is never dropped while
/// that lock is held.
#[must_use = "the claim closes as soon as it is dropped"]
pub(crate) struct ThreadClaim {
    threads: Arc<Mutex<CodexServiceThreads>>,
    report_unclaimed: UnclaimedThreadFrameReport,
    starting_session: Option<SessionId>,
    start_gate: Arc<AsyncMutex<()>>,
}

// A session's own `thread/start` and the config warnings of its reading, which Codex sends on the
// starting connection alone, naming no conversation, before its reply and the session's attach.
struct CodexThreadStart {
    session_id: SessionId,
    // Whether the start is sent and not answered yet: only then is a warning its own, since an
    // earlier one is still the reading Codex sends at `initialize`, and a later one another's.
    is_in_flight: bool,
    warnings: Vec<Box<RawValue>>,
}

impl CodexServiceThreads {
    /// An empty index whose hold keeps at most `max_held_frames` and `max_held_bytes` of params,
    /// the oldest pushed out past either, each for `held_frame_timeout` while no claim is open,
    /// and reports the frames it let expire through `report_unclaimed`.
    pub(crate) fn new(
        max_held_frames: usize,
        max_held_bytes: usize,
        held_frame_timeout: Duration,
        report_unclaimed: UnclaimedThreadFrameReport,
    ) -> Self {
        Self {
            max_held_frames,
            max_held_bytes,
            held_frame_timeout,
            report_unclaimed,
            session_by_thread: BTreeMap::new(),
            side_question_threads: BTreeMap::new(),
            released: VecDeque::new(),
            own_threads: VecDeque::new(),
            held_frames: VecDeque::new(),
            held_bytes: 0,
            claims_in_flight: 0,
            starts: Vec::new(),
            start_gate: Arc::new(AsyncMutex::new(())),
            expiry: watch::Sender::new(None),
            registrations: watch::Sender::new(0),
        }
    }

    /// When the oldest held frame falls due, as it changes: the timer that reports it watches this,
    /// so a held frame is reported at its deadline, never later.
    pub(crate) fn watch_expiry(&self) -> watch::Receiver<Option<Instant>> {
        self.expiry.subscribe()
    }

    /// Changes at every registration, for a reader waiting on a thread no session holds yet.
    pub(crate) fn watch_registrations(&self) -> watch::Receiver<u64> {
        self.registrations.subscribe()
    }

    // Sets when the oldest held frame falls due; none falls due while a claim is open.
    fn rearm_expiry(&self) {
        let deadline = self
            .held_frames
            .front()
            .filter(|_| self.claims_in_flight == 0)
            .map(|(arrived_at, _)| *arrived_at + self.held_frame_timeout);
        self.expiry.send_if_modified(|due| {
            let is_changed = *due != deadline;
            *due = deadline;
            is_changed
        });
    }

    /// Marks `thread_id` as a throwaway conversation of the driver's own, which no session holds:
    /// the frames held for it are dropped, and so is each later one until its `thread/closed`.
    pub(crate) fn mark_own(&mut self, thread_id: String) {
        let held = self.held_frames.len();
        self.held_frames
            .retain(|(_, frame)| frame.thread_id != thread_id);
        if self.held_frames.len() != held {
            self.held_bytes = self
                .held_frames
                .iter()
                .map(|(_, frame)| frame.notification.params.get().len())
                .sum();
            self.rearm_expiry();
        }
        if self.own_threads.len() >= OWN_THREADS_KEPT {
            self.own_threads.pop_front();
        }
        self.own_threads.push_back(thread_id);
    }

    /// Whether a frame of `method` naming `thread_id` is one of the driver's own conversations',
    /// which goes nowhere; its `thread/closed` forgets the conversation.
    pub(crate) fn take_own_frame(&mut self, method: &str, thread_id: &str) -> bool {
        let Some(position) = self.own_threads.iter().position(|own| own == thread_id) else {
            return false;
        };
        if method == THREAD_CLOSED_METHOD {
            self.own_threads.remove(position);
        }
        true
    }

    /// The session a thread belongs to, or `None` for one no session on this service holds.
    pub(crate) fn session_for(&self, thread_id: &str) -> Option<&SessionId> {
        self.session_by_thread.get(thread_id)
    }

    /// Whether `thread_id` is a side question's read-only copy, which asks the person nothing.
    pub(crate) fn is_side_question(&self, thread_id: &str) -> bool {
        self.side_question_threads.contains_key(thread_id)
    }

    /// Marks the registered `thread_id` as a side question's copy until it is released.
    pub(super) fn mark_side_question(&mut self, thread_id: String, owner: Arc<CancellationToken>) {
        self.side_question_threads.insert(
            thread_id,
            SideQuestionThread {
                collaboration: Default::default(),
                openings: Vec::new(),
                owner,
                primary: Weak::new(),
            },
        );
    }

    /// Publish the confirmed copy gate only on the original registration.
    pub(super) fn confirm_copy_hook(
        &mut self,
        thread: &str,
        owner: &Arc<CancellationToken>,
        primary: &Arc<CodexAppServerConnection>,
        collaboration: crate::hooks::collaboration::CollaborationTools,
    ) {
        if let Some(copy) = self.side_question_threads.get_mut(thread)
            && Arc::ptr_eq(&copy.owner, owner)
        {
            copy.primary = Arc::downgrade(primary);
            copy.collaboration = collaboration;
        }
    }

    /// Only the service connection the copy started on can answer its command hook.
    pub(super) fn copy_hook(
        &self,
        thread: &str,
        primary: &Arc<CodexAppServerConnection>,
    ) -> Option<CopyHook> {
        let copy = self.side_question_threads.get(thread)?;
        (std::ptr::eq(copy.primary.as_ptr(), Arc::as_ptr(primary)) && !copy.owner.is_cancelled())
            .then(|| CopyHook {
                owner: Arc::clone(&copy.owner),
                collaboration: copy.collaboration.clone(),
            })
    }

    /// A delayed release cannot withdraw a later copy or an ordinary conversation.
    pub(super) fn is_copy_owner(
        &self,
        thread: &str,
        owner: Option<&Arc<CancellationToken>>,
    ) -> bool {
        match (self.side_question_threads.get(thread), owner) {
            (Some(copy), Some(owner)) => Arc::ptr_eq(&copy.owner, owner),
            (None, None) => true,
            _ => false,
        }
    }

    /// Every session holding a conversation on this service, each once.
    pub(crate) fn sessions(&self) -> Vec<SessionId> {
        self.session_by_thread
            .values()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .copied()
            .collect()
    }

    /// Keeps a config warning for the session's own `thread/start` in flight, each warning once;
    /// answers whether one was, so the warning is that start's and not the service's.
    pub(crate) fn record_start_warning(&mut self, params: &RawValue) -> bool {
        let mut is_kept = false;
        for start in self.starts.iter_mut().filter(|start| start.is_in_flight) {
            is_kept = true;
            if !start.warnings.iter().any(|kept| kept.get() == params.get()) {
                start.warnings.push(params.to_owned());
            }
        }
        is_kept
    }

    /// Takes the config warnings kept for `session_id`'s own starts, in arrival order.
    pub(crate) fn take_start_warnings(&mut self, session_id: SessionId) -> Vec<Box<RawValue>> {
        self.starts
            .iter_mut()
            .filter(|start| start.session_id == session_id)
            .flat_map(|start| std::mem::take(&mut start.warnings))
            .collect()
    }

    /// Every thread one session holds here: its own and its helpers'.
    pub(crate) fn threads_of(&self, session_id: &SessionId) -> Vec<String> {
        self.session_by_thread
            .iter()
            .filter(|(_, owner)| *owner == session_id)
            .map(|(thread_id, _)| thread_id.clone())
            .collect()
    }

    /// Records a thread as the session's, and returns the frames held for it, in arrival order,
    /// for the caller to deliver now.
    pub(crate) fn register(
        &mut self,
        thread_id: String,
        session_id: SessionId,
    ) -> Vec<CodexHeldThreadFrame> {
        let mut released = Vec::new();
        for (arrived_at, frame) in std::mem::take(&mut self.held_frames) {
            if frame.thread_id == thread_id {
                self.held_bytes -= frame.notification.params.get().len();
                released.push(frame);
            } else {
                self.held_frames.push_back((arrived_at, frame));
            }
        }
        self.released.retain(|former| former.thread != thread_id);
        self.session_by_thread.insert(thread_id, session_id);
        self.registrations
            .send_modify(|count| *count = count.wrapping_add(1));
        if !released.is_empty() {
            self.rearm_expiry();
        }
        released
    }

    /// Forgets one thread, remembering the session it was bound to until it is registered again;
    /// past the bound the oldest is forgotten and logged. Answers that session where the thread
    /// was a side question's copy.
    pub(crate) fn release(&mut self, thread_id: &str) -> Option<SessionId> {
        let copy = self.side_question_threads.remove(thread_id);
        if let Some(copy) = &copy {
            copy.owner.cancel();
        }
        let session_id = self.session_by_thread.remove(thread_id)?;
        self.released.retain(|former| former.thread != thread_id);
        if self.released.len() >= RELEASED_THREADS_KEPT
            && let Some(forgotten) = self.released.pop_front()
        {
            tracing::info!(
                conversation_id = forgotten.thread.as_str(),
                "a codex service keeps too many released threads; the oldest is forgotten"
            );
        }
        self.released.push_back(CodexReleasedThread {
            thread: thread_id.to_owned(),
            session: session_id,
        });
        copy.map(|_| session_id)
    }

    /// The session `thread_id` was bound to when this service released it, `None` for a thread
    /// this service holds now, never held or forgot.
    pub(crate) fn former_session_for(&self, thread_id: &str) -> Option<SessionId> {
        self.released
            .iter()
            .find(|former| former.thread == thread_id)
            .map(|former| former.session)
    }

    /// Opens a claim for a start or fork whose thread is not known yet, `starting_session` naming
    /// the session whose own `thread/start` it is; while any claim is open no held frame expires.
    /// The claim closes when it is dropped, however its caller ends; the last one to close reports
    /// the frames held past the timeout and keeps the younger. It locks `threads` to open and to
    /// close, so it is never dropped under that lock.
    pub(crate) fn begin_claim(
        threads: &Arc<Mutex<Self>>,
        starting_session: Option<SessionId>,
    ) -> ThreadClaim {
        let (report_unclaimed, start_gate) = {
            let mut index = lock(threads);
            index.claims_in_flight += 1;
            if let Some(session_id) = starting_session {
                index.starts.push(CodexThreadStart {
                    session_id,
                    is_in_flight: false,
                    warnings: Vec::new(),
                });
            }
            index.rearm_expiry();
            (
                Arc::clone(&index.report_unclaimed),
                Arc::clone(&index.start_gate),
            )
        };
        ThreadClaim {
            threads: Arc::clone(threads),
            report_unclaimed,
            starting_session,
            start_gate,
        }
    }

    /// Answers the session that registered the frame's thread, or holds the frame as arriving at
    /// `now`, so no registration can fall between the lookup and the hold.
    pub(crate) fn route_or_hold(
        &mut self,
        frame: CodexHeldThreadFrame,
        now: Instant,
    ) -> CodexThreadFrameRoute {
        match self.session_by_thread.get(&frame.thread_id) {
            Some(session_id) => CodexThreadFrameRoute::Session(*session_id, frame),
            None => CodexThreadFrameRoute::Held(self.hold(frame, now)),
        }
    }

    // Holds a frame for an unregistered thread, as arriving at `now`; a lifecycle broadcast is
    // dropped instead while no claim is open. Answers the oldest held frames the bounds pushed
    // out, oldest first, the frame itself among them when its params alone pass the byte bound.
    fn hold(&mut self, frame: CodexHeldThreadFrame, now: Instant) -> Vec<CodexHeldThreadFrame> {
        if self.claims_in_flight == 0
            && CODEX_UNHELD_THREAD_BROADCASTS.contains(&frame.notification.method.as_str())
        {
            return Vec::new();
        }
        self.held_bytes += frame.notification.params.get().len();
        self.held_frames.push_back((now, frame));
        let mut pushed_out = Vec::new();
        while self.held_frames.len() > self.max_held_frames || self.held_bytes > self.max_held_bytes
        {
            let Some((_, oldest)) = self.held_frames.pop_front() else {
                break;
            };
            self.held_bytes -= oldest.notification.params.get().len();
            pushed_out.push(oldest);
        }
        self.rearm_expiry();
        pushed_out
    }

    /// Reports the frames held past the timeout at `now`, unless a claim is open; the service's
    /// runner calls it when [`Self::watch_expiry`]'s deadline falls due. It locks `threads`, and
    /// reports once that lock is let go.
    pub(crate) fn report_expired(threads: &Arc<Mutex<Self>>, now: Instant) {
        let (expired, report_unclaimed) = {
            let mut index = lock(threads);
            if index.claims_in_flight > 0 {
                return;
            }
            (index.take_expired(now), Arc::clone(&index.report_unclaimed))
        };
        if !expired.is_empty() {
            report_unclaimed(expired);
        }
    }

    // Takes out the frames held for the timeout or longer at `now`, which arrived in order, so they
    // are the oldest, and answers those that are a fault: a lifecycle broadcast no claim took is
    // let go unreported.
    fn take_expired(&mut self, now: Instant) -> Vec<CodexHeldThreadFrame> {
        let timeout = self.held_frame_timeout;
        let mut expired = Vec::new();
        while let Some((_, frame)) = self
            .held_frames
            .pop_front_if(|(arrived_at, _)| now.saturating_duration_since(*arrived_at) >= timeout)
        {
            self.held_bytes -= frame.notification.params.get().len();
            if !CODEX_UNHELD_THREAD_BROADCASTS.contains(&frame.notification.method.as_str()) {
                expired.push(frame);
            }
        }
        self.rearm_expiry();
        expired
    }
}

impl PartialEq for CodexHeldThreadFrame {
    fn eq(&self, other: &Self) -> bool {
        self.notification.method == other.notification.method
            && self.notification.params.get() == other.notification.params.get()
            && self.thread_id == other.thread_id
    }
}

impl ThreadClaim {
    /// Sends the session's own `thread/start` this claim holds through `send` once no other start
    /// on the service waits for its reply, so the config warnings read until the reply are its
    /// alone: Codex sends a start's warnings only on the connection that asked, before the reply.
    /// Called once a reply on the connection proved the reading Codex sends at `initialize` read,
    /// and never under the index's lock.
    pub(crate) async fn send_start<Reply>(&self, send: impl Future<Output = Reply>) -> Reply {
        let _turn = self.start_gate.lock().await;
        self.mark_start(true);
        let reply = send.await;
        self.mark_start(false);
        reply
    }

    // Marks the start this claim holds as in flight, or as answered.
    fn mark_start(&self, is_in_flight: bool) {
        let Some(session_id) = self.starting_session else {
            return;
        };
        let mut index = lock(&self.threads);
        if let Some(start) = index
            .starts
            .iter_mut()
            .find(|start| start.session_id == session_id)
        {
            start.is_in_flight = is_in_flight;
        }
    }

    /// Marks `thread_id`, the conversation the claimed start or fork named, as a throwaway
    /// conversation of the driver's own, so the frames held for it and each later one until its
    /// close go nowhere, then closes the claim.
    pub(crate) fn mark_own(self, thread_id: String) {
        lock(&self.threads).mark_own(thread_id);
    }
}

impl Drop for ThreadClaim {
    fn drop(&mut self) {
        let expired = {
            let mut index = lock(&self.threads);
            index.claims_in_flight -= 1;
            // A start that ended before its session attached takes its warnings with it.
            if let Some(session_id) = self.starting_session
                && let Some(position) = index
                    .starts
                    .iter()
                    .position(|start| start.session_id == session_id)
            {
                index.starts.swap_remove(position);
            }
            if index.claims_in_flight > 0 {
                return;
            }
            // Takes the expired frames and arms the younger ones' deadline.
            index.take_expired(Instant::now())
        };
        // Called after the lock is let go, since the report may reach the index again.
        if !expired.is_empty() {
            (self.report_unclaimed)(expired);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::value::RawValue;
    use sidekicks_provider::driver::test_registry::new_session_id;
    use tokio::time::Instant;

    use super::{CodexHeldThreadFrame, CodexNotification, CodexServiceThreads};

    const TIMEOUT: Duration = Duration::from_secs(5);

    type Reports = Arc<Mutex<Vec<Vec<CodexHeldThreadFrame>>>>;

    fn frame(method: &str, thread_id: &str) -> CodexHeldThreadFrame {
        CodexHeldThreadFrame {
            notification: CodexNotification::without_limit(
                method.to_owned(),
                RawValue::from_string(format!(r#"{{"threadId":"{thread_id}"}}"#))
                    .expect("the params are JSON"),
            ),
            thread_id: thread_id.to_owned(),
        }
    }

    // An index holding at most `max_held_frames` and `max_held_bytes` for `TIMEOUT`, and what it
    // reported.
    fn index_within(
        max_held_frames: usize,
        max_held_bytes: usize,
    ) -> (Arc<Mutex<CodexServiceThreads>>, Reports) {
        let reports: Reports = Arc::default();
        let recorded = Arc::clone(&reports);
        let threads = Arc::new(Mutex::new(CodexServiceThreads::new(
            max_held_frames,
            max_held_bytes,
            TIMEOUT,
            Arc::new(move |frames| recorded.lock().unwrap().push(frames)),
        )));
        (threads, reports)
    }

    // A frame whose params pass the byte bound pushes out as many of the oldest as it takes, and
    // one larger than the bound alone pushes out itself. Killed by a bound on the count alone
    // (nothing pushed out) and by the bytes of a frame let go left counted (the third frame pushes
    // out the second as well).
    #[tokio::test(start_paused = true)]
    async fn the_hold_keeps_its_frames_within_its_byte_bound() {
        let one_frame = frame("turn/started", "helper-a")
            .notification
            .params
            .get()
            .len();
        let (threads, _reports) = index_within(8, 2 * one_frame);
        let hold = |method: &str, thread_id: &str| {
            threads
                .lock()
                .unwrap()
                .hold(frame(method, thread_id), Instant::now())
        };

        assert_eq!(hold("turn/started", "helper-a"), vec![]);
        assert_eq!(hold("turn/started", "helper-b"), vec![]);
        assert_eq!(
            hold("turn/started", "helper-c"),
            vec![frame("turn/started", "helper-a")]
        );
        assert_eq!(
            threads
                .lock()
                .unwrap()
                .register("helper-b".to_owned(), new_session_id()),
            vec![frame("turn/started", "helper-b")]
        );
        assert_eq!(hold("turn/started", "helper-d"), vec![]);

        let mut oversized = frame("turn/started", "helper-e");
        oversized.notification.params = RawValue::from_string(format!(
            r#"{{"threadId":"helper-e","pad":"{}"}}"#,
            "x".repeat(2 * one_frame)
        ))
        .expect("the params are JSON");
        let pushed_out = threads
            .lock()
            .unwrap()
            .hold(oversized.clone(), Instant::now());
        assert_eq!(
            pushed_out,
            vec![
                frame("turn/started", "helper-c"),
                frame("turn/started", "helper-d"),
                oversized
            ]
        );
    }
}
