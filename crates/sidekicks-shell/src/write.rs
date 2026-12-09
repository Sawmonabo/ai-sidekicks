//! One shell's input on its way in: each typed write and paste part admitted under the shell's
//! lease in the order the calls came and handed to its terminal at once, the screen copy's answers
//! held behind an open marked paste, and each connection's writes counted while they wait for the
//! terminal's write queue, so a connection's write past [`TERMINAL_WRITES_WAITING_LIMIT`] of them
//! is refused. An agent's run writes its command through the same line.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use futures::future::BoxFuture;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::method_descriptor::NullPayload;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::terminal::{TERMINAL_WRITES_WAITING_LIMIT, TerminalId};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, TransportId};
#[cfg(test)]
use sidekicks_std::pause_point::PausePoint;
use sidekicks_terminal::TerminalWriteError;
use tokio::runtime::Handle;

use crate::control_lease::{ShellControlLease, ShellLeaseCaller, ShellWriter, WriteAdmission};
use crate::paste::{PasteInput, ShellPastePart, ShellPastes};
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

/// A write past its admission step, a connection's counted as waiting until it is answered.
pub struct AdmittedShellWrite {
    terminal_id: TerminalId,
    admission: WriteAdmission<BoxFuture<'static, Result<(), TerminalWriteError>>>,
    /// The count of a connection's write; a run is no connection, so its write has none.
    _waiting: Option<WaitingWrite>,
}

/// One write counted as waiting on its shell until the terminal's write queue answers it or its
/// call ends; dropping it counts it off.
struct WaitingWrite {
    shell: Arc<ShellInput>,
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
    /// order of the calls and refuses it as `ShellControlLease::admit_write` does. A lone key goes
    /// to the terminal here too, where it may go as its signal.
    pub fn admit_write(
        self: &Arc<Self>,
        caller: ShellLeaseCaller,
        input: ShellWriteInput,
    ) -> Result<AdmittedShellWrite, DomainError> {
        let waiting = self.count_waiting(caller.connection.transport_id)?;
        let shell = Arc::clone(self);
        let admission = self
            .lease
            .admit_write(&ShellWriter::Device(caller), move || shell.hand_over(input))?;
        Ok(AdmittedShellWrite {
            terminal_id: self.terminal_id.clone(),
            admission,
            _waiting: Some(waiting),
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
            shell.hand_over(ShellWriteInput::Keys(text))
        })?;
        Ok(AdmittedShellWrite {
            terminal_id: self.terminal_id.clone(),
            admission,
            _waiting: None,
        })
    }

    /// Hands an answer to the program on to the terminal, held until the end mark of an open
    /// marked paste; the screen copy's listener calls it under the screen's lock.
    pub(crate) fn answer(&self, answer: Bytes) {
        if let Some(answer) = self.lock_pastes().hold_answer(answer) {
            (self.hooks.queue_answer)(answer);
        }
    }

    /// Leaves open the paste the pane `output_subscription_id` had open when that subscription
    /// ended, so the parts the pane sends again on its next subscription continue it. Typed keys,
    /// another paste or the shell's end close it first. Called under the lease's lock, so no part
    /// the pane sent before its end reopens the paste after it as one not left open.
    pub(crate) fn leave_paste_of(&self, output_subscription_id: SubscriptionId) {
        self.lock_pastes().leave(output_subscription_id);
    }

    /// Whether the shell has a paste open.
    #[cfg(test)]
    pub(crate) fn has_open_paste(&self) -> bool {
        self.lock_pastes().is_open()
    }

    /// Closes the open paste whichever pane it came through, as the shell changes holder, so the
    /// new holder's keys never land inside it; a paste left open across its stream's end stays,
    /// since its own pane's next part takes the shell again and any other write closes it first.
    pub(crate) fn close_open_paste(&self) {
        let mut pastes = self.lock_pastes();
        let closing = pastes.close_unless_left();
        self.queue_unawaited(closing, "a paste open as its holder changed");
    }

    /// Forgets the open paste and the answers it held, for a shell that takes no more input, and
    /// opens none after, so a part sent after the shell's end leaves no paste open.
    pub(crate) fn clear_pastes(&self) {
        self.lock_pastes().clear();
    }

    /// Puts a paste's close on the terminal's input, called under the pastes' lock so no answer
    /// lands between them; no caller waits on it, so its failure goes to the service log.
    fn queue_unawaited(&self, closing: Option<PasteInput>, what: &'static str) {
        let Some(closing) = closing else {
            return;
        };
        let taken = (self.hooks.queue_write)(closing.bytes);
        for answer in closing.held_answers {
            (self.hooks.queue_answer)(answer);
        }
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

    /// Puts one admitted write on the terminal's input after the close of a paste it ends (keys
    /// end any, a part another) and the answers that waited for that end mark, under the pastes'
    /// lock so no answer lands between them; answers the take of the write's own bytes.
    fn hand_over(
        &self,
        input: ShellWriteInput,
    ) -> BoxFuture<'static, Result<(), TerminalWriteError>> {
        // Read from the screen before the pastes' lock, which the screen's answers take under its.
        let is_bracketed = matches!(input, ShellWriteInput::Paste(_))
            && (self.hooks.is_bracketed_paste_requested)();
        #[cfg(test)]
        self.hand_over_pause.pass_blocking();
        let mut pastes = self.lock_pastes();
        let inputs = match input {
            ShellWriteInput::Keys(text) => {
                let mut inputs: Vec<PasteInput> = pastes.close_all().into_iter().collect();
                inputs.push(PasteInput {
                    bytes: Bytes::from(text),
                    held_answers: Vec::new(),
                });
                inputs
            }
            ShellWriteInput::Paste(part) => pastes.encode_part(part, is_bracketed),
        };
        let mut taken = None;
        for input in inputs {
            taken = Some((self.hooks.queue_write)(input.bytes));
            for answer in input.held_answers {
                (self.hooks.queue_answer)(answer);
            }
        }
        taken.expect("a write always puts its own bytes last")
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
            shell: Arc::clone(self),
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
    /// in line, `terminal.notFound` once the shell closed, and as a fault when the system refused
    /// the write; a write to a shell whose program has exited goes nowhere and is answered.
    pub async fn answered(self) -> Result<NullPayload, HandlerError> {
        let taken = self.admission.admitted().await?;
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
        let mut waiting_writes = self.shell.lock_waiting_writes();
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
