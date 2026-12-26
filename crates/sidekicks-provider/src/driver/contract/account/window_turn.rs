//! One admission at the provider's paid start and one receipt for the original payer.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use tokio::time::Instant;

use super::WindowTurnAnswer;

/// An output listener can confirm spend before the process exits or a folder check fails.
#[derive(Clone)]
pub struct WindowTurnReceipt(Arc<WindowTurnState>);

struct WindowTurnState {
    deadline: Instant,
    admission: Box<dyn Fn() -> Option<SystemTime> + Send + Sync>,
    withdrawn: AtomicBool,
    token_refused: AtomicBool,
    sent_at: OnceLock<SystemTime>,
    answer: OnceLock<WindowTurnAnswer>,
}

impl WindowTurnReceipt {
    /// The read and all preparation share the observer's deadline. Check `admission`
    /// at dispatch, when the account can still withdraw consent by returning no time.
    pub fn until(
        deadline: Instant,
        admission: impl Fn() -> Option<SystemTime> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(WindowTurnState {
            deadline,
            admission: Box::new(admission),
            withdrawn: AtomicBool::new(false),
            token_refused: AtomicBool::new(false),
            sent_at: OnceLock::new(),
            answer: OnceLock::new(),
        }))
    }

    /// Stop the turn at this instant and collect any usage it already incurred.
    pub fn deadline(&self) -> Instant {
        self.0.deadline
    }

    /// Check before each poll of a guest handoff. Stop checking once queued, so
    /// withdrawal cannot discard an already-paid turn.
    pub fn is_withdrawn(&self) -> bool {
        self.admitted_time().is_none()
    }

    fn admitted_time(&self) -> Option<SystemTime> {
        let Some(now) = (self.0.admission)() else {
            self.0.withdrawn.store(true, Ordering::Release);
            return None;
        };
        Some(now)
    }

    /// Check immediately before native spawn or each attempt to hand off a request.
    /// Fail if the caller withdrew permission or the read deadline elapsed.
    pub fn begin_turn(&self) -> io::Result<()> {
        let now = self.admitted_time().ok_or(io::ErrorKind::Interrupted)?;
        // Publish the time before the last deadline check. A start that beats the timeout
        // must already be visible to the observer when it decides whether to await usage.
        self.0.sent_at.get_or_init(|| now);
        if Instant::now() >= self.deadline() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }

    /// A withdrawn start cannot count as a failed provider observation.
    pub(crate) fn was_withdrawn(&self) -> bool {
        self.0.withdrawn.load(Ordering::Acquire)
    }

    /// When the paid start was attempted, before any cleanup or settlement.
    pub(crate) fn sent_at(&self) -> Option<SystemTime> {
        self.0.sent_at.get().copied()
    }

    /// Keep a terminal refusal of this pasted token before cleanup. A retry notice
    /// or an ordinary turn failure cannot confirm loss of the login.
    pub fn confirm_token_refusal(&self) {
        self.0.token_refused.store(true, Ordering::Release);
    }

    /// A login refusal can accompany reported usage or outlive the limits read.
    pub fn token_refused(&self) -> bool {
        self.0.token_refused.load(Ordering::Acquire)
    }

    /// Keep the first confirmed answer, including all the requests the turn spent.
    pub fn confirm(&self, answer: WindowTurnAnswer) {
        self.0.answer.get_or_init(|| answer);
    }

    /// The confirmed answer, if any, even after an error or timeout.
    pub fn answer(&self) -> Option<&WindowTurnAnswer> {
        self.0.answer.get()
    }
}
