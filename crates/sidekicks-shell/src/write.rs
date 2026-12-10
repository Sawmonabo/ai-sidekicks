//! One shell's input on its way in: each typed write and paste part admitted under the shell's
//! lease in the order the calls came and handed to its terminal at once, unless a paste is open
//! and it is not that paste's next part, when it waits behind the paste and goes in after its end
//! mark; the screen copy's answers held behind an open marked paste; and each connection's writes
//! counted while they wait, so a connection's write past [`TERMINAL_WRITES_WAITING_LIMIT`] of them
//! is refused. An agent's run writes its command through the same line.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use bytes::Bytes;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::NullPayload;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::terminal::{TERMINAL_WRITES_WAITING_LIMIT, TerminalId};
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, TransportId};
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_terminal::TerminalWriteError;
use tokio::runtime::Handle;
use tokio::sync::oneshot;

use crate::control_lease::{
    ShellConnection, ShellControlLease, ShellLeaseCaller, ShellWriter, WriteAdmission,
};
use crate::paste::{
    HeldWrite, HolderAfterChange, PasteInput, ReleasedWrite, ShellPastePart, ShellPastes,
};
use crate::refusals::terminal_not_found;

pub mod run_command;

/// Hands bytes to a shell's terminal at once, behind every write before them, answering a future
/// that resolves once the terminal's write queue takes them; the shell table passes
/// `Terminals::queue_write` for its shell, a terminal no longer tracked answering `Closed`. It runs
/// under the shell's lease lock, so it never blocks.
pub type QueueTerminalWrite =
    Box<dyn Fn(Bytes) -> BoxFuture<'static, Result<(), TerminalWriteError>> + Send + Sync>;

/// What a shell's input calls out to. Each runs under the shell's lease lock or its pastes' lock,
/// so none may block or take either.
pub struct ShellInputHooks {
    /// Hands a write to the terminal.
    pub queue_write: QueueTerminalWrite,
    /// Hands an answer to the program to the terminal, as `TerminalAnswers::queue` does.
    pub queue_answer: Box<dyn Fn(Bytes) + Send + Sync>,
    /// Whether the program asked for pasted text to be marked as pasted, read from the screen copy.
    pub is_bracketed_paste_requested: Box<dyn Fn() -> bool + Send + Sync>,
}

/// What one write puts on a shell's input.
pub enum ShellWriteInput {
    /// Typed text.
    Keys(String),
    /// One part of a paste.
    Paste(ShellPastePart),
}

/// One shell's input: its lease, its terminal's intake and answers, its open paste, and how many
/// writes each connection has waiting on it.
pub struct ShellInput {
    terminal_id: TerminalId,
    lease: Arc<ShellControlLease>,
    hooks: ShellInputHooks,
    /// Taken after the screen copy's lock wherever both are held, since the screen's answers reach
    /// it under that lock.
    pastes: Mutex<ShellPastes>,
    /// How many writes each connection has waiting for the terminal's write queue.
    waiting_writes: Mutex<HashMap<TransportId, usize>>,
    /// The daemon's runtime, which a paste's close started from a drop runs on.
    runtime: Handle,
    /// Where a test holds an admitted write under the lease's lock, before it takes the pastes'
    /// lock.
    #[cfg(test)]
    pub(crate) hand_over_pause: PausePoint,
}

/// A write past its admission step, a connection's counted as waiting until its bytes reach the
/// terminal's write queue, whether or not its call still waits.
pub struct AdmittedShellWrite {
    terminal_id: TerminalId,
    admission: WriteAdmission<BoxFuture<'static, Result<(), TerminalWriteError>>>,
    /// For a paste's part, its shell and its paste, so a refusal met in line can say the paste
    /// ended.
    paste_part: Option<(Arc<ShellInput>, ClientUuid)>,
}

/// One write of a connection counted as waiting on its shell until its bytes reach the terminal's
/// write queue; dropping it counts it off. It holds its shell weakly, since a held write sits
/// inside that shell's input.
pub(crate) struct WaitingWrite {
    shell: Weak<ShellInput>,
    transport_id: TransportId,
}

impl ShellInput {
    /// The input of the shell `terminal_id`, admitted under `lease` and handed on through `hooks`,
    /// its unawaited work running on `runtime`.
    pub fn new(
        terminal_id: TerminalId,
        lease: Arc<ShellControlLease>,
        hooks: ShellInputHooks,
        runtime: Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            terminal_id,
            lease,
            hooks,
            pastes: Mutex::new(ShellPastes::default()),
            waiting_writes: Mutex::new(HashMap::new()),
            runtime,
            #[cfg(test)]
            hand_over_pause: PausePoint::default(),
        })
    }

    /// Admits one write from `caller` without waiting: counts it among its connection's writes
    /// waiting on the shell, refusing it `terminal.write.limitReached` when
    /// [`TERMINAL_WRITES_WAITING_LIMIT`] already wait, then hands it to the lease, which keeps the
    /// order of the calls and refuses it as `ShellControlLease::admit_write` does. A part of a
    /// paste that ended before its last part is refused `terminal.paste.ended`, and so is a part
    /// the lease refuses `terminal.control.notHeld` while its paste is open, which ends that
    /// paste. A lone key goes to the terminal here too, where it may go as its signal.
    pub fn admit_write(
        self: &Arc<Self>,
        caller: ShellLeaseCaller,
        input: ShellWriteInput,
    ) -> Result<AdmittedShellWrite, DomainError> {
        let paste_id = match &input {
            ShellWriteInput::Paste(part) => Some(part.paste_id.clone()),
            ShellWriteInput::Keys(_) => None,
        };
        if paste_id
            .as_ref()
            .is_some_and(|paste_id| self.lock_pastes().has_ended(paste_id))
        {
            return Err(self.paste_ended());
        }
        let waiting = self.count_waiting(caller.connection.transport_id)?;
        let shell = Arc::clone(self);
        let writer = caller.connection.clone();
        let admission = self
            .lease
            .admit_write(&ShellWriter::Device(caller), move || {
                shell.hand_over(input, Some(writer), Some(waiting))
            })
            .map_err(|refusal| self.refuse_ended_paste(paste_id.as_ref(), refusal))?;
        Ok(AdmittedShellWrite {
            terminal_id: self.terminal_id.clone(),
            admission,
            paste_part: paste_id.map(|paste_id| (Arc::clone(self), paste_id)),
        })
    }

    /// Admits typed `text` from the run `run_id` without waiting, in line with every other write;
    /// refuses a run not holding the shell `terminal.control.notHeld`, at once or once in line.
    pub(crate) fn admit_run_write(
        self: &Arc<Self>,
        run_id: RunId,
        text: String,
    ) -> Result<AdmittedShellWrite, DomainError> {
        let shell = Arc::clone(self);
        let admission = self.lease.admit_write(&ShellWriter::Run(run_id), move || {
            shell.hand_over(ShellWriteInput::Keys(text), None, None)
        })?;
        Ok(AdmittedShellWrite {
            terminal_id: self.terminal_id.clone(),
            admission,
            paste_part: None,
        })
    }

    /// The lease's `terminal.control.notHeld` for a part of the paste `paste_id` as
    /// `terminal.paste.ended`, so the pasting pane reads that its paste was ended: the paste
    /// ended already, or is open and ends here, its end mark written under the lease's lock
    /// before the writes that waited behind it. Any other refusal stands as it is.
    fn refuse_ended_paste(
        &self,
        paste_id: Option<&ClientUuid>,
        refusal: DomainError,
    ) -> DomainError {
        let Some(paste_id) = paste_id else {
            return refusal;
        };
        if refusal.code != RefusalCode::TerminalControlNotHeld {
            return refusal;
        }
        let has_ended = self.lease.run_between_writes(|| {
            let mut pastes = self.lock_pastes();
            if let Some((closing, released)) = pastes.end_refused(paste_id) {
                self.queue_unawaited(closing, "a paste whose part was refused");
                self.queue_released(released);
            }
            pastes.has_ended(paste_id)
        });
        if has_ended {
            self.paste_ended()
        } else {
            refusal
        }
    }

    /// The refusal of a part of a paste that ended before its last part.
    fn paste_ended(&self) -> DomainError {
        DomainError::new(
            format!(
                "a paste on shell {} ended before this part",
                self.terminal_id.as_str()
            ),
            RefusalCode::TerminalPasteEnded,
        )
        .with_detail(json!({ "terminalId": self.terminal_id }))
    }

    /// Hands an answer to the program on to the terminal, held until the end mark of an open
    /// marked paste; the screen copy's listener calls it under the screen's lock.
    pub(crate) fn answer(&self, answer: Bytes) {
        if let Some(answer) = self.lock_pastes().hold_answer(answer) {
            (self.hooks.queue_answer)(answer);
        }
    }

    /// Whether the shell has a paste open.
    #[cfg(test)]
    pub(crate) fn has_open_paste(&self) -> bool {
        self.lock_pastes().is_open()
    }

    /// Ends the open paste whichever pane it came through as the shell changes holder to `after`:
    /// its end mark goes in before the new holder's first byte, the writes that waited behind it
    /// follow, and a part the former holder sends after is refused `terminal.paste.ended`. A
    /// release to nobody and a take back by the device that sent the paste keep it, so its pane's
    /// next subscription continues it. Called under the lease's lock.
    pub(crate) fn close_open_paste(&self, after: &HolderAfterChange<'_>) {
        let mut pastes = self.lock_pastes();
        let (closing, released) = pastes.close_at_holder_change(after);
        self.queue_unawaited(closing, "a paste open as its holder changed");
        self.queue_released(released);
    }

    /// Ends the open paste when the connection `transport_id`, which sent it, ended, so the writes
    /// that waited behind it go in after its end mark. Called under the lease's lock, so no part
    /// of it lands after its end mark.
    pub(crate) fn close_paste_of_connection(&self, transport_id: TransportId) {
        let mut pastes = self.lock_pastes();
        let (closing, released) = pastes.close_for(transport_id);
        self.queue_unawaited(closing, "a paste open as its connection ended");
        self.queue_released(released);
    }

    /// Forgets the open paste and the answers it held, for a shell that takes no more input, and
    /// opens none after, so a part sent after the shell's end leaves no paste open. The writes
    /// that waited behind it are handed to the terminal, which answers them as any write after
    /// the shell's end.
    pub(crate) fn clear_pastes(&self) {
        let mut pastes = self.lock_pastes();
        let released = pastes.clear();
        self.queue_released(released);
    }

    /// Puts a paste's close on the terminal's input, called under the pastes' lock so no answer
    /// lands between them; no caller waits on it, so its failure goes to the service log.
    fn queue_unawaited(&self, closing: Option<PasteInput>, what: &'static str) {
        let Some(closing) = closing else {
            return;
        };
        let taken = self.queue_input(closing);
        let terminal_id = self.terminal_id.clone();
        self.runtime.spawn(async move {
            if let Err(error) = taken.await {
                tracing::warn!(
                    terminal = terminal_id.as_str(),
                    what,
                    error = &error as &(dyn Error + 'static),
                    "a shell could not close a paste"
                );
            }
        });
    }

    /// Puts each held write that goes in now on the terminal's input, in order, and hands its
    /// caller the take; called under the pastes' lock.
    fn queue_released(&self, released: Vec<ReleasedWrite>) {
        for write in released {
            let taken = self.queue_input(write.input);
            if write.taken.send(taken).is_err() {
                tracing::debug!(
                    terminal = self.terminal_id.as_str(),
                    "a held shell write's caller stopped waiting for its take"
                );
            }
        }
    }

    /// Puts one input's bytes on the terminal's input, then the answers that waited for them;
    /// answers the take of the bytes.
    fn queue_input(&self, input: PasteInput) -> BoxFuture<'static, Result<(), TerminalWriteError>> {
        let taken = (self.hooks.queue_write)(input.bytes);
        for answer in input.held_answers {
            (self.hooks.queue_answer)(answer);
        }
        taken
    }

    /// Puts one admitted write on the terminal's input, under the pastes' lock so no answer lands
    /// between it and the answers that waited for it, and answers the take of its bytes. While a
    /// paste is open, a write that is not its next part waits behind it and is answered once it
    /// goes in after the paste's end mark; a paste's last part lets the writes behind it go.
    fn hand_over(
        &self,
        input: ShellWriteInput,
        writer: Option<ShellConnection>,
        waiting: Option<WaitingWrite>,
    ) -> BoxFuture<'static, Result<(), TerminalWriteError>> {
        // Read from the screen before the pastes' lock, which the screen's answers take under its.
        let is_bracketed = matches!(input, ShellWriteInput::Paste(_))
            && (self.hooks.is_bracketed_paste_requested)();
        #[cfg(test)]
        self.hand_over_pause.pass_blocking();
        let mut pastes = self.lock_pastes();
        if !pastes.goes_now(&input) {
            let (taken, held_take) = oneshot::channel();
            pastes.hold(HeldWrite {
                input,
                is_bracketed,
                writer,
                waiting,
                taken,
            });
            return async move {
                match held_take.await {
                    Ok(taken) => taken.await,
                    // The shell's input went away with the write still held, as a closed
                    // terminal's would.
                    Err(_input_dropped) => Err(TerminalWriteError::Closed),
                }
            }
            .boxed();
        }
        let encoded = pastes.encode(input, is_bracketed, writer);
        let taken = self.queue_input(encoded);
        let released = pastes.release_held();
        self.queue_released(released);
        async move {
            let answer = taken.await;
            // Counted until the terminal's write queue takes its bytes.
            drop(waiting);
            answer
        }
        .boxed()
    }

    /// Counts one more write of the connection `transport_id` as waiting, refusing it once
    /// [`TERMINAL_WRITES_WAITING_LIMIT`] already wait.
    fn count_waiting(
        self: &Arc<Self>,
        transport_id: TransportId,
    ) -> Result<WaitingWrite, DomainError> {
        let mut waiting_writes = self.lock_waiting_writes();
        let waiting = waiting_writes.entry(transport_id).or_default();
        if *waiting >= TERMINAL_WRITES_WAITING_LIMIT {
            return Err(DomainError::new(
                format!(
                    "{TERMINAL_WRITES_WAITING_LIMIT} writes of this connection already wait on \
                     shell {}",
                    self.terminal_id.as_str()
                ),
                RefusalCode::TerminalWriteLimitReached,
            )
            .with_detail(json!({
                "terminalId": self.terminal_id,
                "limit": TERMINAL_WRITES_WAITING_LIMIT,
            })));
        }
        *waiting += 1;
        Ok(WaitingWrite {
            shell: Arc::downgrade(self),
            transport_id,
        })
    }

    fn lock_pastes(&self) -> MutexGuard<'_, ShellPastes> {
        self.pastes
            .lock()
            .expect("no panic holds a shell's pastes, since a panic ends the daemon")
    }

    fn lock_waiting_writes(&self) -> MutexGuard<'_, HashMap<TransportId, usize>> {
        self.waiting_writes
            .lock()
            .expect("no panic holds a shell's write counts, since a panic ends the daemon")
    }
}

impl AdmittedShellWrite {
    /// Answers once the terminal's write queue takes the write. Fails with a refusal the write met
    /// in line (`terminal.paste.ended` for a part of a paste that ended before it),
    /// `terminal.notFound` once the shell closed, and as a fault when the system refused
    /// the write; a write to a shell whose program has exited goes nowhere and is answered.
    pub async fn answered(self) -> Result<NullPayload, HandlerError> {
        let taken = match self.admission.admitted().await {
            Ok(taken) => taken,
            Err(refusal) => {
                return Err(match &self.paste_part {
                    Some((shell, paste_id)) => shell.refuse_ended_paste(Some(paste_id), refusal),
                    None => refusal,
                }
                .into());
            }
        };
        match taken.await {
            Ok(()) => Ok(NullPayload),
            Err(TerminalWriteError::Closed) => Err(terminal_not_found(&self.terminal_id).into()),
            Err(TerminalWriteError::Ended) => {
                tracing::debug!(
                    terminal = self.terminal_id.as_str(),
                    "a write came after the shell's program exited, so it goes nowhere"
                );
                Ok(NullPayload)
            }
            Err(error @ TerminalWriteError::Failed(_)) => Err(HandlerError::Internal(
                Box::new(error) as Box<dyn Error + Send + Sync>,
            )),
        }
    }
}

impl Drop for WaitingWrite {
    fn drop(&mut self) {
        // A shell's input gone has no counts left to keep.
        let Some(shell) = self.shell.upgrade() else {
            return;
        };
        let mut waiting_writes = shell.lock_waiting_writes();
        if let Some(waiting) = waiting_writes.get_mut(&self.transport_id) {
            *waiting -= 1;
            if *waiting == 0 {
                waiting_writes.remove(&self.transport_id);
            }
        }
    }
}

#[cfg(test)]
mod tests;
