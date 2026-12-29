//! Which turn is live on each thread of a session's stream, when it began, and whether it made a
//! model request; and each thread's turn that settled last, which a reading released after its
//! completion still marks.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_provider::lenient_json::read_lenient;
use sidekicks_provider::usage_delta_accountant::MeteredUsageDelta;
use tokio::time::Instant;

use crate::app_server_protocol::{TURN_COMPLETED_METHOD, TURN_STARTED_METHOD};
use crate::transport::connection::read_codex_object;

/// The most threads whose last settled turn is kept, so a helper thread that settles and never
/// starts again is let go; past it the one that began longest ago goes, its late reading the least
/// likely still to come.
const SETTLED_TURNS_KEPT: usize = 64;

/// The members of a frame a turn id is read from.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnFrame {
    /// The thread the frame is on.
    pub(crate) thread_id: Option<String>,
    /// The turn a `turn/started` or `turn/completed` carries.
    pub(crate) turn: Option<FrameTurn>,
}

/// The turn a turn frame carries.
#[derive(Deserialize)]
pub(crate) struct FrameTurn {
    /// The turn's id.
    pub(crate) id: Option<String>,
    /// The native start in Unix seconds. A missing or invalid time leaves the turn usable.
    #[serde(default, rename = "startedAt", deserialize_with = "read_lenient")]
    pub(crate) started_at: Option<u64>,
}

/// The live turn of each thread a session's stream carries, and the turn each settled last.
#[derive(Default)]
pub(crate) struct CodexThreadTurns {
    live: HashMap<String, CodexLiveTurn>,
    // Until the thread's next turn starts or its thread is let go, at most `SETTLED_TURNS_KEPT`.
    last_settled: HashMap<String, CodexLastSettledTurn>,
}

// One thread's live turn: its id, when it began, and whether it made a model request.
struct CodexLiveTurn {
    turn_id: String,
    started_at: Instant,
    made_request: bool,
}

// A thread's turn that settled last, and whether its settle was handed to the export status.
struct CodexLastSettledTurn {
    turn_id: String,
    started_at: Instant,
    made_request: bool,
    is_handed_off: bool,
}

/// A turn that settled: its thread and id, when it began, and whether it made a model request.
pub(crate) struct CodexSettledTurn {
    /// The thread it ran on.
    pub(crate) thread_id: String,
    /// Its id.
    pub(crate) turn_id: String,
    /// When its `turn/started` arrived.
    pub(crate) started_at: Instant,
    /// Whether a usage reading metered a request during it.
    pub(crate) made_request: bool,
}

impl CodexThreadTurns {
    /// Reads a frame arriving at `now`: a `turn/started` naming a thread and a turn opens that
    /// thread's live turn, in place of any that never settled; a `turn/completed` naming the
    /// thread's live turn answers it settled. Any other frame answers `None`.
    pub(crate) fn observe(
        &mut self,
        method: &str,
        params: &RawValue,
        now: Instant,
    ) -> Option<CodexSettledTurn> {
        let is_start = match method {
            TURN_STARTED_METHOD => true,
            TURN_COMPLETED_METHOD => false,
            _ => return None,
        };
        let frame = read_codex_object::<TurnFrame>(params.get())?;
        let thread_id = frame.thread_id?;
        let turn_id = frame.turn?.id.filter(|turn_id| !turn_id.is_empty())?;
        if is_start {
            self.last_settled.remove(&thread_id);
            self.live.insert(
                thread_id,
                CodexLiveTurn {
                    turn_id,
                    started_at: now,
                    made_request: false,
                },
            );
            return None;
        }
        self.settle(thread_id, turn_id)
    }

    /// Settle only the named turn, including a missing end recovered from its parent.
    pub(crate) fn settle(
        &mut self,
        thread_id: String,
        turn_id: String,
    ) -> Option<CodexSettledTurn> {
        if self
            .live
            .get(&thread_id)
            .is_none_or(|live| live.turn_id != turn_id)
        {
            return None;
        }
        let settled = self.live.remove(&thread_id)?;
        if self.last_settled.len() >= SETTLED_TURNS_KEPT
            && !self.last_settled.contains_key(&thread_id)
            && let Some(oldest) = self
                .last_settled
                .iter()
                .min_by_key(|(_thread, kept)| kept.started_at)
                .map(|(thread, _kept)| thread.clone())
        {
            self.last_settled.remove(&oldest);
        }
        self.last_settled.insert(
            thread_id.clone(),
            CodexLastSettledTurn {
                turn_id: turn_id.clone(),
                started_at: settled.started_at,
                made_request: settled.made_request,
                is_handed_off: false,
            },
        );
        Some(CodexSettledTurn {
            thread_id,
            turn_id,
            started_at: settled.started_at,
            made_request: settled.made_request,
        })
    }

    /// The turn live on `thread_id`, `None` where none is.
    pub(crate) fn live_turn(&self, thread_id: &str) -> Option<&str> {
        self.live.get(thread_id).map(|live| live.turn_id.as_str())
    }

    /// Takes every live turn, each as its thread and turn id, for a process that ended with them.
    pub(crate) fn take_live_turns(&mut self) -> impl Iterator<Item = (String, String)> + '_ {
        self.last_settled.clear();
        self.live
            .drain()
            .map(|(thread_id, live)| (thread_id, live.turn_id))
    }

    /// Ends `thread_id`'s live turn, whose completion will never come, and lets go the turn that
    /// settled last there, since the thread is let go.
    pub(crate) fn end_live_turn(&mut self, thread_id: &str) {
        self.last_settled.remove(thread_id);
        self.live.remove(thread_id);
    }

    /// A request was metered on `thread_id`: its live turn made a model request, else the turn
    /// that settled last there did, its reading released after its completion. Answers that
    /// settled turn where its settle was already handed off without a request, to hand off again.
    pub(crate) fn request_made(&mut self, delta: &MeteredUsageDelta) -> Option<CodexSettledTurn> {
        let thread_id = delta.thread_id.as_str();
        let turn = delta.attributed_turn_id.as_deref();
        if let Some(live) = self.live.get_mut(thread_id) {
            if turn.is_none_or(|id| id == live.turn_id) {
                live.made_request = true;
            }
            return None;
        }
        let settled = self.last_settled.get_mut(thread_id)?;
        if settled.made_request || turn.is_some_and(|id| id != settled.turn_id) {
            return None;
        }
        settled.made_request = true;
        settled.is_handed_off.then(|| CodexSettledTurn {
            thread_id: thread_id.to_owned(),
            turn_id: settled.turn_id.clone(),
            started_at: settled.started_at,
            made_request: true,
        })
    }

    /// Hands off the settle of `thread_id`'s turn `turn_id`, which settled last there, as it now
    /// stands, once the frames its completion released were applied; `None` for another turn.
    pub(crate) fn hand_off_settled(
        &mut self,
        thread_id: &str,
        turn_id: &str,
    ) -> Option<CodexSettledTurn> {
        let settled = self
            .last_settled
            .get_mut(thread_id)
            .filter(|settled| settled.turn_id == turn_id)?;
        settled.is_handed_off = true;
        Some(CodexSettledTurn {
            thread_id: thread_id.to_owned(),
            turn_id: turn_id.to_owned(),
            started_at: settled.started_at,
            made_request: settled.made_request,
        })
    }
}
