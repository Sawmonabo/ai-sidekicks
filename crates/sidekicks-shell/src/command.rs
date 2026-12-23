//! A command between the shell's own start and end marks. Its row, rendered text and input
//! remain live even when no callback is waiting on it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::command::{CommandId, ExitCode};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::ShellConsole;
use sidekicks_provider::command::running_set::shell::ShellCommandControl;
use sidekicks_provider::command::running_set::{CommandInput, RunningCommandSets, takes_no_input};
use sidekicks_provider::command::waiting_checks::WaitingChecks;
use sidekicks_provider::driver::agent_tools::SHELL_ANSWER_CHARACTERS;
use sidekicks_provider::port::running_command_publisher::{CommandStart, RunningCommandPublisher};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::utf8_stream::Utf8StreamDecoder;
use sidekicks_terminal::command_output::{CommandOutput, CommandOutputRead};
use tokio::sync::watch;

use crate::control_lease::ShellLeaseRun;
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
    /// The shell that received this line.
    pub terminal_id: TerminalId,
    shell: Weak<ShellRecord>,
    running: Weak<RunningCommandSets>,
    output: Mutex<Output>,
    idle: watch::Sender<bool>,
    foreground: AtomicBool,
    background: watch::Sender<bool>,
    /// The end shared with the task that owns the write and lease.
    pub(crate) ended: watch::Sender<Option<ShellCommandEnd>>,
}

#[derive(Default)]
struct Output {
    screen: Option<CommandOutput>,
    checks: Option<WaitingChecks>,
    decoder: Utf8StreamDecoder,
    last: Option<String>,
    is_closed: bool,
    stopped: bool,
    collected: bool,
}

impl ShellCommand {
    /// Tracks a command before the first write so an idle transition cannot be lost.
    pub(crate) fn new(
        start: CommandStart,
        shell: &Arc<ShellRecord>,
        running: &Arc<RunningCommandSets>,
    ) -> Arc<Self> {
        Arc::new(Self {
            start,
            terminal_id: shell.terminal_id.clone(),
            shell: Arc::downgrade(shell),
            running: Arc::downgrade(running),
            output: Mutex::default(),
            idle: watch::Sender::new(false),
            foreground: AtomicBool::new(true),
            background: watch::Sender::new(false),
            ended: watch::Sender::new(None),
        })
    }

    /// The run whose transition releases this command's hold.
    pub fn run_id(&self) -> RunId {
        self.start.run_id
    }

    /// The provider's own call id, which also identifies the command on the running row.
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

    /// Agent input can leave aliases, processes and environment behind in a shared shell.
    /// Retire its local-person exemption before letting the terminal accept the first byte.
    pub(crate) async fn prepare_write(&self) -> Result<(), HandlerError> {
        let missing = || crate::refusals::terminal_not_found(&self.terminal_id);
        let shell = self.shell.upgrade().ok_or_else(missing)?;
        let handle = shell.handle().ok_or_else(missing)?;
        shell
            .terminals()
            .mark_agent(handle)
            .await
            .map_err(|error| HandlerError::Internal(Box::new(error)))
    }

    /// Waits for the end or a foreground release, consuming each answer once. A concurrent
    /// waiter that found the completed answer collected already receives no answer.
    pub async fn wait(
        &self,
        started: Option<ShellRunCommand>,
    ) -> Result<Option<ShellAnswer>, HandlerError> {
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
            _ = ended.wait_for(Option::is_some) => {}
            _ = background.wait_for(|requested| *requested) => {}
            () = tokio::time::sleep(WAIT) => {}
        }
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
        let command = self.id().as_str();
        let mut failed = false;
        let words = match end {
            None => format!(
                "Still running in {terminal} · command_id {command}. Output so far:\n{text}\n\
                 Call shell_wait {} to wait again.",
                serde_json::json!({ "command_id": command })
            ),
            Some(ShellCommandEnd::NotStarted) => {
                failed = true;
                format!(
                    "Not run: shell {terminal} did not start the command; it may have been \
                         waiting for more input, such as a closing quote. Its line was cleared."
                )
            }
            Some(_) if output.stopped => self.start.stopped_message(),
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
        self.foreground.store(waiting, Ordering::Release);
        if let Some(running) = self.running.upgrade() {
            running.shell_waiting(self.start.session_id, self.id(), waiting);
        }
    }

    /// Redraws future answers at the terminal’s new size.
    pub(crate) fn resize(&self, size: ShellSize) {
        if let Some(screen) = &mut lock(&self.output).screen {
            screen.resize(size.rows, size.columns);
        }
    }

    /// Reads in step with the filter to exclude the command echo and the next prompt,
    /// even when a single chunk contains both marks.
    pub(crate) fn read(self: &Arc<Self>, bytes: &[u8], marks: &[ShellMark]) {
        let Some(running) = self.running.upgrade() else {
            return;
        };
        let mut output = lock(&self.output);
        if output.is_closed {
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
                    let mut start = self.start.clone();
                    start.is_backgrounded = !self.foreground.load(Ordering::Acquire);
                    start.started_at = WireInstant::now();
                    running.shell_started(start, self.clone());
                    output.checks = Some(self.checks());
                    cursor = offset;
                }
                ShellMark::CommandStart { .. } => {}
                ShellMark::CommandEnd { offset, .. } | ShellMark::Prompt { offset } => {
                    self.draw(&mut output, &running, &bytes[cursor..offset]);
                    output.is_closed = true;
                    output.checks = None;
                    return;
                }
            }
        }
        self.draw(&mut output, &running, &bytes[cursor..]);
    }

    fn checks(&self) -> WaitingChecks {
        let shell = self.shell.clone();
        let console = Arc::new(ShellConsole::default());
        let running = self.running.clone();
        let session = self.start.session_id;
        let id = self.id().clone();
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
                    running.shell_input(session, &id, reading);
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
                running.publish_output(self.start.session_id, self.id().clone(), text.to_owned());
            }
        });
    }

    /// Publishes the final rendered body before the last answer becomes collectible.
    pub(crate) fn finish(&self, end: ShellCommandEnd) {
        let mut output = lock(&self.output);
        output.is_closed = true;
        output.checks = None;
        if let Some(mut screen) = output.screen.take()
            && let Some(running) = self.running.upgrade()
        {
            let session = self.start.session_id;
            std::mem::take(&mut output.decoder).finish(|text| {
                running.publish_output(session, self.id().clone(), text.to_owned());
            });
            let read = screen.read();
            let code = match end {
                ShellCommandEnd::Exited { exit_code } => exit_code.and_then(ExitCode::new),
                ShellCommandEnd::NotStarted
                | ShellCommandEnd::PromptWithoutEnd
                | ShellCommandEnd::ShellEnded => None,
            };
            output.last = Some(answer_text(&read));
            output.stopped = running.shell_ended(session, self.id(), code, read.text);
        }
        self.ended.send_replace(Some(end));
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
    fn stop(self: Arc<Self>) -> BoxFuture<'static, Result<(), HandlerError>> {
        async move {
            let Some(shell) = self.shell.upgrade() else {
                return Ok(());
            };
            if lock(&self.output).is_closed {
                return Ok(());
            }
            let Some(handle) = shell.handle() else {
                return Ok(());
            };
            if let Some(group) = shell
                .terminals()
                .stop_foreground(handle, None)
                .await
                .map_err(|error| HandlerError::Internal(Box::new(error)))?
            {
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if lock(&self.output).is_closed {
                        return;
                    }
                    if let Err(error) = shell.terminals().stop_foreground(handle, Some(group)).await
                    {
                        tracing::warn!(%error, "a shell's foreground job could not be killed");
                    }
                });
            }
            Ok(())
        }
        .boxed()
    }

    fn write(&self, input: CommandInput) -> BoxFuture<'_, Result<(), HandlerError>> {
        async move {
            let shell = self
                .shell
                .upgrade()
                .ok_or_else(|| takes_no_input(self.id()))?;
            let mut text = input.text.unwrap_or_default();
            if input.is_end_of_input {
                text.push('\x04');
            }
            if lock(&self.output).is_closed {
                return Err(takes_no_input(self.id()).into());
            }
            let run = ShellLeaseRun {
                run_id: self.run_id(),
                command_id: self.id().clone(),
            };
            let write = shell.input.admit_run_write(run, text)?;
            write.answered().await.map(|_| ())
        }
        .boxed()
    }

    fn background(&self) {
        self.background.send_replace(true);
    }
}

fn answer_text(read: &CommandOutputRead) -> String {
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
    let tail = if cut.is_some() {
        tail.split_once('\n').map_or(tail, |(_, last)| last)
    } else {
        tail
    };
    format!(
        "This answer holds the last 30,000 characters of the {} bytes the command printed.\n{tail}",
        read.printed_bytes,
    )
}
