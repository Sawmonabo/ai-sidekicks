//! The one writer of a Claude Code process's input. Every line, a user message, a control request,
//! an answer or a withdrawal, goes through one ordered queue that one task drains, so lines never
//! interleave and a caller that stops waiting never leaves half a line. Each line is flushed
//! before the next is taken, so a failure reports how far its own line got: nothing reached the
//! pipe, or some of it may have.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::Poll;
use std::time::Duration;

use serde::Serialize;
use serde_json::value::RawValue;
use sidekicks_provider::driver::session_messages::DesktopWriterRefusal;
use sidekicks_provider::port::agent_hook::HookDispatch;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::compose_line;
use crate::session::transport::CLAUDE_REQUEST_DEADLINE;
use crate::session::transport::channel::ClaudeControlGuard;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::inbound::{ClaudeInboundAnswer, ClaudeInboundRequestId};
use crate::session::transport::user_message::{
    ClaudeContinueWrite, ClaudeUserWrite, ClaudeWriteAttempt, ClaudeWriteDelivery,
};

// A line's place: waiting in the queue, being written, or given up by its caller before the
// writer took it, which the writer then skips.
const QUEUED: u8 = 0;
const WRITING: u8 = 1;
const ABANDONED: u8 = 2;

/// A request may be withdrawn while queued or while the pipe is full.
pub(super) enum LineGuard {
    /// A process-wide request must still name the same work on a blocked pipe.
    Control(ClaudeControlGuard, CancellationToken),
    /// A targeted task or title request is admitted once, before the first byte.
    Task(ClaudeControlGuard, CancellationToken),
    /// Ordinary steers check ownership only before their first byte.
    User(ClaudeUserWrite, tokio::time::Instant),
    /// The provider withdrew its control request. Even a partial reply must stop.
    Inbound(CancellationToken, Option<ClaudeControlGuard>),
    /// A private model check needs the original actor until its prompt is sent.
    Hook(HookDispatch),
}

impl LineGuard {
    pub(super) fn request(current: ClaudeControlGuard, request: &ClaudeControlRequest) -> Self {
        let token = CancellationToken::new();
        if matches!(
            request,
            ClaudeControlRequest::StopTask { .. }
                | ClaudeControlRequest::BackgroundTasks { .. }
                | ClaudeControlRequest::GenerateSessionTitle { .. }
        ) {
            Self::Task(current, token)
        } else {
            Self::Control(current, token)
        }
    }

    fn continuation(&self) -> Option<&ClaudeContinueWrite> {
        match self {
            Self::User(hand, _) => hand.continuation.as_ref(),
            Self::Control(..) | Self::Task(..) | Self::Inbound(..) | Self::Hook(_) => None,
        }
    }

    fn withdraw_on_timeout(&self) -> bool {
        match self {
            Self::Control(..) | Self::Task(..) | Self::Inbound(..) => true,
            Self::User(hand, _) => hand.continuation.is_some(),
            Self::Hook(_) => false,
        }
    }

    fn refusal(&self, accepted: usize) -> Option<io::Error> {
        match self {
            Self::User(hand, deadline) => match hand.check(accepted) {
                Err(error) => Some(error),
                Ok(false) => Some(input_closed()),
                Ok(true) => (hand.continuation.is_some()
                    && tokio::time::Instant::now() >= *deadline)
                    .then(|| io::ErrorKind::TimedOut.into()),
            },
            Self::Control(current, token) => {
                (token.is_cancelled() || !current()).then(|| io::ErrorKind::Interrupted.into())
            }
            Self::Task(_, token) | Self::Inbound(token, _) => {
                token.is_cancelled().then(input_closed)
            }
            Self::Hook(dispatch) => dispatch.check().err().map(io::Error::other),
        }
    }
}

// Withdrawal before the first byte leaves the pipe usable. An I/O failure does not.
enum LineFailure {
    Withdrawn(io::Error),
    Input(io::Error),
}

#[derive(Serialize)]
struct ControlResponseLine<'line> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    response: ControlReply<'line>,
}

#[derive(Serialize)]
#[serde(tag = "subtype", rename_all = "snake_case")]
enum ControlReply<'line> {
    Success {
        request_id: &'line str,
        response: &'line RawValue,
    },
    Error {
        request_id: &'line str,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<&'static str>,
    },
}

// One line waiting for the writer. A line enqueued without an answer has no state and no sender.
struct PendingLine {
    bytes: Vec<u8>,
    state: Option<Arc<AtomicU8>>,
    guard: Option<LineGuard>,
    done: Option<oneshot::Sender<ClaudeWriteAttempt>>,
}

impl Drop for PendingLine {
    fn drop(&mut self) {
        // A terminated writer must release the frame barrier even if its
        // caller also left. Once writing began only an exact echo can settle.
        if self.done.is_some()
            && let Some(hand) = self.guard.as_ref().and_then(LineGuard::continuation)
            && let Some(state) = &self.state
        {
            hand.finish(Err(delivery_of(state)));
        }
    }
}

/// The ordered input queue of one Claude Code process; cloned handles share the queue.
#[derive(Clone)]
pub(crate) struct ClaudeInputWriter {
    lines: mpsc::UnboundedSender<PendingLine>,
    closed: CancellationToken,
}

// Takes a caller's line back when its future is dropped while the line still waits.
struct TakeBackOnDrop {
    state: Arc<AtomicU8>,
    user: Option<ClaudeUserWrite>,
}

impl ClaudeInputWriter {
    /// Starts the one task that writes `input`, which it closes once the queue is closed or a
    /// write fails.
    pub(crate) fn start<Input>(input: Input) -> Self
    where
        Input: AsyncWrite + Unpin + Send + 'static,
    {
        let (lines, queued) = mpsc::unbounded_channel();
        let closed = CancellationToken::new();
        tokio::spawn(write_lines(input, queued, closed.clone()));
        Self { lines, closed }
    }

    /// Queues `bytes`, a whole line, without waiting and keeping no answer; a closed queue drops
    /// it, since nothing would read it.
    pub(crate) fn enqueue_line(&self, bytes: Vec<u8>) {
        let line = PendingLine {
            bytes,
            state: None,
            guard: None,
            done: None,
        };
        if self.lines.send(line).is_err() {
            tracing::debug!("a line queued after the Claude Code process's input closed");
        }
    }

    /// All inbound answers share the request's original withdrawal signal through flush.
    pub(super) async fn write_answer(
        &self,
        request_id: ClaudeInboundRequestId,
        answer: ClaudeInboundAnswer,
    ) -> ClaudeWriteAttempt {
        let wire = request_id.wire.as_str();
        let response = match &answer {
            Ok(response) => ControlReply::Success {
                request_id: wire,
                response,
            },
            Err(failure) => {
                request_id.failure.get_or_init(|| failure.clone());
                let (error, error_code) = failure.detail();
                ControlReply::Error {
                    request_id: wire,
                    error,
                    error_code,
                }
            }
        };
        let line = compose_line(&ControlResponseLine {
            frame_type: "control_response",
            response,
        });
        let token = request_id.withdrawn;
        let guard = match request_id.agent_notes {
            Some(grant) => LineGuard::Control(Arc::clone(&grant.current), token.child_token()),
            None => LineGuard::Inbound(token.child_token(), request_id.tool),
        };
        self.write_line(line, CLAUDE_REQUEST_DEADLINE, Some(guard))
            .await
    }

    /// Writes one line in order. At the deadline, take back a queued line or withdraw a
    /// claimed control, inbound answer or guarded turn and await the writer's byte count.
    /// Other claimed writes remain `Indeterminate`.
    pub(super) async fn write_line(
        &self,
        bytes: Vec<u8>,
        deadline: Duration,
        guard: Option<LineGuard>,
    ) -> ClaudeWriteAttempt {
        let state = Arc::new(AtomicU8::new(QUEUED));
        let withdraw_on_timeout = guard.as_ref().is_some_and(LineGuard::withdraw_on_timeout);
        let withdraw = match &guard {
            Some(
                LineGuard::Control(_, token)
                | LineGuard::Task(_, token)
                | LineGuard::Inbound(token, _),
            ) => Some(token.clone().drop_guard()),
            _ => None,
        };
        let take_back_on_drop = TakeBackOnDrop {
            state: Arc::clone(&state),
            user: match &guard {
                Some(LineGuard::User(hand, _)) => Some(hand.clone()),
                _ => None,
            },
        };
        let (done, mut answered) = oneshot::channel();
        let line = PendingLine {
            bytes,
            state: Some(Arc::clone(&state)),
            guard,
            done: Some(done),
        };
        if self.lines.send(line).is_err() {
            return failed(ClaudeWriteDelivery::Unsent, input_closed());
        }
        let settled = if let Ok(answer) = tokio::time::timeout(deadline, &mut answered).await {
            answer
        } else {
            let user = take_back_on_drop.user.as_ref();
            let timeout = || {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the Claude Code process did not take the line in time",
                )
            };
            if take_back(&state) {
                // A writer refusal discovered while another line blocked stdin
                // takes precedence only when we know this line never left.
                let cause = user
                    .and_then(|hand| hand.check(0).err())
                    .filter(|error| DesktopWriterRefusal::is_among_causes(error))
                    .unwrap_or_else(timeout);
                return failed(ClaudeWriteDelivery::Unsent, cause);
            }
            if !withdraw_on_timeout {
                return failed(delivery_of(&state), timeout());
            }
            // WRITING can still mean a full pipe before the first byte. The
            // writer selects withdrawal ahead of the pipe and closes it only
            // if it has already accepted a partial frame.
            drop(withdraw);
            drop(take_back_on_drop);
            answered.await
        };
        settled.unwrap_or_else(|_| failed(delivery_of(&state), input_closed()))
    }

    /// Closes the input: the line being written is cut off, every queued line answers `Unsent`,
    /// and the process reads the end of its input.
    pub(crate) fn close(&self) {
        self.closed.cancel();
    }
}

impl Drop for TakeBackOnDrop {
    fn drop(&mut self) {
        let unsent = take_back(&self.state) || self.state.load(Ordering::Acquire) == ABANDONED;
        if let Some(hand) = self
            .user
            .as_ref()
            .and_then(|user| user.continuation.as_ref())
        {
            if unsent {
                hand.finish(Err(ClaudeWriteDelivery::Unsent));
            } else {
                hand.withdraw();
            }
        }
    }
}

// Whether the line was still queued and is now the caller's again.
fn take_back(state: &AtomicU8) -> bool {
    state
        .compare_exchange(QUEUED, ABANDONED, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn delivery_of(state: &AtomicU8) -> ClaudeWriteDelivery {
    if state.load(Ordering::Acquire) == WRITING {
        ClaudeWriteDelivery::Indeterminate
    } else {
        ClaudeWriteDelivery::Unsent
    }
}

// Drains the queue in order until it closes, a write fails or the input is closed; every line
// left then answers `Unsent`, and the input is dropped, which closes it.
async fn write_lines<Input>(
    mut input: Input,
    mut queued: mpsc::UnboundedReceiver<PendingLine>,
    closed: CancellationToken,
) where
    Input: AsyncWrite + Unpin,
{
    loop {
        let mut line = tokio::select! {
            biased;
            () = closed.cancelled() => break,
            line = queued.recv() => match line {
                Some(line) => line,
                None => break,
            },
        };
        let guard = &line.guard;
        if let Some(cause) = guard.as_ref().and_then(|guard| guard.refusal(0)) {
            answer(&mut line, failed(ClaudeWriteDelivery::Unsent, cause));
            continue;
        }
        if let Some(state) = &line.state
            && state
                .compare_exchange(QUEUED, WRITING, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            continue;
        }
        if let Some(hand) = guard.as_ref().and_then(LineGuard::continuation) {
            hand.queued();
        }
        // A withdrawn write can still be waiting for room for its first byte. Only
        // a partial answer requires ending input to protect the following request.
        let mut accepted = 0;
        let lost = async {
            match guard {
                Some(
                    LineGuard::Inbound(token, _)
                    | LineGuard::Control(_, token)
                    | LineGuard::Task(_, token),
                ) => token.cancelled().await,
                Some(LineGuard::Hook(dispatch)) => tokio::select! {
                    () = dispatch.cancel.cancelled() => {},
                    () = tokio::time::sleep_until(dispatch.deadline) => {},
                },
                Some(LineGuard::User(user, deadline)) => match &user.continuation {
                    Some(hand) => tokio::select! {
                        () = hand.withdrawn() => {},
                        () = tokio::time::sleep_until(*deadline) => {},
                    },
                    None => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };
        let written = tokio::select! {
            biased;
            () = closed.cancelled() => {
                let delivery = if guard.as_ref().is_some_and(LineGuard::withdraw_on_timeout) {
                    delivery_after(accepted)
                } else {
                    ClaudeWriteDelivery::Indeterminate
                };
                answer(&mut line, failed(delivery, input_closed()));
                break;
            },
            () = lost => Err(LineFailure::Withdrawn(
                guard.as_ref()
                    .and_then(|guard| guard.refusal(accepted))
                    .unwrap_or_else(input_closed)
            )),
            written = write_whole_line(
                &mut input, &line.bytes, &mut accepted, guard.as_ref(), &closed
            ) => written,
        };
        match written {
            Ok(()) => answer(&mut line, ClaudeWriteAttempt::Written),
            Err(LineFailure::Withdrawn(cause)) if accepted == 0 => {
                answer(&mut line, failed(ClaudeWriteDelivery::Unsent, cause));
            }
            Err(LineFailure::Input(cause) | LineFailure::Withdrawn(cause)) => {
                answer(&mut line, failed(delivery_after(accepted), cause));
                break;
            }
        }
    }
    queued.close();
    while let Ok(mut line) = queued.try_recv() {
        answer(
            &mut line,
            failed(ClaudeWriteDelivery::Unsent, input_closed()),
        );
    }
}

// Writes one line counting what the pipe took, never `write_all`, which hides how far a failed
// write got, then flushes it, so a failure the system reports late still lands on this line.
async fn write_whole_line<Input>(
    input: &mut Input,
    bytes: &[u8],
    written: &mut usize,
    guard: Option<&LineGuard>,
    closed: &CancellationToken,
) -> Result<(), LineFailure>
where
    Input: AsyncWrite + Unpin,
{
    let hook = match guard {
        Some(LineGuard::Hook(dispatch)) => Some(dispatch),
        _ => None,
    };
    let mut needs_verification = hook.is_some();
    while *written < bytes.len() {
        // The stored binding can change behind another line or while the pipe is full.
        if needs_verification && let Some(dispatch) = hook {
            dispatch
                .verify()
                .await
                .map_err(|error| LineFailure::Withdrawn(io::Error::other(error)))?;
            needs_verification = false;
        }
        let result = poll_fn(|context| {
            // Only a wake after Pending reaches this branch. Refresh the binding
            // before polling the pipe again, keeping the exact partial-write offset.
            if needs_verification {
                return Poll::Ready(None);
            }
            if let Some(cause) = guard.and_then(|guard| guard.refusal(*written)) {
                return Poll::Ready(Some(Err(LineFailure::Withdrawn(cause))));
            }
            // A changed task or policy may withdraw an unsent line. Once Claude
            // has a prefix of this reply only its own withdrawal may cut it.
            if *written == 0
                && let Some(LineGuard::Inbound(_, Some(current)) | LineGuard::Task(current, _)) =
                    guard
                && !current()
            {
                return Poll::Ready(Some(Err(LineFailure::Withdrawn(
                    io::ErrorKind::Interrupted.into(),
                ))));
            }
            // A reset can revoke the channel between two immediately ready writes.
            if closed.is_cancelled() {
                return Poll::Ready(Some(Err(LineFailure::Input(input_closed()))));
            }
            let mut poll = || Pin::new(&mut *input).poll_write(context, &bytes[*written..]);
            let result = if *written == 0
                && let Some(opening) = guard
                    .and_then(LineGuard::continuation)
                    .and_then(|hand| hand.opening.as_ref())
            {
                let sent = opening.submit(|| {
                    let result = poll();
                    let accepted = matches!(result, Poll::Ready(Ok(n)) if n > 0);
                    (result, accepted)
                });
                let Some(result) = sent else {
                    return Poll::Ready(Some(Err(LineFailure::Withdrawn(input_closed()))));
                };
                result
            } else {
                poll()
            };
            match result {
                Poll::Pending => {
                    needs_verification = hook.is_some();
                    Poll::Pending
                }
                Poll::Ready(sent) => Poll::Ready(Some(sent.map_err(LineFailure::Input))),
            }
        })
        .await;
        let Some(result) = result else { continue };
        match result {
            Ok(0) => return Err(LineFailure::Input(io::ErrorKind::WriteZero.into())),
            Ok(taken) => *written += taken,
            Err(LineFailure::Input(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    input.flush().await.map_err(LineFailure::Input)
}

fn delivery_after(written: usize) -> ClaudeWriteDelivery {
    if written == 0 {
        ClaudeWriteDelivery::Unsent
    } else {
        ClaudeWriteDelivery::Indeterminate
    }
}

fn answer(line: &mut PendingLine, attempt: ClaudeWriteAttempt) {
    if let Some(hand) = line.guard.as_ref().and_then(LineGuard::continuation) {
        hand.finish(match &attempt {
            ClaudeWriteAttempt::Written => Ok(()),
            ClaudeWriteAttempt::Failed { delivery, .. } => Err(*delivery),
        });
    }
    if let Some(done) = line.done.take()
        && done.send(attempt).is_err()
    {
        tracing::debug!("a Claude Code input line was answered after its caller stopped waiting");
    }
}

fn failed(delivery: ClaudeWriteDelivery, cause: io::Error) -> ClaudeWriteAttempt {
    ClaudeWriteAttempt::Failed { delivery, cause }
}

fn input_closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "the Claude Code process's input is closed",
    )
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWrite};

    use super::ClaudeInputWriter;
    use crate::session::transport::user_message::{ClaudeWriteAttempt, ClaudeWriteDelivery};

    const DEADLINE: Duration = Duration::from_secs(60);

    fn delivery_of(attempt: &ClaudeWriteAttempt) -> Option<ClaudeWriteDelivery> {
        match attempt {
            ClaudeWriteAttempt::Written => None,
            ClaudeWriteAttempt::Failed { delivery, .. } => Some(*delivery),
        }
    }

    // An input that takes `accepted` bytes in all, then fails every write.
    struct FailingInput {
        accepted: usize,
    }

    impl AsyncWrite for FailingInput {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.accepted == 0 {
                return Poll::Ready(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
            }
            let taken = bytes.len().min(self.accepted);
            self.accepted -= taken;
            Poll::Ready(Ok(taken))
        }

        fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    // Killed by answering a deadline the same way whether or not the writer took the line, or by
    // writing a line its caller took back.
    #[tokio::test(start_paused = true)]
    async fn a_queued_line_at_its_deadline_is_unsent_and_never_written() {
        // Room for a few bytes only, and no reader yet, so the first line blocks mid-write.
        let (input, mut output) = tokio::io::duplex(8);
        let writer = ClaudeInputWriter::start(input);
        let blocked = b"first line, longer than the pipe\n".to_vec();
        let queued = b"second line\n".to_vec();

        let (first, second) = tokio::join!(
            writer.write_line(blocked.clone(), DEADLINE, None),
            writer.write_line(queued, DEADLINE, None)
        );

        assert_eq!(
            delivery_of(&first),
            Some(ClaudeWriteDelivery::Indeterminate)
        );
        assert_eq!(delivery_of(&second), Some(ClaudeWriteDelivery::Unsent));
        let reading = tokio::spawn(async move {
            let mut read = Vec::new();
            output
                .read_to_end(&mut read)
                .await
                .expect("the test's pipe reads");
            read
        });
        // Lets the first line finish and the writer reach the line taken back before it closes.
        tokio::time::sleep(Duration::from_secs(1)).await;
        writer.close();
        assert_eq!(reading.await.expect("the reader ends"), blocked);
    }

    // Killed by writing from the caller instead of the one writer, which interleaves lines.
    #[tokio::test]
    async fn a_large_line_and_a_short_one_arrive_whole_and_in_order() {
        let (input, mut output) = tokio::io::duplex(4096);
        let writer = ClaudeInputWriter::start(input);
        let mut large = vec![b'a'; 1024 * 1024];
        large.push(b'\n');
        let short = b"short\n".to_vec();
        let reading = tokio::spawn(async move {
            let mut read = Vec::new();
            output
                .read_to_end(&mut read)
                .await
                .expect("the test's pipe reads");
            read
        });

        let (first, second) = tokio::join!(
            writer.write_line(large.clone(), DEADLINE, None),
            writer.write_line(short.clone(), DEADLINE, None)
        );
        writer.close();

        assert!(matches!(first, ClaudeWriteAttempt::Written));
        assert!(matches!(second, ClaudeWriteAttempt::Written));
        let mut expected = large;
        expected.extend(short);
        assert_eq!(reading.await.expect("the reader ends"), expected);
    }

    // Killed by `write_all`'s single answer, which cannot tell a failure before the first byte from
    // one after it, or by writing on past a failed line.
    #[tokio::test]
    async fn a_failed_write_answers_by_how_far_its_line_got() {
        let refused = ClaudeInputWriter::start(FailingInput { accepted: 0 });
        let cut = ClaudeInputWriter::start(FailingInput { accepted: 5 });

        let nothing_written = refused
            .write_line(b"0123456789\n".to_vec(), DEADLINE, None)
            .await;
        let (cut_short, behind) = tokio::join!(
            cut.write_line(b"0123456789\n".to_vec(), DEADLINE, None),
            cut.write_line(b"next\n".to_vec(), DEADLINE, None)
        );

        assert_eq!(
            delivery_of(&nothing_written),
            Some(ClaudeWriteDelivery::Unsent)
        );
        assert_eq!(
            delivery_of(&cut_short),
            Some(ClaudeWriteDelivery::Indeterminate)
        );
        assert_eq!(delivery_of(&behind), Some(ClaudeWriteDelivery::Unsent));
    }
}
