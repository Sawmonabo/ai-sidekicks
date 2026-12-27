//! The cadence a task is polled at: one `tasks/get` at a time, 2 s apart unless the server suggests
//! its own interval, which is held between 250 ms and 30 s. A status notification only wakes the
//! next poll early, never sooner than 250 ms after the last one, so a server flooding
//! notifications cannot drive polls back to back; the poll alone decides the task's state.
//!
//! Each failed poll is read for what it says:
//!
//! - A closed connection ends the follow at once, the task perhaps still running on the server.
//! - A `-32601` or a `-32021` ends it at once, the task's end unknown.
//! - A `-32602` rejects the task's id: the task is polled on through a grace of 300 s on the
//!   answered clock from the first one, then its end reads unknown. A poll that reads the task
//!   clears the grace.
//! - A refused sign-in, an error answer or no answer is polled again at the same cadence, the task
//!   left alone and the contact saying which.
//!
//! The first failed poll since one succeeded is logged at warn and the rest at debug, so an outage
//! grows the log once.
//!
//! The answered clock adds the time between two answered polls with no failed poll between them,
//! a `-32602` counting as answered, so an outage never counts toward the grace. Lost's clock is
//! wall time since the last poll that read the task or answered `-32602`, which resets it, kept
//! on the task's contact so it runs on across a re-bind and the wait before it; once it reaches
//! 300 s the cause that stands picks the contact: a sign-in not accepted, errors that
//! persisted, or contact lost. The next poll that reads the task reads it reached again, or reads
//! the task's standing arm, which says what the task did and so holds to the end, across a
//! re-bind too.

use std::error::Error;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rmcp::model::{ErrorCode, ErrorData};
use rmcp::service::ServiceError;
use rmcp::transport::DynamicTransportError;
use rmcp::transport::streamable_http_client::StreamableHttpError;
use serde_json::{Map, Value};
use sidekicks_std::failure_episode::FailureEpisode;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::client::dispatch::agent::ActiveStatus;
use crate::client::http::McpHttpError;
use crate::client::requests::McpRequestError;
use crate::client::tasks::{McpTaskContact, McpToolCallEnd};
use crate::sign_in::authorizer::SignInAuthorizationError;

/// The interval between polls when the server suggests none.
pub(super) const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The shortest interval a server's suggestion is held to.
pub(super) const MIN_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The longest interval a server's suggestion is held to.
pub(super) const MAX_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// How long no poll may read the task or answer `-32602` before the contact gives up on reaching
/// the server.
pub(super) const CONTACT_LOST_AFTER: Duration = Duration::from_secs(300);

/// How long, on the answered clock, a server may reject a task's id before its end reads unknown.
const TASK_ID_REJECTED_GRACE: Duration = Duration::from_secs(300);

/// What one poll read: wait for the next one, at the interval the server suggested in
/// milliseconds where it did, or the call's end.
pub(super) enum PollStep {
    /// The task is not done.
    Wait {
        /// The server's suggested interval, in milliseconds.
        suggested_interval_ms: Option<u64>,
    },
    /// The task is done.
    End(McpToolCallEnd),
}

/// What a failed poll says about the task.
pub(super) enum PollFailure {
    /// The connection closed under the poll.
    ConnectionClosed,
    /// The server answered `-32602`, rejecting the task's id, with this error object.
    TaskIdRejected {
        /// The JSON-RPC error object, as sent.
        error: Map<String, Value>,
    },
    /// The server answered `-32601` or `-32021`: it can never give the task's end.
    Permanent {
        /// The JSON-RPC error object, as sent.
        error: Map<String, Value>,
    },
    /// The server refused the poll's sign-in.
    SignInRefused,
    /// The server answered, with an error or with something that does not read.
    ErrorAnswer,
    /// No answer came back.
    NoAnswer,
}

/// A poll's error, read for what it says about the task.
pub(super) trait PollError: Error + 'static {
    /// What this failed poll says about the task.
    fn poll_failure(&self) -> PollFailure;
}

/// The time a server answered a task's polls: the time between two answered polls with no failed
/// poll between them, so an outage never counts.
#[derive(Clone, Copy, Default)]
pub(super) struct AnsweredClock {
    /// The time counted so far.
    counted: Duration,
    /// When the last answered poll came back, while no failed poll followed it.
    last_answered: Option<Instant>,
}

/// A followed task's contact with its standing arm and Lost's clock, kept on the task's watch, so
/// every writer shares them and a follow re-bound after its connection's close shows the arm the
/// last follow held and counts from the poll it last answered. Every clone writes the same contact.
#[derive(Clone)]
pub(super) struct TaskContact {
    sender: watch::Sender<McpTaskContact>,
    status: Option<ActiveStatus>,
    /// The standing arm, which stands in for `Reached`; `Reached` while none stands.
    standing: Arc<Mutex<McpTaskContact>>,
    /// Lost's clock: when a poll last read the task or answered `-32602`; `None` before any did.
    answered_at: Arc<Mutex<Option<Instant>>>,
}

impl AnsweredClock {
    /// Counts a poll answered at `now`, adding the time since the last one when none failed
    /// between them.
    pub(super) fn answer(&mut self, now: Instant) {
        if let Some(last_answered) = self.last_answered {
            self.counted += now - last_answered;
        }
        self.last_answered = Some(now);
    }

    /// Breaks the chain at a failed poll, so the time until the next answered poll is not counted.
    pub(super) fn break_chain(&mut self) {
        self.last_answered = None;
    }

    /// The time counted so far.
    pub(super) fn counted(&self) -> Duration {
        self.counted
    }

    /// The time counted once a poll answered at `now` is counted.
    pub(super) fn counted_at(&self, now: Instant) -> Duration {
        self.last_answered.map_or(self.counted, |last_answered| {
            self.counted + (now - last_answered)
        })
    }
}

impl TaskContact {
    /// Each dispatch owns one sender through all its reconnects, even within the same run.
    pub(super) fn belongs_to(&self, sender: &watch::Sender<McpTaskContact>) -> bool {
        self.sender.same_channel(sender)
    }

    /// The contact `sender` carries, a standing arm it shows taken as the task's.
    pub(super) fn new(sender: watch::Sender<McpTaskContact>) -> Self {
        let shown = *sender.borrow();
        let standing = if shown.is_standing() {
            shown
        } else {
            McpTaskContact::Reached
        };
        Self {
            sender,
            status: ActiveStatus::current(),
            standing: Arc::new(Mutex::new(standing)),
            answered_at: Arc::new(Mutex::new(None)),
        }
    }

    /// Notifications arrive outside the dispatch. Use the row captured with the task.
    pub(super) fn status_message(&self, message: Option<&str>) {
        if let (Some(status), Some(message)) = (&self.status, message) {
            status.message(message);
        }
    }

    /// When a poll last read the task or answered `-32602`, the time Lost's clock counts from;
    /// `None` before any did.
    pub(super) fn answered_at(&self) -> Option<Instant> {
        *lock(&self.answered_at)
    }

    // Starts Lost's clock again at `now`, when a poll read the task or answered `-32602`.
    fn mark_answered(&self, now: Instant) {
        *lock(&self.answered_at) = Some(now);
    }

    /// The arm the contact shows.
    pub(super) fn shown(&self) -> McpTaskContact {
        *self.sender.borrow()
    }

    /// Shows `arm`, what a poll read, telling the readers only when it changed; `Reached` shows
    /// the standing arm in its place.
    pub(super) fn write_reading(&self, arm: McpTaskContact) {
        let standing = lock(&self.standing);
        let arm = if arm == McpTaskContact::Reached {
            *standing
        } else {
            arm
        };
        self.sender
            .send_if_modified(|state| replace_arm(state, arm));
    }

    /// Takes `arm` as the task's standing arm, the latest winning, except that a refused cancel
    /// no stop asked for never replaces one a stop asked for. It shows at once unless a poll's
    /// cause shows, which the next poll that reads the task replaces with it.
    pub(super) fn write_standing(&self, arm: McpTaskContact) {
        let mut standing = lock(&self.standing);
        let is_stop_refusal_kept =
            arm == (McpTaskContact::CancelRefused {
                is_from_stop: false,
            }) && *standing == (McpTaskContact::CancelRefused { is_from_stop: true });
        if is_stop_refusal_kept {
            return;
        }
        *standing = arm;
        self.sender.send_if_modified(|state| {
            (*state == McpTaskContact::Reached || state.is_standing()) && replace_arm(state, arm)
        });
    }
}

/// The wait before the next poll: the server's suggestion held between the bounds, else the
/// default.
pub(super) fn poll_interval(suggested_interval_ms: Option<u64>) -> Duration {
    suggested_interval_ms.map_or(DEFAULT_POLL_INTERVAL, |milliseconds| {
        Duration::from_millis(milliseconds).clamp(MIN_POLL_INTERVAL, MAX_POLL_INTERVAL)
    })
}

/// Polls with `poll`, handed the answered clock as each poll starts, until it reads the end,
/// waiting the held interval between polls, or less when `wake` is notified but at least
/// [`MIN_POLL_INTERVAL`] from the last poll, and keeping `contact` to why the server is not
/// reached, if it is not, its standing arm shown once a poll reads the task. The first poll runs
/// at once. A closed connection ends `ConnectionClosed`; a `-32601`, a `-32021`,
/// or a `-32602` past its grace, ends `TaskUnknown` with the server's error.
pub(super) async fn follow_task<Error, Poll, Polled>(
    wake: &Notify,
    contact: &TaskContact,
    mut poll: Poll,
) -> McpToolCallEnd
where
    Error: PollError,
    Poll: FnMut(AnsweredClock) -> Polled,
    Polled: Future<Output = Result<PollStep, Error>>,
{
    // Lost's clock counts from the follow's start until a poll is answered.
    let started = Instant::now();
    let mut answered = AnsweredClock::default();
    // The answered clock's reading at the first `-32602` since a poll last read the task.
    let mut grace_start: Option<Duration> = None;
    let mut interval = DEFAULT_POLL_INTERVAL;
    let failure_episode = FailureEpisode::default();
    loop {
        let polled_at = Instant::now();
        let polled = poll(answered).await;
        let now = Instant::now();
        match polled {
            Ok(PollStep::End(end)) => {
                contact.write_reading(McpTaskContact::Reached);
                return end;
            }
            Ok(PollStep::Wait {
                suggested_interval_ms,
            }) => {
                failure_episode.mark_succeeded();
                contact.mark_answered(now);
                answered.answer(now);
                grace_start = None;
                contact.write_reading(McpTaskContact::Reached);
                interval = poll_interval(suggested_interval_ms);
            }
            Err(error) => {
                log_failed_poll(&failure_episode, &error);
                let cause = match error.poll_failure() {
                    PollFailure::ConnectionClosed => return McpToolCallEnd::ConnectionClosed,
                    PollFailure::Permanent { error } => {
                        return McpToolCallEnd::TaskUnknown { error };
                    }
                    PollFailure::TaskIdRejected { error } => {
                        contact.mark_answered(now);
                        answered.answer(now);
                        let started = *grace_start.get_or_insert(answered.counted());
                        if answered.counted().saturating_sub(started) >= TASK_ID_REJECTED_GRACE {
                            return McpToolCallEnd::TaskUnknown { error };
                        }
                        contact.write_reading(McpTaskContact::TaskIdRejected);
                        None
                    }
                    PollFailure::SignInRefused => Some(McpTaskContact::NeedsSignIn),
                    PollFailure::ErrorAnswer => Some(McpTaskContact::AnsweredWithErrors),
                    PollFailure::NoAnswer => Some(contact.shown()),
                };
                if let Some(cause) = cause {
                    answered.break_chain();
                    let last_answered = contact.answered_at().unwrap_or(started);
                    let arm = if now - last_answered >= CONTACT_LOST_AFTER {
                        cause_at_contact_lost(cause)
                    } else {
                        cause
                    };
                    contact.write_reading(arm);
                }
            }
        }
        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            () = wake.notified() => {
                tokio::time::sleep_until(polled_at + MIN_POLL_INTERVAL).await;
            }
        }
    }
}

/// The arm a standing `cause` turns into once Lost's clock reaches 300 s: a refused sign-in and
/// error answers keep their own reason, and every other cause reads `Lost`.
pub(super) fn cause_at_contact_lost(cause: McpTaskContact) -> McpTaskContact {
    match cause {
        McpTaskContact::NeedsSignIn | McpTaskContact::SignInNotAccepted => {
            McpTaskContact::SignInNotAccepted
        }
        McpTaskContact::AnsweredWithErrors | McpTaskContact::ErrorsPersisted => {
            McpTaskContact::ErrorsPersisted
        }
        McpTaskContact::Reached
        | McpTaskContact::Lost
        | McpTaskContact::TaskIdRejected
        | McpTaskContact::NotConfigured
        | McpTaskContact::Reconfigured
        | McpTaskContact::DidNotAskAgain { .. }
        | McpTaskContact::CancelRefused { .. } => McpTaskContact::Lost,
    }
}

// Puts `arm` in `state`; true when it changed.
fn replace_arm(state: &mut McpTaskContact, arm: McpTaskContact) -> bool {
    let is_new = *state != arm;
    *state = arm;
    is_new
}

// Logs a failed poll's `error`, at warn the first failure of `failure_episode` and at debug after.
fn log_failed_poll(failure_episode: &FailureEpisode, error: &(dyn Error + 'static)) {
    if failure_episode.is_first_failure() {
        tracing::warn!(error, "a tool server task poll failed");
    } else {
        tracing::debug!(error, "a tool server task poll failed again");
    }
}

impl PollError for McpRequestError {
    fn poll_failure(&self) -> PollFailure {
        match self {
            Self::Service(error) => error.poll_failure(),
            Self::Refused { code, error } => read_refusal(*code, error.clone()),
            Self::ReplyNotKept { .. } | Self::Malformed { .. } | Self::ListingChanged => {
                PollFailure::ErrorAnswer
            }
        }
    }
}

impl PollError for ServiceError {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "rmcp's errors are non-exhaustive, so every other kind is named by the wildcard"
    )]
    fn poll_failure(&self) -> PollFailure {
        match self {
            Self::TransportClosed => PollFailure::ConnectionClosed,
            Self::McpError(error) => read_refusal(i64::from(error.code.0), error_object(error)),
            Self::UnexpectedResponse => PollFailure::ErrorAnswer,
            Self::TransportSend(error) => read_transport_failure(error),
            _ => PollFailure::NoAnswer,
        }
    }
}

// Reads a JSON-RPC error the server answered with `code`.
fn read_refusal(code: i64, error: Map<String, Value>) -> PollFailure {
    if code == i64::from(ErrorCode::INVALID_PARAMS.0) {
        PollFailure::TaskIdRejected { error }
    } else if code == i64::from(ErrorCode::METHOD_NOT_FOUND.0)
        || code == i64::from(ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY.0)
    {
        PollFailure::Permanent { error }
    } else {
        PollFailure::ErrorAnswer
    }
}

// The error object rmcp read, as the server sent it.
fn error_object(error: &ErrorData) -> Map<String, Value> {
    serde_json::to_value(error)
        .and_then(serde_json::from_value)
        .expect("a JSON-RPC error writes as a JSON object")
}

// Reads a failed send from its source chain: a refused sign-in, an answer that came back as an
// error, else no answer. rmcp's HTTP error carries our client's error without naming it as its
// source, so the walk steps into it. A renewal that failed reads as no answer unless the server
// refused the sign-in, which the authorizer reports as `SignInRequired`.
fn read_transport_failure(error: &DynamicTransportError) -> PollFailure {
    classify_failure(&*error.error)
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "rmcp's HTTP errors are non-exhaustive"
)]
/// Classifies a failed connection start or request without formatting its transport data.
pub(super) fn classify_failure(error: &(dyn Error + 'static)) -> PollFailure {
    let mut cause = Some(error);
    while let Some(current) = cause {
        // rmcp keeps the transport failure in this variant without exposing it as a source.
        if let Some(rmcp::service::ClientInitializeError::TransportError { error, .. }) =
            current.downcast_ref::<rmcp::service::ClientInitializeError>()
        {
            cause = Some(&*error.error);
            continue;
        }
        if matches!(
            current.downcast_ref::<SignInAuthorizationError>(),
            Some(SignInAuthorizationError::SignInRequired)
        ) {
            return PollFailure::SignInRefused;
        }
        cause = current.source();
        let Some(http) = current.downcast_ref::<StreamableHttpError<McpHttpError>>() else {
            continue;
        };
        match http {
            StreamableHttpError::AuthRequired(_) | StreamableHttpError::InsufficientScope(_) => {
                return PollFailure::SignInRefused;
            }
            StreamableHttpError::HttpStatus(_)
            | StreamableHttpError::UnexpectedServerResponse(_)
            | StreamableHttpError::UnexpectedContentType(_)
            | StreamableHttpError::Deserialize(_)
            | StreamableHttpError::SessionExpired
            | StreamableHttpError::ReinitializationFailed(_) => return PollFailure::ErrorAnswer,
            StreamableHttpError::Client(client) => cause = Some(client),
            _ => {}
        }
    }
    PollFailure::NoAnswer
}
