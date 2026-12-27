//! What a conversation's channel records do to its session's running set: a wrapper's start pairs
//! it with its row and with the provider's noted tool call of its line, which its capture window
//! names. The daemon acknowledges it at once, then sends `go` after any capture and memory
//! limit are ready. The file its command's standard output writes to is tailed as that row's
//! output once it pairs, its terminal's readings feed the row's waiting checks, its exit settles
//! the row's exit code and closes its window, and an askpass's prompt opens on the row of the
//! wrapper above it, answered empty at once where no wrapper is. A wrapper started under another,
//! or relaying a command, is answered `go` and pairs with no noted call; one under another pairs
//! with nothing. A wrapper is let go at its exit, or at its process's end where it died before
//! saying so or is nested; an askpass at its process's end, which closes its prompt where no one
//! answered it.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::Arc;

use sidekicks_contracts::command::ExitCode;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeSignedInt;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_platforms::{
    FileAppendWatch, FolderArrivalWatch, InputTerminal, exit_code_from_status,
};
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_std::utf8_stream::Utf8StreamDecoder;
use sidekicks_workspace::askpass_prompt::is_masked_prompt;
use sidekicks_workspace::git::process::attribution::CommandOwner;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;

use super::endpoint::{CommandEndpoint, CommandWatch, Watch};
use super::guest::{Event, Operation};
use super::memory::CommandMemoryLimit;
use super::prefix::Permit;
use crate::command::channel::{DaemonRequest, PartyId, PartyRecord, ReceivedRecord};
use crate::command::running_set::{PromptAnswer, RunningCommandSets, WrapperCommand};
use crate::command::waiting_checks::{InputWaitReader, WaitingChecks, WaitingState};
use crate::port::command_capture::{
    CommandCapture, CommandWindowEnd, CommandWindowOpenError, CommandWindowStart,
};

use crate::process_identity::ProviderProcessIdentity;

/// What the daemon holds of one wrapper while its command runs.
struct FollowedWrapper {
    /// Set once the command exited, which ends the output's tail after its last bytes.
    exited: watch::Sender<bool>,
    tail: Option<JoinHandle<()>>,
    checks: Option<WaitingChecks>,
    last_output_tail: String,
    /// Waits for the wrapper's process to end, which lets the wrapper go where it said nothing.
    process_end: Option<JoinHandle<()>>,
    /// Which watch still owns this admission after repeated records.
    following: u64,
    /// The calls on its command's capture window, which the window's own task makes in order;
    /// `None` where it has no window or the window was closed. Dropped unclosed, the window
    /// closes untold.
    window: Option<mpsc::UnboundedSender<WindowCall>>,
    /// Whether the wrapper said its command began.
    has_begun: bool,
}

/// A call on a command's capture window, in the order its wrapper's records came.
enum WindowCall {
    /// The command began, covered or not.
    Began { is_covered: bool },
    /// The command ended as this says; the window's last call.
    Close(CommandWindowEnd),
}

// Both a protected prefix and an askpass hold a party until the process ends.
// An agent prefix becomes an ordinary wrapper only on a subsequent Starting.
struct FollowedHelper {
    wrapper: Option<PartyId>,
    _decision: Option<AbortOnDropHandle<()>>,
    native: Option<([u8; 32], NotedWrapperCall, Permit)>,
    _process_end: Option<AbortOnDropHandle<()>>,
    following: u64,
}

/// A followed party whose process ended: its id and which following of that id it was.
type EndedParty = (PartyId, u64);

/// The call paired to a wrapper, including its caller as observed before the process started.
#[derive(Debug, PartialEq, Eq)]
pub struct NotedWrapperCall {
    /// The provider's id of the call.
    pub tool_call_id: ToolCallId,
    /// The admitted caller, if uniquely known.
    pub executing_run_id: Option<RunId>,
}

/// The provider's tool calls noted before the wrapper that runs each one starts, which a line's
/// start pairs with.
pub trait NotedWrapperCalls: Send + Sync {
    /// Consume one uniquely identified pending call of this process. No command
    /// text is released to the channel until both the note and isolation match.
    fn take_native_wrapper(
        &self,
        session_id: SessionId,
        process: ProviderProcessIdentity,
        line: &[u8; 32],
    ) -> Option<NotedWrapperCall>;

    /// Records a wrapper start for `line` in `session_id`, returning the tool call only when
    /// the provider's notes establish a unique match.
    fn pair_started_wrapper(&self, session_id: SessionId, line: &str) -> Option<NotedWrapperCall>;
}

/// How a channel's lines are captured: the capture each line's command opens a window on, once
/// registered, and the provider's noted calls each line's start pairs with, `None` where the
/// provider notes none.
#[derive(Clone)]
pub struct LineCapture {
    /// The capture each line's command opens a window on.
    pub capture: Arc<PortRegistration<Arc<dyn CommandCapture>>>,
    /// The calls each line's start pairs with.
    pub noted_calls: Option<Arc<dyn NotedWrapperCalls>>,
}

/// One channel's follower: what its records reach, and the wrappers it holds.
struct RecordFollower {
    session_id: SessionId,
    /// The run the channel's process runs alone; `None` for the session's own process.
    apart_run: Option<RunId>,
    channel: Arc<CommandEndpoint>,
    set: Arc<RunningCommandSets>,
    waits: Arc<dyn InputWaitReader>,
    /// How each line is paired and captured.
    line_capture: LineCapture,
    wrappers: HashMap<PartyId, FollowedWrapper>,
    helpers: HashMap<PartyId, FollowedHelper>,
    /// Takes each followed party whose process ended, at most one entry per party followed.
    process_ended: mpsc::UnboundedSender<EndedParty>,
    /// How many parties were followed so far, which numbers each following.
    followings: u64,
}

/// Follows `channel`'s records, which `watch` made before the provider started reports, into
/// `session_id`'s rows in `set` of the process the channel serves, the one that runs `apart_run`
/// alone or, for `None`, the session's own, the waiting checks reading through `waits` and each
/// line paired and captured through `line_capture`, until the watch fails, with its error.
pub async fn follow_channel_records(
    session_id: SessionId,
    apart_run: Option<RunId>,
    endpoint: impl Into<CommandEndpoint>,
    watch: impl Into<CommandWatch>,
    set: Arc<RunningCommandSets>,
    waits: Arc<dyn InputWaitReader>,
    line_capture: LineCapture,
) -> io::Result<()> {
    let channel = Arc::new(endpoint.into());
    // Bounded by the parties followed: each sends its end once, and its watch is stopped when an
    // `Exited` lets it go first.
    let (process_ended, mut ended_parties) = mpsc::unbounded_channel();
    let mut follower = RecordFollower {
        session_id,
        apart_run,
        channel,
        set,
        waits,
        line_capture,
        wrappers: HashMap::new(),
        helpers: HashMap::new(),
        process_ended,
        followings: 0,
    };
    let mut watch = match watch.into().0 {
        Watch::Guest(mut stream) => loop {
            match stream.read_reply::<Event>().await? {
                Event::Record(record) => follower.take_record(record).await,
                Event::End(party) => {
                    if follower.wrappers.contains_key(&party) {
                        follower.release(party).await;
                    } else if follower.helpers.contains_key(&party) {
                        follower.helper_ended(party).await;
                    }
                }
                Event::Waiting(party, is_waiting, is_echo_off) => {
                    if follower.wrappers.contains_key(&party) {
                        follower.set.waiting_read(
                            session_id,
                            party,
                            WaitingState {
                                is_waiting,
                                is_echo_off,
                            },
                        );
                    }
                }
            }
        },
        Watch::Local(watch) => watch,
    };
    loop {
        tokio::select! {
            arrivals = watch.next_arrivals() => {
                for received in follower.channel.local().expect("native watch").take_records(arrivals?).await {
                    follower.take_record(received).await;
                }
            }
            Some((party, following)) = ended_parties.recv() => {
                follower.process_ended(&mut watch, party, following).await?;
            }
        }
    }
}

impl RecordFollower {
    // Applies one record to the set.
    async fn take_record(&mut self, received: ReceivedRecord) {
        let session_id = self.session_id;
        let party = received.party;
        match received.record {
            PartyRecord::Prefix {
                proof,
                agent_line,
                negotiation,
            } => {
                let Some(origin) = received.prefix else {
                    return;
                };
                let channel = Arc::clone(&self.channel);
                let native = agent_line.and_then(|line| {
                    let (process, permit) = channel.native_owner(origin)?;
                    let notes = self.line_capture.noted_calls.as_ref()?;
                    let call = notes.take_native_wrapper(session_id, process, &line)?;
                    Some((line, call, permit))
                });
                let permit = native.as_ref().map(|entry| entry.2);
                let answer = tokio::spawn(async move {
                    channel
                        .answer_prefix(party, origin, proof, permit, negotiation)
                        .await;
                });
                self.follow_helper(party, None, Some(AbortOnDropHandle::new(answer)), native);
            }
            PartyRecord::Starting {
                command,
                stdout_path,
                process,
            } => {
                let native = self.helpers.remove(&party).and_then(|helper| helper.native);
                // Only an agent's own line pairs and is captured: a relayed command is captured by
                // its relay, and a wrapper under another runs part of that one's command.
                let is_line = !received.is_nested && process.is_none();
                // Match only against this channel's notes, even if no capture is registered.
                let notes = self.line_capture.noted_calls.as_ref().filter(|_| is_line);
                let (noted, permit) = if received.prefix.is_some() {
                    let Some((_, call, permit)) = native.filter(|(digest, ..)| {
                        is_line && digest == blake3::hash(command.as_bytes()).as_bytes()
                    }) else {
                        send_request(&self.channel, party, &DaemonRequest::Stop {}).await;
                        return;
                    };
                    (Some(call), Some(permit))
                } else {
                    (
                        notes.and_then(|calls| calls.pair_started_wrapper(session_id, &command)),
                        None,
                    )
                };
                send_request(&self.channel, party, &DaemonRequest::Acknowledged {}).await;
                let run_id = noted.as_ref().and_then(|call| call.executing_run_id);
                // A nested wrapper inherits its command's budget, including the parent.
                let limit = self
                    .set
                    .memory_cap
                    .as_ref()
                    .filter(|_| !received.is_nested)
                    .and_then(|limits| limits.for_command(session_id, &command));
                let capture = self.line_capture.capture.port().filter(|_| is_line);
                let window = if let Some(capture) = capture {
                    Some(open_window(
                        Arc::clone(capture),
                        CommandWindowStart {
                            session_id,
                            apart_run: self.apart_run,
                            executing_run_id: run_id,
                            command: command.clone(),
                            tool_call_id: noted.as_ref().map(|call| call.tool_call_id.clone()),
                        },
                        party,
                        Arc::clone(&self.channel),
                        permit,
                        limit,
                    ))
                } else {
                    let owner = run_id.map(|run_id| CommandOwner { session_id, run_id });
                    if let Some(limit) = limit {
                        // Other parties must still be able to stop or ask while the OS replies.
                        let channel = Arc::clone(&self.channel);
                        tokio::spawn(async move {
                            release_command(&channel, party, permit, Some(limit), owner).await;
                        });
                    } else {
                        release_command(&self.channel, party, permit, None, owner).await;
                    }
                    None
                };
                // A wrapper under another pairs with no row and shows no output, and is followed
                // only until its process ends.
                let paired = (!received.is_nested).then(|| {
                    // A missing or ambiguous match cannot route output or input by line alone.
                    let command = match process {
                        Some(process) => WrapperCommand::Process(process),
                        None if notes.is_some() => WrapperCommand::ToolCall(noted),
                        None => WrapperCommand::Line(command),
                    };
                    self.set.wrapper_started(
                        session_id,
                        party,
                        self.apart_run,
                        command,
                        Arc::downgrade(&self.channel),
                    )
                });
                let (exited, ended) = watch::channel(false);
                let tail = paired.zip(stdout_path).map(|(paired, path)| {
                    let set = Arc::clone(&self.set);
                    if self.channel.guest().is_some() {
                        let channel = Arc::clone(&self.channel);
                        tokio::spawn(async move {
                            if let Err(error) = tail_guest_output(channel,set,session_id,party,paired,ended).await {
                                tracing::warn!(%error, "a guest command's output could not be read");
                            }
                        })
                    } else {
                        tokio::spawn(tail_output(path, set, session_id, party, paired, ended))
                    }
                });
                let (following, process_end) = self.watch_process_end(party);
                self.wrappers.insert(
                    party,
                    FollowedWrapper {
                        exited,
                        tail,
                        checks: None,
                        last_output_tail: String::new(),
                        process_end,
                        following,
                        window,
                        has_begun: false,
                    },
                );
            }
            PartyRecord::Began { is_covered } => {
                if let Some(wrapper) = self.wrappers.get_mut(&party) {
                    wrapper.has_begun = true;
                    if let Some(window) = &wrapper.window {
                        // The window's task stops reading only once its open failed, when the
                        // command has no window to tell.
                        window
                            .send(WindowCall::Began { is_covered })
                            .unwrap_or_default();
                    }
                }
            }
            PartyRecord::Terminal {
                device,
                master,
                output_tail,
            } => {
                let Some(wrapper) = self.wrappers.get_mut(&party) else {
                    return;
                };
                let checks = wrapper.checks.get_or_insert_with(|| {
                    let set = Arc::clone(&self.set);
                    WaitingChecks::start(Arc::clone(&self.waits), move |state| {
                        set.waiting_read(session_id, party, state);
                    })
                });
                if output_tail != wrapper.last_output_tail {
                    checks.output_printed();
                    wrapper.last_output_tail.clone_from(&output_tail);
                }
                checks.terminal_read(InputTerminal { device, master }, output_tail);
            }
            PartyRecord::InputWait {
                is_waiting,
                should_mask_input,
            } => {
                if self.wrappers.contains_key(&party) {
                    self.set.waiting_read(
                        session_id,
                        party,
                        WaitingState {
                            is_waiting,
                            is_echo_off: should_mask_input,
                        },
                    );
                }
            }
            PartyRecord::Exited { exit_code, signal } => {
                let row_exit_code: Option<ExitCode> =
                    exit_code.and_then(|code| SafeSignedInt::new(exit_code_from_status(code)));
                self.set.wrapper_exited(session_id, party, row_exit_code);
                // A wrapper ended before it began, killed while it waited for its `go`, ran
                // nothing, and its release closes its window unrun.
                if self
                    .wrappers
                    .get(&party)
                    .is_some_and(|wrapper| wrapper.has_begun)
                {
                    self.close_window(party, CommandWindowEnd::Exited { exit_code, signal });
                }
                self.release(party).await;
            }
            PartyRecord::Warning { message } => {
                tracing::warn!(
                    %party,
                    message,
                    "a command's party could not do what it meant to"
                );
            }
            PartyRecord::Stopped {} => {
                tracing::debug!(
                    %party,
                    "a command wrapper stopped its command at the daemon's stop"
                );
                if self
                    .wrappers
                    .get(&party)
                    .is_some_and(|wrapper| !wrapper.has_begun)
                {
                    self.close_window(party, CommandWindowEnd::Unrun);
                }
            }
            PartyRecord::Asking {} => {
                send_request(&self.channel, party, &DaemonRequest::Acknowledged {}).await;
                let prompt = received.first_argument.and_then(NonEmptyText::new);
                let channel = Arc::clone(&self.channel);
                // The askpass is forgotten once its process ends, after it read its answer.
                let answer = PromptAnswer::new(move |text| {
                    tokio::spawn(async move {
                        send_request(&channel, party, &DaemonRequest::Answer { text }).await;
                    });
                });
                // A prompt with no wrapper to show it on is answered empty as `answer` drops.
                if let Some((wrapper, prompt)) = received.wrapper.zip(prompt) {
                    let is_masked = is_masked_prompt(prompt.as_str());
                    self.set
                        .prompt_opened(session_id, wrapper, party, prompt, is_masked, answer);
                }
                self.follow_helper(party, received.wrapper, None, None);
            }
        }
    }

    fn follow_helper(
        &mut self,
        party: PartyId,
        wrapper: Option<PartyId>,
        decision: Option<AbortOnDropHandle<()>>,
        native: Option<([u8; 32], NotedWrapperCall, Permit)>,
    ) {
        let (following, process_end) = self.watch_process_end(party);
        self.helpers.insert(
            party,
            FollowedHelper {
                wrapper,
                following,
                _decision: decision,
                native,
                _process_end: process_end.map(AbortOnDropHandle::new),
            },
        );
    }

    // Closes the wrapper `party`'s capture window, where it has one still open, as `end` says.
    fn close_window(&mut self, party: PartyId, end: CommandWindowEnd) {
        if let Some(window) = self
            .wrappers
            .get_mut(&party)
            .and_then(|wrapper| wrapper.window.take())
        {
            // The window's task stops reading only once its open failed, when there is no window
            // to close.
            window.send(WindowCall::Close(end)).unwrap_or_default();
        }
    }

    // Lets `party` go once the process of its following numbered `following` ended, after the
    // records it wrote before its end, which are in the folder by now. Fails when `watch` cannot
    // read the folder.
    async fn process_ended(
        &mut self,
        watch: &mut FolderArrivalWatch,
        party: PartyId,
        following: u64,
    ) -> io::Result<()> {
        for received in self
            .channel
            .local()
            .expect("native watch")
            .take_records(watch.arrivals_now().await?)
            .await
        {
            self.take_record(received).await;
        }
        // The final records may have ended or replaced the watch already.
        if self
            .wrappers
            .get(&party)
            .is_some_and(|wrapper| wrapper.following == following)
        {
            self.release(party).await;
        } else if self
            .helpers
            .get(&party)
            .is_some_and(|askpass| askpass.following == following)
        {
            self.helper_ended(party).await;
        }
        Ok(())
    }

    // Numbers a new following of `party` and sends its id with that number to the follower once
    // its process, pinned at its admission, ends.
    fn watch_process_end(&mut self, party: PartyId) -> (u64, Option<JoinHandle<()>>) {
        self.followings += 1;
        let following = self.followings;
        let Some(process) = self
            .channel
            .local()
            .and_then(|channel| channel.party_process(party))
        else {
            return (following, None);
        };
        let process_ended = self.process_ended.clone();
        let process_end = tokio::spawn(async move {
            match process.wait_for_end().await {
                Ok(()) => process_ended.send((party, following)).unwrap_or_default(),
                Err(error) => tracing::warn!(
                    %party,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a command party's process end could not be watched"
                ),
            }
        });
        (following, Some(process_end))
    }

    // Lets the helper `party` go once its process ended: its prompt, which no one can answer any
    // more, closed, and its place on the channel forgotten.
    async fn helper_ended(&mut self, party: PartyId) {
        if let Some(askpass) = self.helpers.remove(&party)
            && let Some(wrapper) = askpass.wrapper
        {
            self.set.prompt_ended(self.session_id, wrapper, party);
        }
        self.channel.forget_party(party).await;
    }

    // Lets the wrapper `party` go: a window it still holds closed unrun where its command never
    // began, its output read to the end, its checks stopped, its row's pairing and its place on
    // the channel forgotten.
    async fn release(&mut self, party: PartyId) {
        if self
            .wrappers
            .get(&party)
            .is_some_and(|wrapper| !wrapper.has_begun)
        {
            self.close_window(party, CommandWindowEnd::Unrun);
        }
        if let Some(wrapper) = self.wrappers.get_mut(&party) {
            if let Some(process_end) = wrapper.process_end.take() {
                process_end.abort();
            }
            wrapper.exited.send_replace(true);
            // Retain the handles until the tail finishes so cancellation still cleans them up.
            if let Some(tail) = &mut wrapper.tail
                && let Err(error) = tail.await
            {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a command's output tail ended abnormally"
                );
            }
        }
        self.wrappers.remove(&party);
        self.set.wrapper_ended(self.session_id, party);
        self.channel.forget_party(party).await;
    }
}

impl Drop for RecordFollower {
    // Aborting a staged review or losing a channel ends its watches and releases every
    // pairing. Dropping an unfinished window reports an unknown end to its capture task.
    fn drop(&mut self) {
        for (party, wrapper) in self.wrappers.drain() {
            if let Some(watch) = wrapper.process_end {
                watch.abort();
            }
            if let Some(tail) = wrapper.tail {
                tail.abort();
            }
            self.set.wrapper_ended(self.session_id, party);
        }
    }
}

// The capture and the command must see the same admission, even if the capture failed.
async fn release_command(
    channel: &CommandEndpoint,
    party: PartyId,
    permit: Option<Permit>,
    limit: Option<CommandMemoryLimit>,
    owner: Option<CommandOwner>,
) {
    let memory_group = match limit {
        Some(limit) => limit.prepare(channel, party).await,
        None => None,
    };
    send_request(
        channel,
        party,
        &DaemonRequest::Go {
            permit,
            memory_group,
            owner,
        },
    )
    .await;
}

// Opens `start`'s capture window on a task of its own, which answers `party`, the wrapper, `go`
// once the open settled, opened or not, then makes the window's calls in the order they are sent,
// and closes it untold where they end unclosed. Bounded by the wrapper's records: one `Began` and
// one close. The open has no bound of its own: one that never settles holds the wrapper at its
// wait for `go` until the daemon stops or the wrapper is killed, and this task until the daemon
// stops.
fn open_window(
    capture: Arc<dyn CommandCapture>,
    start: CommandWindowStart,
    party: PartyId,
    channel: Arc<CommandEndpoint>,
    permit: Option<Permit>,
    limit: Option<CommandMemoryLimit>,
) -> mpsc::UnboundedSender<WindowCall> {
    let (calls, mut waiting_calls) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let owner = start.executing_run_id.map(|run_id| CommandOwner {
            session_id: start.session_id,
            run_id,
        });
        let opened = capture.open_window(start).await;
        release_command(&channel, party, permit, limit, owner).await;
        let window = match opened {
            Ok(window) => window,
            Err(CommandWindowOpenError::Refused(refusal)) => {
                tracing::debug!(
                    %party,
                    error = &refusal as &(dyn std::error::Error + 'static),
                    "a command runs with no capture window to cover"
                );
                return;
            }
            Err(error @ CommandWindowOpenError::CaptureFailed(_)) => {
                tracing::warn!(
                    %party,
                    error = &error as &(dyn std::error::Error + 'static),
                    "a command runs with no capture window"
                );
                return;
            }
        };
        while let Some(call) = waiting_calls.recv().await {
            match call {
                WindowCall::Began { is_covered } => {
                    capture.command_began(&window, is_covered).await;
                }
                WindowCall::Close(end) => return capture.close_window(window, end).await,
            }
        }
        capture.close_window(window, CommandWindowEnd::Untold).await;
    });
    calls
}

// Sends `request` to `party`, logging a failure: a wrapper never sent its `go` runs uncovered once
// its own wait ends, which after an acknowledgment is when its requests can no longer be read.
async fn send_request(channel: &CommandEndpoint, party: PartyId, request: &DaemonRequest) {
    if let Err(error) = channel.send_request(party, request).await {
        tracing::warn!(
            error = &error as &(dyn std::error::Error + 'static),
            "a command channel's request could not be written"
        );
    }
}

// The guest holds the file open until pairing. Finish by requesting its final drain and
// consuming all remaining bytes on the same stream.
async fn tail_guest_output(
    channel: Arc<CommandEndpoint>,
    set: Arc<RunningCommandSets>,
    session_id: SessionId,
    party: PartyId,
    mut paired: watch::Receiver<bool>,
    mut ended: watch::Receiver<bool>,
) -> io::Result<()> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = channel
        .guest()
        .expect("guest channel")
        .open(Operation::Tail(party))
        .await?;
    stream.read_reply::<()>().await?;
    tokio::select! {
        biased;
        result = paired.wait_for(|state| *state) => if result.is_err() {return Ok(());},
        _ = ended.wait_for(|state| *state) => return Ok(()),
    }
    stream.reply(&()).await?;
    let mut decoder = Utf8StreamDecoder::default();
    let mut bytes = vec![0; sidekicks_std::output_tail::OUTPUT_CHUNK_BYTES];
    let mut finishing = false;
    loop {
        tokio::select! {
            has_exited = async { ended.wait_for(|state| *state).await.is_ok() }, if !finishing => {
                if !has_exited {return Ok(());}
                finishing = true;
                stream.write_u8(1).await?;
            }
            result = stream.read(&mut bytes) => {
                let count = result?;
                if count == 0 { break; }
                decoder.push(&bytes[..count], |text| set.wrapper_output(session_id,party,text));
            }
        }
    }
    decoder.finish(|text| set.wrapper_output(session_id, party, text));
    Ok(())
}

// Tails the file at `path` as the wrapper `party`'s output, from its first byte once the wrapper
// pairs with its row, until its command exited and its last bytes are read; the file held open
// from the start is what holds the output before the pairing. A file shorter than what was read,
// after the end, is the end of the output; a wrapper that ends unpaired has no output to show.
async fn tail_output(
    path: PathBuf,
    set: Arc<RunningCommandSets>,
    session_id: SessionId,
    party: PartyId,
    mut paired: watch::Receiver<bool>,
    mut ended: watch::Receiver<bool>,
) {
    let mut decoder = Utf8StreamDecoder::default();
    let publish = |bytes: &[u8], decoder: &mut Utf8StreamDecoder| {
        decoder.push(bytes, |text| {
            set.wrapper_output(session_id, party, text);
        });
    };
    let mut file = match FileAppendWatch::watch(&path).await {
        Ok(file) => file,
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "a command's output file could not be watched"
            );
            return;
        }
    };
    tokio::select! {
        biased;
        is_paired = paired.wait_for(|is_paired| *is_paired) => if is_paired.is_err() {
            return;
        },
        _ = ended.wait_for(|has_exited| *has_exited) => return,
    }
    loop {
        tokio::select! {
            biased;
            has_exited = async { ended.wait_for(|has_exited| *has_exited).await.is_ok() } => {
                if has_exited {
                    drain(&mut file, &mut decoder, &publish).await;
                }
                break;
            }
            appended = file.next_appended() => match appended {
                Ok(bytes) => publish(&bytes, &mut decoder),
                Err(error) => {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "a command's output file could not be read"
                    );
                    break;
                }
            },
        }
    }
    decoder.finish(|text| set.wrapper_output(session_id, party, text));
}

// Reads the bytes left in `file` once its writer ended.
async fn drain(
    file: &mut FileAppendWatch,
    decoder: &mut Utf8StreamDecoder,
    publish: &impl Fn(&[u8], &mut Utf8StreamDecoder),
) {
    loop {
        match file.drain().await {
            Ok(bytes) if bytes.is_empty() => return,
            Ok(bytes) => publish(&bytes, decoder),
            Err(error) if error.kind() == ErrorKind::InvalidData => return,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "a command's last output could not be read"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
