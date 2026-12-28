//! A command between the shell's own start and end marks. Its row, rendered text and input
//! remain live even when no callback is waiting on it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::command::{CommandId, CommandOutputId, ExitCode};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::command::running_set::shell::ShellCommandControl;
use sidekicks_provider::command::running_set::{
    CommandInput, RunningCommandSets, mint_output_id, takes_no_input,
};
use sidekicks_provider::command::waiting_checks::WaitingChecks;
use sidekicks_provider::driver::agent_tools::SHELL_ANSWER_CHARACTERS;
use sidekicks_provider::port::running_command_publisher::CommandStart;
use sidekicks_provider::run::posture::SharedShellAccess;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::utf8_stream::Utf8StreamDecoder;
use sidekicks_terminal::ShellConsole;
use sidekicks_terminal::command_output::{CommandOutput, CommandOutputRead};
use tokio::sync::watch;

use crate::control_lease::ShellConnection;
use crate::integration::marks::ShellMark;
use crate::output::stream::ShellOutputSource as _;
use crate::record::ShellRecord;
use crate::resize::ShellSize;
use crate::write::run_command::{ShellCommandEnd, ShellRunCommand};

const WAIT: Duration = Duration::from_secs(120);

/// One call's answer. Only an ended command can be collected for the last time.
pub struct ShellAnswer {
    /// The words sent back to the model.
    pub words: String,
    /// Whether this collected the command's end.
    pub ended: bool,
    /// Whether the shell failed to run the line.
    pub failed: bool,
}

/// A command in a single terminal. The running set owns it while it runs and the callback
/// server keeps an uncollected answer until its run ends.
pub struct ShellCommand {
    /// Identity and attribution on the running row.
    pub(crate) start: CommandStart,
    /// The occurrence held through the lease, including before submission.
    pub(crate) output_id: CommandOutputId,
    /// The shell that received this line.
    pub terminal_id: TerminalId,
    /// The level and run under which the caller was allowed to send this command.
    pub(crate) access: SharedShellAccess,
    shell: Weak<ShellRecord>,
    running: Weak<RunningCommandSets>,
    output: Mutex<Output>,
    /// The first end observed for this command, before further jobs can replace the shell's marks.
    pub(crate) marked: OnceLock<ShellCommandEnd>,
    idle: watch::Sender<bool>,
    foreground: AtomicBool,
    issued: OnceLock<CommandId>,
    background: watch::Sender<bool>,
    /// The end shared with the task that owns the write and lease.
    pub(crate) ended: watch::Sender<Option<ShellCommandEnd>>,
}

#[derive(Default)]
struct Output {
    screen: Option<CommandOutput>,
    console: Option<Arc<ShellConsole>>,
    checks: Option<WaitingChecks>,
    decoder: Utf8StreamDecoder,
    last: Option<String>,
    stopped: bool,
    collected: bool,
}

impl ShellCommand {
    /// Tracks a command before the first write so an idle transition cannot be lost.
    pub(crate) fn new(
        start: CommandStart,
        shell: &Arc<ShellRecord>,
        running: &Arc<RunningCommandSets>,
        access: SharedShellAccess,
    ) -> Arc<Self> {
        Arc::new(Self {
            start,
            output_id: mint_output_id(),
            access,
            terminal_id: shell.terminal_id.clone(),
            shell: Arc::downgrade(shell),
            running: Arc::downgrade(running),
            output: Mutex::default(),
            marked: OnceLock::new(),
            idle: watch::Sender::new(false),
            foreground: AtomicBool::new(true),
            issued: OnceLock::new(),
            background: watch::Sender::new(false),
            ended: watch::Sender::new(None),
        })
    }

    /// The run whose transition releases this command's hold.
    pub fn run_id(&self) -> RunId {
        self.start.run_id
    }

    /// A handle starts working only after a partial answer offers it.
    pub fn issued(&self) -> Option<&CommandId> {
        self.issued.get()
    }

    /// A wait belongs to the issuing run and binding throughout delivery.
    pub fn authorize_wait(
        &self,
        owner: &crate::sandbox::SandboxOwner,
        access: &SharedShellAccess,
    ) -> bool {
        let original = self.access.clone();
        let run = self.run_id();
        run == owner.0
            && self.start.binding_id == owner.1
            && original.belongs_to(run)
            && access.retain_selection(move || original.belongs_to(run))
    }

    /// The provider call id also names the running row and prevents duplicate starts.
    pub fn id(&self) -> &CommandId {
        &self.start.command_id
    }

    /// Marks the first transition out of running, even during a take or before a delayed write.
    pub fn run_idle(&self) {
        self.idle.send_replace(true);
    }

    /// Resolves when this command should relinquish the shell.
    pub(crate) fn idle(&self) -> watch::Receiver<bool> {
        self.idle.subscribe()
    }

    /// Registers the lease line's Stop target before the take is announced.
    pub(crate) fn reserve(self: &Arc<Self>) -> bool {
        self.running.upgrade().is_some_and(|running| {
            running.reserve_shell(self.start.clone(), self.output_id, self.clone())
        })
    }

    /// Commits a pending line to the shell at write admission, unless Stop or an idle
    /// transition got there first.
    pub(crate) fn begin_write(&self) -> Result<(), HandlerError> {
        if *self.idle.borrow()
            || !self
                .running
                .upgrade()
                .is_some_and(|running| running.submit_shell(self.start.session_id, self.output_id))
        {
            return Err(HandlerError::Canceled);
        }
        Ok(())
    }

    /// Keeps the end mark and a write to this job ordered, even after a paste held the write.
    pub(crate) fn write_if_live<T>(&self, write: impl FnOnce() -> T) -> Option<T> {
        let output = lock(&self.output);
        (output.screen.is_some() && !self.is_closed()).then(write)
    }

    /// Agent input can leave aliases, processes and environment behind in a shared shell.
    /// Retire its local-person exemption before letting the terminal accept the first byte.
    pub(crate) async fn prepare_write(&self) -> Result<(), HandlerError> {
        // Opening the capture can outlast the approval, the run or a pending Stop.
        if self.is_closed() || *self.idle.borrow() || self.access.admit(|| ()).is_none() {
            return Err(HandlerError::Canceled);
        }
        let missing = || crate::refusals::terminal_not_found(&self.terminal_id);
        let shell = self.shell.upgrade().ok_or_else(missing)?;
        let handle = shell.handle().ok_or_else(missing)?;
        let console = Arc::new(ShellConsole::default());
        lock(&self.output).console = Some(Arc::clone(&console));
        shell
            .terminals()
            .mark_agent(handle, &console)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))
    }

    /// Waits for the end or a foreground release, consuming each answer once. A concurrent
    /// waiter that found the completed answer collected already receives no answer.
    pub async fn wait(
        &self,
        started: Option<ShellRunCommand>,
        access: &SharedShellAccess,
    ) -> Result<Option<ShellAnswer>, HandlerError> {
        access.admit(|| ()).ok_or(HandlerError::Canceled)?;
        if started.is_none() && self.foreground.swap(true, Ordering::AcqRel) {
            return Ok(None);
        }
        let _waiting = Waiting(self);
        if let Some(started) = started {
            started.written().await?;
        } else {
            self.set_foreground(true);
        }
        let mut background = self.background.subscribe();
        let mut ended = self.ended.subscribe();
        tokio::select! {
            biased;
            () = access.until_lost() => return Err(HandlerError::Canceled),
            _ = ended.wait_for(Option::is_some) => {}
            _ = background.wait_for(|requested| *requested) => {}
            () = tokio::time::sleep(WAIT) => {}
        }
        if !self.access.belongs_to(self.run_id()) {
            return Err(HandlerError::Canceled);
        }
        access.admit(|| ()).ok_or(HandlerError::Canceled)?;
        let mut output = lock(&self.output);
        if output.collected {
            return Ok(None);
        }
        let end = *ended.borrow();
        output.collected = end.is_some();
        let text = output
            .last
            .take()
            .or_else(|| {
                output
                    .screen
                    .as_mut()
                    .map(|screen| answer_text(&screen.read()))
            })
            .unwrap_or_default();
        let terminal = self.terminal_id.as_str();
        let mut failed = false;
        let words = match end {
            None => {
                let handle = self
                    .issued
                    .get_or_init(|| {
                        CommandId::new(mint_uuid_v7().to_string()).expect("a command UUID fits")
                    })
                    .as_str();
                format!("Still running in {terminal} · command_id {handle}. Output so far:\n{text}")
            }
            Some(ShellCommandEnd::StartUnconfirmed { interrupt_accepted }) => {
                failed = true;
                let detail = if interrupt_accepted {
                    "The terminal accepted an interrupt but the shell did not confirm a new prompt."
                } else {
                    "The interrupt failed. The unfinished line may still be in the shell."
                };
                format!(
                    "Shell {terminal} did not confirm that the command started. {detail} \
                     Ask the person to confirm the outcome before retrying."
                )
            }
            Some(_) if output.stopped => self.start.stopped_message(),
            Some(ShellCommandEnd::NotStarted) => {
                failed = true;
                format!("Not run: shell {terminal} did not start the command.")
            }
            Some(ShellCommandEnd::Exited {
                exit_code: Some(code),
            }) => {
                format!("Exited with code {code}.\n{text}")
            }
            Some(
                ShellCommandEnd::Exited { exit_code: None } | ShellCommandEnd::PromptWithoutEnd,
            ) => {
                format!("The command ended without an exit code.\n{text}")
            }
            Some(ShellCommandEnd::ShellEnded) => {
                failed = true;
                format!("Shell {terminal} ended before the command reported an exit code.\n{text}")
            }
        };
        Ok(Some(ShellAnswer {
            words,
            ended: end.is_some(),
            failed,
        }))
    }

    fn set_foreground(&self, waiting: bool) {
        // Release the waiter's claim only after the row follows it. The next waiter
        // can otherwise publish its foreground change before this one leaves.
        if let Some(running) = self.running.upgrade() {
            let _output = lock(&self.output);
            if !self.is_closed() {
                running.shell_waiting(self.start.session_id, self.output_id, waiting);
            }
        }
        self.foreground.store(waiting, Ordering::Release);
    }

    /// Redraws future answers at the terminal’s new size.
    pub(crate) fn resize(&self, size: ShellSize) {
        if let Some(screen) = &mut lock(&self.output).screen {
            screen.resize(size.rows, size.columns);
        }
    }

    /// Reads in step with the filter to exclude the command echo and the next prompt,
    /// even when a single chunk contains both marks.
    pub(crate) fn read(&self, bytes: &[u8], marks: &[ShellMark]) {
        let Some(running) = self.running.upgrade() else {
            return;
        };
        let mut output = lock(&self.output);
        if self.is_closed() {
            return;
        }
        let mut cursor = 0;
        for mark in marks {
            match *mark {
                ShellMark::CommandStart { offset } if output.screen.is_none() => {
                    let Some(shell) = self.shell.upgrade() else {
                        return;
                    };
                    let size = shell.size();
                    output.screen = Some(CommandOutput::new(size.rows, size.columns));
                    running.shell_started(self.start.session_id, self.output_id);
                    let console = output
                        .console
                        .clone()
                        .expect("the write prepared this console");
                    output.checks = Some(self.checks(console));
                    cursor = offset;
                }
                ShellMark::CommandStart { .. } => {}
                ShellMark::CommandEnd { offset, .. } | ShellMark::Prompt { offset } => {
                    self.draw(&mut output, &running, &bytes[cursor..offset]);
                    self.marked.get_or_init(|| {
                        if output.screen.is_none() {
                            ShellCommandEnd::NotStarted
                        } else if let ShellMark::CommandEnd { exit_code, .. } = *mark {
                            ShellCommandEnd::Exited { exit_code }
                        } else {
                            ShellCommandEnd::PromptWithoutEnd
                        }
                    });
                    output.checks = None;
                    output.console = None;
                    return;
                }
            }
        }
        self.draw(&mut output, &running, &bytes[cursor..]);
    }

    fn checks(&self, console: Arc<ShellConsole>) -> WaitingChecks {
        let shell = self.shell.clone();
        let running = self.running.clone();
        let session = self.start.session_id;
        let id = self.output_id;
        WaitingChecks::start_shell(
            move |full| {
                let shell = shell.upgrade();
                let console = Arc::clone(&console);
                async move {
                    let missing = || std::io::Error::other("the shell ended");
                    let shell = shell.ok_or_else(missing)?;
                    let handle = shell.handle().ok_or_else(missing)?;
                    shell
                        .terminals()
                        .foreground_input(handle, full, &console)
                        .await
                }
                .boxed()
            },
            move |reading| {
                if let Some(running) = running.upgrade() {
                    running.shell_input(session, id, reading);
                }
            },
        )
    }

    fn draw(&self, output: &mut Output, running: &RunningCommandSets, bytes: &[u8]) {
        let Some(screen) = &mut output.screen else {
            return;
        };
        if bytes.is_empty() {
            return;
        }
        if let Some(checks) = &output.checks {
            checks.output_printed();
        }
        screen.push(bytes);
        output.decoder.push(bytes, |text| {
            if !text.is_empty() {
                running.shell_output(self.start.session_id, self.output_id, text);
            }
        });
    }

    /// Publishes the final rendered body before the last answer becomes collectible.
    /// Reports whether the person stopped the command, including one stopped before submission.
    pub(crate) fn finish(&self, end: ShellCommandEnd) -> bool {
        let mut output = lock(&self.output);
        let end = *self.marked.get_or_init(|| end);
        output.checks = None;
        output.console = None;
        if let Some(running) = self.running.upgrade() {
            let session = self.start.session_id;
            std::mem::take(&mut output.decoder).finish(|text| {
                running.shell_output(session, self.output_id, text);
            });
            let text = if let Some(mut screen) = output.screen.take() {
                let read = screen.read();
                output.last = Some(answer_text(&read));
                read.text
            } else {
                String::new()
            };
            let code = match end {
                ShellCommandEnd::Exited { exit_code } => exit_code.and_then(ExitCode::new),
                ShellCommandEnd::NotStarted
                | ShellCommandEnd::StartUnconfirmed { .. }
                | ShellCommandEnd::PromptWithoutEnd
                | ShellCommandEnd::ShellEnded => None,
            };
            output.stopped = running.shell_ended(session, self.output_id, code, text);
        }
        self.ended.send_replace(Some(end));
        output.stopped
    }
}

struct Waiting<'call>(&'call ShellCommand);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.background.send_replace(false);
        self.0.set_foreground(false);
    }
}

impl ShellCommandControl for ShellCommand {
    fn is_closed(&self) -> bool {
        self.marked.get().is_some()
    }

    fn cancel_pending(&self) {
        self.marked.get_or_init(|| ShellCommandEnd::NotStarted);
    }

    fn stop(self: Arc<Self>) -> BoxFuture<'static, Result<(), HandlerError>> {
        async move {
            let Some(shell) = self.shell.upgrade() else {
                return Ok(());
            };
            // A submitted line can still be queued. Wait for its own job before signaling.
            let mut marks = shell.marks.subscribe();
            let mut ended = self.ended.subscribe();
            let console = loop {
                {
                    let output = lock(&self.output);
                    if self.is_closed() {
                        return Ok(());
                    }
                    if output.screen.is_some() {
                        break output
                            .console
                            .clone()
                            .expect("a running job has its console");
                    }
                }
                tokio::select! {
                    _ = ended.wait_for(Option::is_some) => return Ok(()),
                    changed = marks.changed() => if changed.is_err() { return Ok(()); },
                }
            };
            let Some(handle) = shell.handle() else {
                return Ok(());
            };
            if let Some(group) = shell
                .terminals()
                .stop_foreground(handle, None, &console)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
            {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if self.is_closed() {
                        return;
                    }
                    if let Err(error) = shell
                        .terminals()
                        .stop_foreground(handle, Some(group), &console)
                        .await
                    {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a shell's foreground job could not be killed"
                        );
                    }
                });
            }
            Ok(())
        }
        .boxed()
    }

    fn write(self: Arc<Self>, input: CommandInput) -> BoxFuture<'static, Result<(), HandlerError>> {
        async move {
            let missing = || takes_no_input(self.id());
            let shell = self.shell.upgrade().ok_or_else(missing)?;
            let mut text = input.text.unwrap_or_default();
            if input.is_end_of_input {
                let handle = shell.handle().ok_or_else(missing)?;
                let eof = shell
                    .terminals()
                    .end_of_input(handle)
                    .map_err(|error| HandlerError::Internal(Box::new(error)))?;
                text.push_str(eof);
            }
            let connection = ShellConnection {
                device_id: input.device_id,
                transport_id: input.transport_id,
            };
            let write = shell
                .input
                .admit_command_input(Arc::clone(&self), connection, text)?;
            match write.answered().await {
                Ok(_) => Ok(()),
                Err(HandlerError::Refused(error))
                    if error.code == RefusalCode::TerminalNotFound =>
                {
                    Err(missing().into())
                }
                Err(error) => Err(error),
            }
        }
        .boxed()
    }

    fn background(&self) {
        self.background.send_replace(true);
    }
}

/// Return the retained tail of the requested output, noting any lost or truncated text.
pub(crate) fn answer_text(read: &CommandOutputRead) -> String {
    let text = &read.text[read.offset..];
    let cut = text
        .char_indices()
        .rev()
        .nth(SHELL_ANSWER_CHARACTERS)
        .map(|(index, c)| index + c.len_utf8());
    if cut.is_none() && !read.lost {
        return text.to_owned();
    }
    let tail = &text[cut.unwrap_or(0)..];
    let tail = if cut.is_some_and(|cut| !text[..cut].ends_with('\n')) {
        tail.split_once('\n').map_or(tail, |(_, last)| last)
    } else {
        tail
    };
    format!(
        "This answer holds the last 30,000 characters of the {} bytes the command printed.\n{tail}",
        read.printed_bytes,
    )
}
