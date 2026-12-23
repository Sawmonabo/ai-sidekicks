//! Operations on a shared shell's current foreground job. A distribution performs these
//! against its own terminal, including the change to its local caller check.

use std::io;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use sidekicks_platforms::{InputWaitReading, ShellConsole, may_wait_for_input, read_input_wait};
use tokio::sync::oneshot;

use crate::read_loop::control::ForegroundCommand;
use crate::{TerminalHandle, Terminals, lock_live, running_process_id};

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
    pub async fn mark_agent(&self, handle: TerminalHandle) -> io::Result<()> {
        match self
            .job(handle, Job::Agent, &ShellConsole::default())
            .await?
        {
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

    /// Sends an interrupt, or kills the same group on escalation if it still owns the terminal.
    /// Console interrupts and shell builtins have no separate group to escalate.
    pub async fn stop_foreground(
        &self,
        handle: TerminalHandle,
        group: Option<u32>,
    ) -> io::Result<Option<u32>> {
        match self
            .job(handle, Job::Stop(group), &ShellConsole::default())
            .await?
        {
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
            return remote.job(job).await;
        }
        match job {
            Job::Agent => Ok(JobAnswer::Marked),
            Job::Stop(previous) => {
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
                let pid = control
                    .process_id()
                    .ok_or_else(|| io::Error::other("the shell has ended"))?;
                if let Some(reading) = console
                    .read(&self.spawner, &self.console_helper.program, pid, full)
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
