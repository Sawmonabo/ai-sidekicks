//! Operations on a shared shell's current foreground job. A distribution performs these
//! against its own terminal, including the change to its local caller check.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{InputWaitReading, PathRules, may_wait_for_input, read_input_wait};
use tokio::sync::oneshot;

use crate::read_loop::control::{ForegroundCommand, TerminalControl};
use crate::{TerminalError, TerminalHandle, Terminals, lock_live, running_process_id};

/// One command's console from its first write through its last input check or escalation.
/// Dropping it releases the observer in the process that owns the terminal.
#[derive(Default)]
pub struct ShellConsole {
    local: sidekicks_platforms::ShellConsole,
    remote: OnceLock<(u64, Weak<TerminalControl>)>,
}

impl Drop for ShellConsole {
    fn drop(&mut self) {
        if let Some((id, control)) = self.remote.take()
            && let Some(control) = control.upgrade()
            && let Some(remote) = &control.remote
        {
            remote.release(id);
        }
    }
}

/// A request to the terminal that owns the job.
#[derive(Deserialize, Serialize)]
pub(crate) enum Job {
    /// Retire the local-person exemption.
    Agent,
    /// Interrupt the current job, or escalate for the named group.
    Stop(Option<u32>),
    /// Read the foreground input, in full when requested.
    Check(bool),
}

/// What the job's terminal answered, with a group only when it delivered a signal to it.
#[derive(Deserialize, Serialize)]
pub(crate) enum JobAnswer {
    /// The local caller check now excludes this shell.
    Marked,
    /// The stop reached this group, or went through the terminal's input.
    Stopped(Option<u32>),
    /// The waiting and echo flags the terminal returned.
    Reading(InputWaitReading),
}

impl Terminals {
    /// Permanently removes this shell root from the local-person exemption. Fails before a
    /// command's first write if the terminal or its distribution cannot confirm the change.
    pub async fn mark_agent(
        &self,
        handle: TerminalHandle,
        console: &ShellConsole,
    ) -> io::Result<()> {
        match self.job(handle, Job::Agent, console).await? {
            JobAnswer::Marked => Ok(()),
            JobAnswer::Reading(_) | JobAnswer::Stopped(_) => Err(unexpected()),
        }
    }

    /// The live program root while the shell has received only the person's input.
    pub fn person_process_id(&self, handle: TerminalHandle) -> Option<u32> {
        let live = lock_live(&self.live);
        let entry = live.get(&handle)?;
        if entry.control.has_agent_input.load(Ordering::Acquire) {
            return None;
        }
        running_process_id(entry)
    }

    /// Checks the job's input and echo. A cheap check reports whether a full wait read
    /// could succeed in the input-acceptance field.
    pub async fn foreground_input(
        &self,
        handle: TerminalHandle,
        full: bool,
        console: &ShellConsole,
    ) -> io::Result<InputWaitReading> {
        match self.job(handle, Job::Check(full), console).await? {
            JobAnswer::Reading(reading) => Ok(reading),
            JobAnswer::Marked | JobAnswer::Stopped(_) => Err(unexpected()),
        }
    }

    /// Returns the keystrokes for ending input on the system that owns this terminal.
    pub fn end_of_input(&self, handle: TerminalHandle) -> Result<&'static str, TerminalError> {
        let entry = self.entry(handle)?;
        Ok(entry
            .control
            .remote
            .as_ref()
            .map_or(PathRules::NATIVE, |remote| remote.rules)
            .terminal_end_of_input())
    }

    /// Interrupts a foreground group or console command, escalating only against its survivors.
    pub async fn stop_foreground(
        &self,
        handle: TerminalHandle,
        group: Option<u32>,
        console: &ShellConsole,
    ) -> io::Result<Option<u32>> {
        match self.job(handle, Job::Stop(group), console).await? {
            JobAnswer::Stopped(group) => Ok(group),
            JobAnswer::Marked | JobAnswer::Reading(_) => Err(unexpected()),
        }
    }

    /// Sends a foreground operation to its owner before any local interpretation.
    pub(crate) async fn job(
        &self,
        handle: TerminalHandle,
        job: Job,
        console: &ShellConsole,
    ) -> io::Result<JobAnswer> {
        let entry = self.entry(handle).map_err(io::Error::other)?;
        let control = &entry.control;
        if matches!(job, Job::Agent) {
            control.has_agent_input.store(true, Ordering::Release);
        }
        if let Some(remote) = &control.remote {
            static NEXT_COMMAND: AtomicU64 = AtomicU64::new(1);
            let (id, _) = console.remote.get_or_init(|| {
                (
                    NEXT_COMMAND.fetch_add(1, Ordering::Relaxed),
                    Arc::downgrade(control),
                )
            });
            return remote.job(*id, job).await;
        }
        let console = &console.local;
        let process_id = || {
            control
                .process_id()
                .ok_or_else(|| io::Error::other("the shell has ended"))
        };
        match job {
            Job::Agent => Ok(JobAnswer::Marked),
            Job::Stop(previous) => {
                if let Some(group) = console
                    .stop(
                        &self.spawner,
                        &self.console_helper.program,
                        process_id()?,
                        previous,
                    )
                    .await?
                {
                    return Ok(JobAnswer::Stopped(Some(group)));
                }
                let (reply, result) = oneshot::channel();
                control
                    .foreground(ForegroundCommand::Stop(previous, reply))
                    .await?;
                let group = result.await.map_err(io::Error::other)??;
                if group.is_none() && previous.is_none() {
                    control
                        .write(Bytes::from_static(b"\x03"))
                        .await
                        .map_err(io::Error::other)?;
                }
                Ok(JobAnswer::Stopped(group))
            }
            Job::Check(full) => {
                if let Some(reading) = console
                    .read(
                        &self.spawner,
                        &self.console_helper.program,
                        process_id()?,
                        full,
                    )
                    .await?
                {
                    return Ok(JobAnswer::Reading(reading));
                }
                let (reply, result) = oneshot::channel();
                control.foreground(ForegroundCommand::Read(reply)).await?;
                let terminal = result.await.map_err(io::Error::other)??;
                let reading = if full {
                    read_input_wait(&self.spawner, &terminal).await?
                } else {
                    InputWaitReading {
                        accepts_input: may_wait_for_input(&self.spawner, &terminal).await?,
                        is_echo_off: !terminal.master.is_echo_on,
                        ..InputWaitReading::default()
                    }
                };
                Ok(JobAnswer::Reading(reading))
            }
        }
    }
}

fn unexpected() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected terminal job reply")
}
