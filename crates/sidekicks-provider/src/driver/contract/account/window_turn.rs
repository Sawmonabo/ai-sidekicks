//! One admission at the provider's paid start and one receipt for the original payer.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use sidekicks_contracts::provider::account::record::CredentialGeneration;
use sidekicks_contracts::wire::instant::WireInstant;
use tokio::time::Instant;

use super::{WindowScope, WindowTurnAnswer};

/// An output listener can confirm spend before the process exits or a folder check fails.
#[derive(Clone)]
pub struct WindowTurnReceipt(Arc<WindowTurnState>);

struct WindowTurnState {
    scope: WindowScope,
    credential_generation: CredentialGeneration,
    deadline: Instant,
    admission: Box<dyn Fn() -> Option<jiff::Timestamp> + Send + Sync>,
    withdrawn: AtomicBool,
    unavailable: AtomicBool,
    token_refused: AtomicBool,
    sent_at: OnceLock<Option<jiff::Timestamp>>,
    answer: OnceLock<WindowTurnAnswer>,
}

impl WindowTurnReceipt {
    /// The read and all preparation share the observer's deadline. Check `admission`
    /// at dispatch, when the account can still withdraw consent by returning no time.
    pub fn until(
        scope: WindowScope,
        credential_generation: CredentialGeneration,
        deadline: Instant,
        admission: impl Fn() -> Option<jiff::Timestamp> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(WindowTurnState {
            scope,
            credential_generation,
            deadline,
            admission: Box::new(admission),
            withdrawn: AtomicBool::new(false),
            unavailable: AtomicBool::new(false),
            token_refused: AtomicBool::new(false),
            sent_at: OnceLock::new(),
            answer: OnceLock::new(),
        }))
    }

    /// The meter this turn must reach on the original account.
    pub fn scope(&self) -> &WindowScope {
        &self.0.scope
    }

    /// The sign-in that paid for this attempt, including any requests reported late.
    pub fn credential_generation(&self) -> CredentialGeneration {
        self.0.credential_generation
    }

    /// A catalog can withdraw a particular model without invalidating an
    /// independent, due account window. No handoff has started.
    pub fn decline_model(&self) {
        self.0.unavailable.store(true, Ordering::Release);
        self.0.withdrawn.store(true, Ordering::Release);
    }

    /// Whether the driver could not select the scoped model.
    pub(crate) fn model_unavailable(&self) -> bool {
        self.0.unavailable.load(Ordering::Acquire)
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

    fn admitted_time(&self) -> Option<jiff::Timestamp> {
        if self.was_withdrawn() {
            return None;
        }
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
        if self.0.sent_at.get_or_init(|| Some(now)).is_none() {
            return Err(io::ErrorKind::Interrupted.into());
        }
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
    pub fn sent_at(&self) -> Option<WireInstant> {
        let at = self.0.sent_at.get().copied().flatten()?;
        Some(WireInstant::from_timestamp(at).expect("the clock reads after year 0000"))
    }

    /// Seal an unsent receipt before releasing the durable attempt. A detached
    /// launch that is still waiting on its queue can no longer enter the handoff.
    pub(crate) fn close_unsent(&self) -> bool {
        self.0.sent_at.get_or_init(|| None).is_none()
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
