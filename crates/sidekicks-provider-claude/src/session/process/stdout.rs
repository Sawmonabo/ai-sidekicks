//! The one reader of a Claude Code process's output. It frames the output into lines under a
//! ceiling, settles each control answer at once on the reader, never behind the frames, drops
//! Claude Code's echo of each answer and replays of open plan requests, and hands new requests
//! and stream frames to the session's listener in the order read. An answer that
//! acknowledges an account switch also queues the move behind the frames read before it. A lead
//! `result` that ends the turn releases the turn's hold here, a command's only at that command's
//! own `result`, before the frame is handed on, so a run start waiting for the turn never waits on
//! the session's task.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock, Weak};

use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use serde_json::Map;
use sidekicks_platforms::ChildEnd;
use sidekicks_provider::child_ending::ChildEnds;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics, emit_driver_diagnostic,
};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::port::raw_provider_messages::{
    RawProviderMessages, record_raw_provider_message,
};
use sidekicks_std::port_registration::PortRegistration;
use tokio::io::AsyncRead;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio_util::codec::{AnyDelimiterCodec, AnyDelimiterCodecError, Decoder, FramedRead};
use tokio_util::sync::CancellationToken;

use super::ClaudeInputWriter;
use crate::DESCRIPTOR;
use crate::session::control_requests::{ClaudeControlRequests, ClaudeControlSettlement};
use crate::session::frame_observation::{ClaudeStartupHookChange, ClaudeStreamFrameRead};
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{ClaudeProcessListener, ClaudeTurnHolds, release_ended_turn};
use crate::session::transport::declarations;
use crate::session::transport::inbound::notes::ClaudeNoteEcho;
use crate::session::transport::inbound::{
    ClaudeControlFrameReader, ClaudeControlOutcome, ClaudeInboundError, ClaudeInboundRequestBody,
    ClaudeInboundRequestEvent, ClaudeInboundRequestId,
};
use crate::session::transport::user_message::{ClaudeWriteAttempt, ClaudeWriteDelivery};
use crate::spawn::launch::control_only::SHORT_PROCESS_PENDING_LIMIT;

/// Which arrivals a listener consumes. The reader always settles control replies directly.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClaudeProcessOutput {
    /// No stream reader or provider callbacks.
    ControlReplies,
    /// A command-line turn reports its frames without a control dialog or startup hooks.
    Frames,
    /// A session or short command consumes frames and inbound requests in order.
    OrderedStream,
}

/// One stream frame the process wrote, with the facts it is routed by.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeStreamFrame {
    /// The frame's text, as read.
    pub(crate) text: String,
    /// What routes it.
    pub(crate) observation: declarations::ClaudeInboundFrameObservation,
    /// Captured before either raw recording or delivery can wait.
    pub(crate) callback: Option<crate::session::mcp_server_readings::ClaudeCallbackAtRead>,
}

impl ClaudeStreamFrame {
    /// Preserve the same authority when the router holds and later releases a helper frame.
    pub(crate) fn read(
        text: String,
        frame: ClaudeStreamFrameRead,
        listener: &dyn ClaudeProcessListener,
    ) -> Self {
        let observation = frame.into_observation();
        let callback = if observation.mcp_tool_calls.is_empty() {
            None
        } else {
            listener.callback_at_read(&observation)
        };
        Self {
            text,
            observation,
            callback,
        }
    }
}

/// The ceiling on one output line, in bytes; Claude Code publishes no limit. It stops a process
/// from growing one line until the daemon runs out of memory.
pub(crate) const CLAUDE_OUTPUT_LINE_MAX_BYTES: usize = 32 * 1024 * 1024;

// The codec drains an overlong line through its next delimiter. Keep that recovery
// inside the decoder for optional mirror batches. A framing error on an ordinary
// message must still stop the process because it could have carried a control.
struct OutputLines(AnyDelimiterCodec);

enum OutputLine {
    Frame(bytes::Bytes),
    SkippedMirror,
}

impl Decoder for OutputLines {
    type Item = OutputLine;
    type Error = AnyDelimiterCodecError;

    fn decode(&mut self, buffer: &mut bytes::BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match self.0.decode(buffer) {
            Err(AnyDelimiterCodecError::MaxChunkLengthExceeded)
                if buffer.starts_with(br#"{"type":"transcript_mirror","#) =>
            {
                Ok(Some(OutputLine::SkippedMirror))
            }
            line => line.map(|line| line.map(OutputLine::Frame)),
        }
    }

    fn decode_eof(
        &mut self,
        buffer: &mut bytes::BytesMut,
    ) -> Result<Option<Self::Item>, Self::Error> {
        self.0
            .decode_eof(buffer)
            .map(|line| line.map(OutputLine::Frame))
    }
}

// A repeated initialize can replay an open request under the same wire id.
struct OpenRequest {
    // Until both the guarded write and the provider's replay finish.
    _reply: Option<Arc<OwnedSemaphorePermit>>,
    failure: Arc<OnceLock<ClaudeInboundError>>,
    notes: ClaudeNoteEcho,
    tool_withdrawal: Option<CancellationToken>,
    withdrawn: CancellationToken,
    kind: RequestKind,
}

#[derive(PartialEq, Eq)]
enum RequestKind {
    Dialog,
    Plan(blake3::Hash),
    Rejected(ClaudeInboundError),
    Other,
}

// Unknown controls can arrive before the process answers initialize. Drive their replies
// on the same reader so it keeps taking withdrawals even when stdin is full.
struct DirectReplies {
    input: ClaudeInputWriter,
    pending: FuturesUnordered<BoxFuture<'static, bool>>,
    room: Arc<Semaphore>,
}

impl DirectReplies {
    // Each reply holds its byte budget through both the write and its echo. Charge at
    // least one request slot, including for a stream of tiny requests with no echoes.
    fn reject(
        &mut self,
        id: ClaudeInboundRequestId,
        error: ClaudeInboundError,
        bytes: usize,
    ) -> ControlFlow<(), Arc<OwnedSemaphorePermit>> {
        let cost = bytes.max(CLAUDE_OUTPUT_LINE_MAX_BYTES / SHORT_PROCESS_PENDING_LIMIT);
        let Ok(permit) =
            Arc::clone(&self.room).try_acquire_many_owned(u32::try_from(cost).unwrap_or(u32::MAX))
        else {
            return ControlFlow::Break(());
        };
        let permit = Arc::new(permit);
        let writing = Arc::clone(&permit);
        let input = self.input.clone();
        let withdrawn = id.withdrawn.clone();
        self.pending.push(
            async move {
                let _writing = writing;
                match input.write_answer(id, Err(error)).await {
                    ClaudeWriteAttempt::Written => true,
                    ClaudeWriteAttempt::Failed {
                        delivery: ClaudeWriteDelivery::Unsent,
                        ..
                    } => withdrawn.is_cancelled(),
                    ClaudeWriteAttempt::Failed { .. } => false,
                }
            }
            .boxed(),
        );
        ControlFlow::Continue(permit)
    }
}

/// What one process's output reader holds while it reads.
pub(crate) struct ClaudeOutputReader {
    // The process's pending control requests, which its answers settle.
    requests: ClaudeControlRequests,
    // Reads the process's control frames.
    control_frames: ClaudeControlFrameReader,
    // The ids of the process's own control requests not withdrawn, whose answers the daemon
    // writes and the process replays on its output, as it replays every input line it reads.
    asked_ids: HashMap<String, OpenRequest>,
    // Takes each frame and request in order.
    listener: Arc<dyn ClaudeProcessListener>,
    // A reset retires the original channel even before the session task sees the frame.
    reset: bool,
    // The session turn a lead `result` releases, for a session's process.
    turn_holds: Option<ClaudeTurnHolds>,
    // How many start-up hooks are running, which `initialize`'s wait does not count.
    startup_hooks: watch::Sender<usize>,
    // Asks the process to end when a line passes the ceiling or the output fails to read; gone
    // once the process's handle dropped, which kills it.
    ends: Weak<ChildEnds>,
    // The lines that were no frame, reported once per process.
    unmapped_lines: OnceReportedDiagnostics,
    // The provider session the process runs, named in each diagnostic.
    provider_session_id: String,
    // The account the process runs on, read at each diagnostic, so one after a switch names the
    // account it moved onto.
    account: ClaudeProcessAccount,
}

impl Drop for ClaudeOutputReader {
    fn drop(&mut self) {
        for request in self.asked_ids.values() {
            request.withdrawn.cancel();
            request.notes.close(None);
        }
    }
}

impl ClaudeOutputReader {
    /// A reader settling `requests`, handing frames and requests to `listener`, releasing
    /// `turn_holds`' turn at a turn-ending lead `result`, counting start-up hooks into
    /// `startup_hooks` and asking `ends` to end the process on a failed read; its diagnostics, and
    /// its control-frame reader's, name `provider_session_id` and `account` as it is at each one.
    pub(crate) fn new(
        requests: ClaudeControlRequests,
        listener: Arc<dyn ClaudeProcessListener>,
        turn_holds: Option<ClaudeTurnHolds>,
        startup_hooks: watch::Sender<usize>,
        ends: Weak<ChildEnds>,
        provider_session_id: String,
        account: ClaudeProcessAccount,
    ) -> Self {
        Self {
            requests,
            control_frames: ClaudeControlFrameReader::new(
                account.clone(),
                provider_session_id.clone(),
            ),
            asked_ids: HashMap::new(),
            listener,
            turn_holds,
            reset: false,
            startup_hooks,
            ends,
            unmapped_lines: OnceReportedDiagnostics::default(),
            provider_session_id,
            account,
        }
    }

    /// Mirror envelopes and unreadable frames never enter the raw message recorder.
    /// A failed read or an oversized ordinary frame stops the process.
    /// Returns true only for clean EOF without a single record.
    pub(crate) async fn read<Output: AsyncRead + Unpin>(
        mut self,
        output: Output,
        raw_messages: Arc<PortRegistration<Arc<dyn RawProviderMessages>>>,
        input: ClaudeInputWriter,
    ) -> bool {
        let mut empty = true;
        let codec = AnyDelimiterCodec::new_with_max_length(
            b"\n".to_vec(),
            Vec::new(),
            CLAUDE_OUTPUT_LINE_MAX_BYTES,
        );
        let mut lines = FramedRead::new(output, OutputLines(codec));
        let mut running_hooks = HashSet::new();
        let mut replies = DirectReplies {
            input,
            pending: FuturesUnordered::new(),
            room: Arc::new(Semaphore::new(CLAUDE_OUTPUT_LINE_MAX_BYTES)),
        };
        loop {
            let line = tokio::select! {
                biased;
                Some(written) = replies.pending.next(), if !replies.pending.is_empty() => {
                    if written {
                        continue;
                    }
                    self.stop_reader(DriverDiagnosticKind::ControlAnswerFailed, "could not write a control error to Claude Code");
                    return false;
                }
                line = lines.next() => line,
            };
            let Some(line) = line else { return empty };
            empty = false;
            match line {
                Ok(OutputLine::SkippedMirror) => {
                    self.unmapped_lines.report(&self.compose_record(
                        DriverDiagnosticKind::ProviderFrameOversized,
                        "oversized transcript batch skipped, some activity may be missing",
                        Some(CLAUDE_OUTPUT_LINE_MAX_BYTES),
                    ));
                }
                Ok(OutputLine::Frame(line)) => {
                    if self
                        .read_line(&line, &mut running_hooks, &raw_messages, &mut replies)
                        .await
                        .is_break()
                    {
                        self.stop_reader(
                            DriverDiagnosticKind::ControlOnlyReadFailed,
                            "the Claude Code process exceeded its pending output limit",
                        );
                        return false;
                    }
                }
                // The codec reads nothing more after its error, which is no clean end of output.
                Err(AnyDelimiterCodecError::MaxChunkLengthExceeded) => {
                    emit_driver_diagnostic(&self.compose_record(
                        DriverDiagnosticKind::ProviderFrameOversized,
                        "an output line passed the frame ceiling, so the process is asked to stop",
                        Some(CLAUDE_OUTPUT_LINE_MAX_BYTES),
                    ));
                    if let Some(ends) = self.ends.upgrade() {
                        ends.ask(ChildEnd::Stop);
                    }
                    return false;
                }
                // A process whose output cannot be read sends the session nothing more, so it is
                // ended rather than left running with its turn open.
                Err(AnyDelimiterCodecError::Io(error)) => {
                    tracing::warn!(
                        provider_session_id = self.provider_session_id.as_str(),
                        error = &error as &(dyn std::error::Error + 'static),
                        "the Claude Code process's output could not be read further, so the \
                         process is asked to stop"
                    );
                    if let Some(ends) = self.ends.upgrade() {
                        ends.ask(ChildEnd::Stop);
                    }
                    return false;
                }
            }
        }
    }

    fn stop_reader(&self, kind: DriverDiagnosticKind, reason: &str) {
        emit_driver_diagnostic(&self.compose_record(kind, reason, None));
        self.requests.close_on_exit(reason.to_owned());
        if let Some(ends) = self.ends.upgrade() {
            ends.ask(ChildEnd::Stop);
        }
    }

    async fn read_line(
        &mut self,
        line: &[u8],
        running_hooks: &mut HashSet<String>,
        raw_messages: &PortRegistration<Arc<dyn RawProviderMessages>>,
        replies: &mut DirectReplies,
    ) -> ControlFlow<()> {
        let stripped = line.strip_suffix(b"\r").unwrap_or(line);
        if stripped.iter().all(u8::is_ascii_whitespace) {
            return ControlFlow::Continue(());
        }
        let text = decode_inbound_json(stripped);
        // A mirror includes unrelated history and local paths. Only the session's reader
        // can select current helper messages. Never copy these batches into raw recording.
        let Some(frame) = ClaudeStreamFrameRead::read(&text) else {
            // An invalid routing field can hide a mirror from the normal classifier.
            self.unmapped_lines.report(&self.compose_record(
                DriverDiagnosticKind::UnmappedWireKind,
                "an unreadable output frame was dropped at the read loop",
                None,
            ));
            return ControlFlow::Continue(());
        };
        if frame.frame_type() == "transcript_mirror" {
            if !self.reset && self.turn_holds.is_some() {
                self.listener.take_frame(ClaudeStreamFrame {
                    text: text.into_owned(),
                    observation: frame.into_observation(),
                    callback: None,
                });
            }
            return ControlFlow::Continue(());
        }
        if self.reset && !frame.reports_lost_writes() {
            record_raw_provider_message(raw_messages, || DESCRIPTOR.provider_id(), line).await;
            return ControlFlow::Continue(());
        }
        if self.turn_holds.is_some() && frame.resets_conversation() {
            // Never wait for recording or a busy session task before revoking the writer.
            // Continue draining final disk warnings but leave the old turn to recovery.
            self.reset = true;
            if let Some(ends) = self.ends.upgrade() {
                ends.ask(ChildEnd::Stop);
            }
            replies.input.close();
            replies.pending.clear();
        }
        if let Some(reason) = frame.sandbox_refusal() {
            self.requests.note_sandbox_refusal(reason);
        }
        frame.report_declarations(&*self.listener);
        let output = self.listener.output();
        // Invalidate old answers before either raw recording or ordered delivery can wait.
        let event = match frame.frame_type() {
            "control_response" => {
                self.settle_answer(&text);
                None
            }
            "control_request" => self.control_frames.read_request(&text),
            "control_cancel_request" => self.control_frames.read_cancel(&text),
            _ => None,
        };
        let request = if let Some(event) = event {
            self.route_request(event, output, replies, text.len())?
        } else {
            None
        };
        // Kept as read, a line's carriage return with it.
        let record = record_raw_provider_message(raw_messages, || DESCRIPTOR.provider_id(), line);
        match (frame.frame_type(), output) {
            // Direct replies never enter a second listener.
            ("control_response", _)
            | (_, ClaudeProcessOutput::ControlReplies)
            | ("control_request" | "control_cancel_request", ClaudeProcessOutput::Frames) => {
                record.await;
            }
            ("control_request" | "control_cancel_request", ClaudeProcessOutput::OrderedStream) => {
                record.await;
                if let Some(event) = request {
                    self.listener.admit_arrival(
                        text.len(),
                        &mut self.asked_ids.keys(),
                        running_hooks,
                    )?;
                    self.listener.take_request(event);
                }
            }
            _ => {
                let startup = frame.startup_hook_change();
                let frame = ClaudeStreamFrame::read(text.into_owned(), frame, &*self.listener);
                record.await;
                if output == ClaudeProcessOutput::OrderedStream
                    && let Some(change) = startup
                {
                    self.count_startup_hook(change, running_hooks);
                }
                self.listener.admit_arrival(
                    frame.text.len(),
                    &mut self.asked_ids.keys(),
                    running_hooks,
                )?;
                if let Some(turn_holds) = &self.turn_holds {
                    release_ended_turn(
                        &*self.listener,
                        &turn_holds.routes,
                        turn_holds.session_id,
                        &frame,
                    );
                }
                self.listener.take_frame(frame);
            }
        }
        ControlFlow::Continue(())
    }

    fn route_request(
        &mut self,
        mut event: ClaudeInboundRequestEvent,
        output: ClaudeProcessOutput,
        replies: &mut DirectReplies,
        bytes: usize,
    ) -> ControlFlow<(), Option<ClaudeInboundRequestEvent>> {
        let mut direct = false;
        let previous = match &mut event {
            ClaudeInboundRequestEvent::Request(request) => {
                let wire = &request.request_id.wire;
                if output != ClaudeProcessOutput::OrderedStream {
                    match &request.body {
                        ClaudeInboundRequestBody::RequestUserDialog(_) => {
                            return ControlFlow::Continue(None);
                        }
                        ClaudeInboundRequestBody::Rejected(_) => {}
                        ClaudeInboundRequestBody::CanUseTool(_)
                        | ClaudeInboundRequestBody::HookCallback(_)
                        | ClaudeInboundRequestBody::McpMessage(_)
                        | ClaudeInboundRequestBody::Elicitation(_) => {
                            request.body =
                                ClaudeInboundRequestBody::Rejected(ClaudeInboundError::Unavailable);
                        }
                    }
                }
                let kind = RequestKind::of(&request.body);
                if let Some(active) = self.asked_ids.get(wire)
                    && active.kind == kind
                {
                    match kind {
                        // The dialog owner takes replays under the original token.
                        RequestKind::Dialog => {
                            request.request_id.withdrawn = active.withdrawn.clone();
                            return ControlFlow::Continue(Some(event));
                        }
                        // Sending a replay to the listener would retire the original hold.
                        RequestKind::Plan(_) | RequestKind::Rejected(_)
                            if !active.withdrawn.is_cancelled() =>
                        {
                            return ControlFlow::Continue(None);
                        }
                        RequestKind::Plan(_) | RequestKind::Rejected(_) | RequestKind::Other => {}
                    }
                }
                let reply = if let RequestKind::Rejected(error) = &kind {
                    direct = true;
                    Some(replies.reject(request.request_id.clone(), error.clone(), bytes)?)
                } else {
                    None
                };
                self.asked_ids.insert(
                    wire.clone(),
                    OpenRequest {
                        _reply: reply,
                        failure: request.request_id.failure.clone(),
                        notes: request.request_id.notes.clone(),
                        tool_withdrawal: if let ClaudeInboundRequestBody::McpMessage(message) =
                            &request.body
                        {
                            Some(message.withdrawal.clone())
                        } else {
                            None
                        },
                        withdrawn: request.request_id.withdrawn.clone(),
                        kind,
                    },
                )
            }
            ClaudeInboundRequestEvent::Cancel { request_id } => self.asked_ids.remove(request_id),
        };
        let replaced = previous
            .as_ref()
            .is_some_and(|old| !matches!(old.kind, RequestKind::Rejected(_)));
        if let Some(previous) = previous {
            if let Some(tool) = previous.tool_withdrawal {
                tool.cancel();
            }
            previous.withdrawn.cancel();
            previous.notes.close(None);
        }
        // A reused id retires the previous listener's hold even if this occurrence
        // was answered on the reader. A direct answer never reaches a second handler.
        if direct && let ClaudeInboundRequestEvent::Request(request) = event {
            return ControlFlow::Continue(replaced.then_some(ClaudeInboundRequestEvent::Cancel {
                request_id: request.request_id.wire,
            }));
        }
        ControlFlow::Continue(Some(event))
    }

    fn settle_answer(&mut self, text: &str) {
        let Some(answer) = self.control_frames.read_response(text) else {
            return;
        };
        // A late echo under a reused id must not remove a new withdrawal guard.
        if let Some(active) = self.asked_ids.get(&answer.request_id) {
            let failure = match &active.kind {
                RequestKind::Rejected(error) => Some(error),
                RequestKind::Dialog | RequestKind::Plan(_) | RequestKind::Other => {
                    active.failure.get()
                }
            };
            let matches = match failure {
                Some(error) => error.echoed(&answer.outcome),
                None => matches!(answer.outcome, ClaudeControlOutcome::Success(_)),
            };
            if !matches {
                return;
            }
        }
        // A replay acknowledges the original hook, never an outbound control request.
        if let Some(request) = self.asked_ids.remove(&answer.request_id) {
            request.notes.close(Some(&answer.outcome));
            return;
        }
        match self
            .requests
            .settle(&answer.request_id, answer.outcome, |subtype, reply| {
                self.listener.observe_answer(subtype, reply);
            }) {
            ClaudeControlSettlement::Settled
            | ClaudeControlSettlement::Late
            | ClaudeControlSettlement::Echoed => {}
            ClaudeControlSettlement::NeverIssued => self.control_frames.report_unissued_answer(),
        }
    }

    fn count_startup_hook(
        &self,
        change: ClaudeStartupHookChange,
        running_hooks: &mut HashSet<String>,
    ) {
        let is_changed = match change {
            ClaudeStartupHookChange::Started(hook_id) => running_hooks.insert(hook_id),
            ClaudeStartupHookChange::Ended(hook_id) => running_hooks.remove(&hook_id),
        };
        if is_changed {
            self.startup_hooks.send_replace(running_hooks.len());
        }
    }

    fn compose_record(
        &self,
        kind: DriverDiagnosticKind,
        disposition_reason: &str,
        limit: Option<usize>,
    ) -> DriverDiagnosticRecord {
        let mut details = Map::new();
        details.insert(
            "providerSessionId".to_owned(),
            self.provider_session_id.clone().into(),
        );
        if let Some(limit) = limit {
            details.insert("limit".to_owned(), limit.into());
        }
        DriverDiagnosticRecord {
            provider: DESCRIPTOR.provider_id(),
            provider_account_id: self.account.read(),
            kind,
            raw_wire_type: None,
            disposition_reason: disposition_reason.to_owned(),
            details,
        }
    }
}

impl RequestKind {
    fn of(body: &ClaudeInboundRequestBody) -> Self {
        if let ClaudeInboundRequestBody::Rejected(error) = body {
            return Self::Rejected(error.clone());
        }
        if matches!(body, ClaudeInboundRequestBody::RequestUserDialog(_)) {
            return Self::Dialog;
        }
        if let ClaudeInboundRequestBody::CanUseTool(ask) = body
            && let Some(plan) = &ask.plan
        {
            // Keep a fixed-size identity for the call, its agent and the proposal. Formatting
            // and unrelated permission fields can change when the same request is replayed.
            let mut hash = blake3::Hasher::new();
            serde_json::to_writer(&mut hash, &(&ask.tool_use_id, &ask.agent_id, plan))
                .expect("the plan and request identifiers serialize into a hash");
            return Self::Plan(hash.finalize());
        }
        Self::Other
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, Weak};
    use std::time::Duration;

    use sidekicks_platforms::ChildEnd;
    use sidekicks_provider::child_ending::ChildEnds;
    use sidekicks_provider::driver::diagnostics::RecordedEvents;
    use sidekicks_provider::driver::ports::DriverPorts;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::watch;

    use super::{CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeInputWriter, ClaudeOutputReader};
    use crate::session::control_requests::ClaudeControlRequests;
    use crate::session::process::account::ClaudeProcessAccount;
    use crate::session::process::{ClaudeProcessEnd, ClaudeProcessListener, ClaudeStreamFrame};
    use crate::session::transport::control::ClaudeControlSubtype;
    use crate::session::transport::inbound::ClaudeInboundRequestEvent;
    use crate::session::transport::user_message::ClaudeWriteAttempt;
    // Keeps the frames it takes and never hands them on, as a session task blocked in a dispatch.
    #[derive(Default)]
    struct HeldFrames(Mutex<Vec<String>>);

    impl ClaudeProcessListener for HeldFrames {
        fn take_frame(&self, frame: ClaudeStreamFrame) {
            self.0
                .lock()
                .expect("the test's lock is never held across a panic")
                .push(frame.text);
        }

        fn take_request(&self, _event: ClaudeInboundRequestEvent) {}

        fn take_exit(&self, _end: ClaudeProcessEnd) {}

        fn is_turn_ending(&self, _frame: &ClaudeStreamFrame) -> bool {
            true
        }
    }

    fn reader(
        requests: ClaudeControlRequests,
        listener: Arc<HeldFrames>,
        ends: Weak<ChildEnds>,
    ) -> ClaudeOutputReader {
        ClaudeOutputReader::new(
            requests,
            listener,
            None,
            watch::channel(0).0,
            ends,
            "conversation".to_owned(),
            ClaudeProcessAccount::default(),
        )
    }

    // Killed by handing a control answer to the listener behind the frames instead of settling it
    // on the reader: the request then waits on a task that never takes it.
    #[tokio::test(start_paused = true)]
    async fn a_control_answer_settles_while_the_frames_before_it_wait() {
        let requests = ClaudeControlRequests::new(Arc::new(|_request_id: &str| {}));
        let pending = requests
            .open(ClaudeControlSubtype::GetSettings)
            .expect("an open table takes a request");
        let listener = Arc::new(HeldFrames::default());
        let (mut provider, output) = tokio::io::duplex(4096);
        provider
            .write_all(
                format!(
                    "{}\n{}\n",
                    r#"{"type":"system","subtype":"status"}"#,
                    format_args!(
                        concat!(
                            r#"{{"type":"control_response","response":{{"subtype":"success","#,
                            r#""request_id":"{}","response":{{}}}}}}"#,
                        ),
                        pending.request_id()
                    ),
                )
                .as_bytes(),
            )
            .await
            .expect("the pipe takes the lines");
        drop(provider);
        reader(requests, Arc::clone(&listener), Weak::new())
            .read(
                output,
                DriverPorts::new().raw_provider_messages,
                ClaudeInputWriter::start(tokio::io::sink()),
            )
            .await;

        let answer = pending
            .answer_within(ClaudeWriteAttempt::Written, Duration::from_secs(1))
            .await;
        assert!(
            answer.is_ok(),
            "the answer settled on the reader: {answer:?}"
        );
        assert_eq!(
            listener
                .0
                .lock()
                .expect("the test's lock is never held across a panic")
                .len(),
            1,
            "only the stream frame reached the listener"
        );
    }

    // Killed by reading lines with no ceiling: the reader then waits for the line's end and never
    // records the diagnostic or asks the process to stop.
    #[test]
    fn a_line_past_the_ceiling_is_recorded_and_ends_the_process() {
        let recorded = RecordedEvents::default();
        let (ends_sender, ends) = ChildEnds::new();
        let ends_sender = Arc::new(ends_sender);
        recorded.record_during(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a test runtime builds")
                .block_on(async {
                    let (mut provider, output) = tokio::io::duplex(64 * 1024);
                    let writing = tokio::spawn(async move {
                        let chunk = vec![b'a'; 1024 * 1024];
                        let mut written = 0;
                        while written <= CLAUDE_OUTPUT_LINE_MAX_BYTES {
                            if provider.write_all(&chunk).await.is_err() {
                                return;
                            }
                            written += chunk.len();
                        }
                    });
                    reader(
                        ClaudeControlRequests::new(Arc::new(|_request_id: &str| {})),
                        Arc::new(HeldFrames::default()),
                        Arc::downgrade(&ends_sender),
                    )
                    .read(
                        output,
                        DriverPorts::new().raw_provider_messages,
                        ClaudeInputWriter::start(tokio::io::sink()),
                    )
                    .await;
                    writing
                        .await
                        .expect("the writer ends once the reader is gone");
                });
        });
        assert_eq!(
            recorded.counters(),
            vec!["driver.process.frameOversized".to_owned()]
        );
        assert_eq!(*ends.borrow(), Some(ChildEnd::Stop));
    }
}
