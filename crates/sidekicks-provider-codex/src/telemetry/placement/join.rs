//! Original ownership of an exporting launch's requests. A turn can identify a
//! run only on its own thread. Timing alone never attaches a different thread.

use std::collections::{HashMap, VecDeque};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::bounded_queue::remember;

use super::PLACEMENTS_KEPT;
use crate::thread::ancestry::CodexInternalThread;

/// Keep these earlier turns in addition to the last turn of every session on the launch.
const ENDED_TURNS_KEPT: usize = 64;

/// Where a turn began. Its payer and binding can change before its rollout is read.
#[derive(Clone)]
pub(crate) struct CodexSessionTurn {
    /// The session that received the turn start.
    pub(crate) session_id: SessionId,
    /// The Codex conversation in which the turn ID has meaning.
    pub(crate) thread_id: String,
    /// The provider turn used to join late usage records.
    pub(crate) turn_id: String,
    /// The run binding or the session binding observed at the start, if available.
    pub(crate) binding_id: Option<RuntimeBindingId>,
    /// The account attached to the session when the turn started.
    pub(crate) account: ProviderAccountId,
    /// When the start was observed, in Unix milliseconds.
    pub(crate) started_at_ms: u64,
    /// When the turn ended or the next one began, in Unix milliseconds.
    pub(crate) ended_at_ms: Option<u64>,
    /// Whether automatic memory was enabled, if the thread settings established it.
    pub(crate) memory: Option<bool>,
}

/// This history lives with the authenticated launch, including its final admitted export.
#[derive(Default)]
pub(crate) struct CodexJoinTargets {
    live: HashMap<String, CodexSessionTurn>,
    last: HashMap<SessionId, CodexSessionTurn>,
    earlier: VecDeque<CodexSessionTurn>,
    helpers: VecDeque<(String, SessionId)>,
    workers: VecDeque<(String, CodexInternalThread)>,
}

impl CodexJoinTargets {
    /// Register a new turn once and close any predecessor on this thread.
    pub(crate) fn turn_started(&mut self, turn: CodexSessionTurn) {
        if self.exact(&turn.thread_id, &turn.turn_id).is_some() {
            return;
        }
        let started = turn.started_at_ms;
        if let Some(previous) = self.live.insert(turn.thread_id.clone(), turn) {
            self.finish(previous, started);
        }
    }

    fn finish(&mut self, mut turn: CodexSessionTurn, at_ms: u64) {
        turn.ended_at_ms = Some(at_ms);
        if let Some(previous) = self.last.insert(turn.session_id, turn) {
            remember(&mut self.earlier, previous, ENDED_TURNS_KEPT);
        }
    }

    /// Close only the matching live session, thread and turn. Return whether it closed.
    pub(crate) fn turn_ended(
        &mut self,
        session_id: SessionId,
        thread: &str,
        turn_id: &str,
        at_ms: u64,
    ) -> bool {
        if self
            .live
            .get(thread)
            .is_some_and(|turn| turn.turn_id == turn_id && turn.session_id == session_id)
            && let Some(turn) = self.live.remove(thread)
        {
            self.finish(turn, at_ms);
            return true;
        }
        false
    }

    /// Visit live turns, the last ended turn per session and the retained earlier turns.
    pub(crate) fn turns(&self) -> impl Iterator<Item = &CodexSessionTurn> {
        self.live
            .values()
            .chain(self.last.values())
            .chain(self.earlier.iter().rev())
    }

    /// A provider turn is scoped to its original thread.
    pub(crate) fn exact(&self, thread: &str, id: &str) -> Option<&CodexSessionTurn> {
        self.turns()
            .find(|turn| turn.thread_id == thread && turn.turn_id == id)
    }

    /// Positive ancestry survives a service release. A worker's explicit source
    /// rules out any helper placement, including during final queue draining.
    pub(crate) fn helper(&mut self, thread: &str, session: SessionId) {
        if !self
            .helpers
            .iter()
            .any(|(id, owner)| id == thread && *owner == session)
        {
            remember(
                &mut self.helpers,
                (thread.to_owned(), session),
                PLACEMENTS_KEPT,
            );
        }
    }

    /// Keep the latest internal worker classification reported for this thread.
    pub(crate) fn worker(&mut self, thread: &str, worker: CodexInternalThread) {
        self.workers.retain(|(id, _)| id != thread);
        remember(
            &mut self.workers,
            (thread.to_owned(), worker),
            PLACEMENTS_KEPT,
        );
    }

    /// Look up retained worker evidence after the thread or its service has ended.
    pub(crate) fn source(&self, thread: &str) -> Option<CodexInternalThread> {
        self.workers
            .iter()
            .find(|(id, _)| id == thread)
            .map(|(_, source)| source.clone())
    }

    /// Identify the session independently of when the export arrived. Refuse a
    /// conflicting assignment, even if only one of the sessions is still open.
    pub(crate) fn session(&self, thread: &str) -> Option<SessionId> {
        let mut matches = self
            .turns()
            .filter(|turn| turn.thread_id == thread)
            .map(|turn| turn.session_id)
            .chain(
                self.helpers
                    .iter()
                    .filter(|(id, _)| id == thread)
                    .map(|(_, session)| *session),
            );
        let first = matches.next()?;
        matches.all(|session| session == first).then_some(first)
    }

    /// Only use a timestamp to identify the run inside a proven session thread.
    pub(crate) fn at(&self, thread: &str, at_ms: u64) -> Option<&CodexSessionTurn> {
        let mut matches = self.turns().filter(|turn| {
            turn.thread_id == thread
                && at_ms > 0
                && turn.started_at_ms <= at_ms
                && turn.ended_at_ms.is_none_or(|end| end >= at_ms)
        });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }
}
