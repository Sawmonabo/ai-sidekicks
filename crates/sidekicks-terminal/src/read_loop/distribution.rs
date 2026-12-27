//! The daemon end of a remote or protected PTY. Acknowledgments preserve paste interruption,
//! ordering and the write window even while the shell is producing output.

use std::collections::HashMap;
use std::io;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use sidekicks_platforms::wsl::{read_frame, write_frame};
use sidekicks_platforms::{PathRules, TerminalWaker};
use sidekicks_std::mutex_lock::lock;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use vte::ansi::Processor;

use super::control::{PasteCutCommand, ResizeCommand, TerminalControl};
use super::output::OutputChunk;
use super::{Channels, OUTPUT_BYTES, StartedLoop, channels};
use crate::foreground::{Job, JobAnswer};
use crate::input::answers::AnswerBytes;
use crate::input::queue::{WriteAnswer, answer_write};
use crate::wsl::{Command, Failure, PtyStream, Report};
use crate::{
    KillError, OutputFilter, PasteCut, ScreenListener, SpawnedTerminal, TerminalAnswers,
    TerminalClose, TerminalError, TerminalExit, TerminalHandle, TerminalScreen, TerminalSignal,
    Terminals,
};

type Pending = Mutex<HashMap<u64, Waiting>>;

// A close may spend two seconds each on hangup, terminate and kill before acknowledging.
const CLOSE_BOUND: Duration = Duration::from_secs(8);

enum Waiting {
    Write(Option<WriteAnswer>, Option<AnswerBytes>),
    Cut(PasteCutCommand),
    Resize(ResizeCommand),
    Signal(oneshot::Sender<io::Result<()>>),
    Job(oneshot::Sender<io::Result<JobAnswer>>),
    Pause,
}

enum Stop {
    Signal(TerminalSignal, oneshot::Sender<io::Result<()>>),
    Job(u64, Job, oneshot::Sender<io::Result<JobAnswer>>),
    Release(u64),
    Close,
}

/// Controls that must reach the PTY's own process group in the distribution.
pub(crate) struct Remote {
    /// The platform owning the terminal interprets its input.
    pub(crate) rules: PathRules,
    launcher: Option<u32>,
    stop: mpsc::UnboundedSender<Stop>,
    paused: watch::Sender<bool>,
    budget: Arc<Semaphore>,
    closing: Notify,
    close_failure: Mutex<Option<Arc<io::Error>>>,
}

impl Remote {
    /// Sends a command operation to the owner of the terminal's foreground process group.
    pub(crate) async fn job(&self, command: u64, job: Job) -> io::Result<JobAnswer> {
        let (answer, receiver) = oneshot::channel();
        self.stop
            .send(Stop::Job(command, job, answer))
            .map_err(io::Error::other)?;
        receiver.await.map_err(io::Error::other)?
    }

    /// Ends the guest observer unless the terminal already closed with it.
    pub(crate) fn release(&self, command: u64) {
        if self.stop.send(Stop::Release(command)).is_err() {
            tracing::debug!("the terminal closed before its last command");
        }
    }

    /// Apply the final pause state even when the transport was temporarily full.
    pub(crate) fn pause(&self, paused: bool) {
        self.paused.send_replace(paused);
    }

    /// A signal always goes through the distribution's terminal handle, never a local pid.
    pub(crate) async fn signal(&self, signal: TerminalSignal) -> Result<(), KillError> {
        let (answer, receiver) = oneshot::channel();
        self.stop
            .send(Stop::Signal(signal, answer))
            .map_err(|error| KillError::Signal(io::Error::other(error)))?;
        receiver
            .await
            .map_err(|error| KillError::Signal(io::Error::other(error)))?
            .map_err(KillError::Signal)
    }

    /// Closing discards any unread output, including output blocked on a stopped subscriber.
    pub(crate) async fn close(&self, control: &TerminalControl) -> Result<(), KillError> {
        self.budget.close();
        if self.launcher.is_some() {
            // A blocked sandbox write cannot delay a close until its next frame boundary.
            self.closing.notify_one();
            control.child_exited().await;
        } else {
            if !control.has_child_exited() && self.stop.send(Stop::Close).is_err() {
                tracing::debug!("the distribution stream already closed");
            }
            tokio::time::timeout(CLOSE_BOUND, control.child_exited())
                .await
                .map_err(|error| KillError::Signal(io::Error::other(error)))?;
        }
        if let Some(error) = lock(&self.close_failure).as_ref() {
            return Err(KillError::Signal(io::Error::other(Arc::clone(error))));
        }
        Ok(())
    }
}

impl Terminals {
    /// The live launcher for server discovery in the same place. Its pid is never used for
    /// terminal input, control or local-person recognition.
    pub fn listener_root(&self, handle: TerminalHandle) -> Option<u32> {
        let live = crate::lock_live(&self.live);
        let entry = live.get(&handle)?;
        if entry.control.has_child_exited() {
            return None;
        }
        entry
            .control
            .process_id()
            .or_else(|| entry.control.remote.as_ref()?.launcher)
    }

    /// Attach the screen, filter and queues to a distribution or sandbox PTY. Fails during
    /// shutdown or if a screen of this size cannot be opened.
    pub fn attach<L: ScreenListener, F: OutputFilter>(
        &self,
        stream: impl Into<PtyStream>,
        rules: PathRules,
        rows: u16,
        columns: u16,
        listen: impl FnOnce(TerminalAnswers) -> L,
        mut filter: F,
    ) -> Result<SpawnedTerminal<L>, TerminalError> {
        if self.is_draining.load(Ordering::SeqCst) {
            return Err(TerminalError::Draining);
        }
        crate::screen::check_screen_size(rows, columns).map_err(TerminalError::Spawn)?;
        let (stop, stops) = mpsc::unbounded_channel();
        let (paused, pauses) = watch::channel(false);
        let budget = Arc::new(Semaphore::new(OUTPUT_BYTES));
        let PtyStream {
            receiver,
            sender,
            revoked,
            finish,
            launcher,
        } = stream.into();
        let remote = Remote {
            rules,
            launcher,
            stop,
            paused,
            budget: Arc::clone(&budget),
            closing: Notify::new(),
            close_failure: Mutex::new(None),
        };
        let waker = TerminalWaker::new().map_err(TerminalError::Spawn)?;
        let (channels, output) = channels(
            &Handle::current(),
            waker,
            None,
            None,
            |answers| TerminalScreen::new(rows, columns, listen(answers), filter.take_history()),
            Some(remote),
        );
        let control = Arc::clone(&channels.control);
        let screen = Arc::clone(&channels.screen);
        tokio::spawn(async move {
            let pending = Mutex::default();
            let Channels {
                control,
                screen,
                output,
                writes,
                resizes,
                paste_cuts,
                ..
            } = channels;
            let inputs = Inputs {
                stops,
                pauses,
                writes,
                resizes,
                paste_cuts,
            };
            let remote = control
                .remote
                .as_ref()
                .expect("the attached terminal is remote");
            let result = {
                let reports = read_reports(
                    receiver,
                    &pending,
                    screen,
                    &output,
                    Arc::clone(&budget),
                    filter,
                );
                tokio::pin!(reports);
                let result = tokio::select! {
                    biased;
                    () = revoked => None,
                    () = remote.closing.notified() => None,
                    result = async {
                        tokio::select! {
                            result = &mut reports => result,
                            result = write_commands(sender, &pending, inputs) => result,
                        }
                    } => Some(result),
                };
                match result {
                    Some(result) => result,
                    None => {
                        // The writer has dropped, so no more input can reach the helper.
                        // Keep reading until its PTY closes, even with a paused subscriber.
                        budget.close();
                        tokio::time::timeout(CLOSE_BOUND, reports)
                            .await
                            .unwrap_or_else(|error| Err(error.into()))
                    }
                }
            };
            drop(pending);
            let finished = finish.await;
            let outcome = finished.and(result).unwrap_or_else(|error| {
                tracing::warn!(kind = ?error.kind(), "the terminal did not close cleanly");
                *lock(&remote.close_failure) = Some(Arc::new(error));
                TerminalClose::Unconfirmed
            });
            let exit = match outcome {
                TerminalClose::Exited(exit) => exit,
                TerminalClose::Requested | TerminalClose::Unconfirmed => {
                    TerminalExit::unconfirmed()
                }
            };
            control.record_end(outcome);
            control.report_exit(exit);
            drop(output);
        });
        self.track(
            TerminalHandle::mint(),
            StartedLoop {
                control,
                screen,
                output,
            },
        )
    }
}

struct Inputs {
    stops: mpsc::UnboundedReceiver<Stop>,
    pauses: watch::Receiver<bool>,
    writes: mpsc::UnboundedReceiver<crate::input::queue::QueuedWrite>,
    resizes: mpsc::Receiver<ResizeCommand>,
    paste_cuts: mpsc::UnboundedReceiver<PasteCutCommand>,
}

async fn write_commands(
    mut sender: impl AsyncWrite + Unpin,
    pending: &Pending,
    mut inputs: Inputs,
) -> io::Result<TerminalClose> {
    let mut id = 0_u64;
    loop {
        let (command, waiting, bytes) = tokio::select! {
            biased;
            Some(stop) = inputs.stops.recv() => match stop {
                Stop::Job(command, job, answer) => {
                    (Command::Job(command, job), Waiting::Job(answer), None)
                }
                Stop::Release(command) => {
                    write_frame(&mut sender, &(id, Command::Release(command))).await?;
                    id += 1;
                    continue;
                }
                Stop::Signal(signal, answer) => {
                    (Command::Signal(signal), Waiting::Signal(answer), None)
                }
                Stop::Close => {
                    write_frame(&mut sender, &(id, Command::Close)).await?;
                    return std::future::pending().await;
                }
            },
            Ok(()) = inputs.pauses.changed() => {
                (Command::Pause(*inputs.pauses.borrow_and_update()), Waiting::Pause, None)
            }
            Some(resize) = inputs.resizes.recv() => (
                Command::Resize { rows: resize.rows, columns: resize.columns },
                Waiting::Resize(resize),
                None,
            ),
            Some(write) = inputs.writes.recv() => {
                let delivery = write.into_delivery();
                let command = Command::Write {
                    length: delivery.bytes.len(),
                    part: delivery.part,
                    wait_until_written: delivery.wait_until_written,
                };
                let waiting = Waiting::Write(delivery.answer, delivery.held);
                (command, waiting, Some(delivery.bytes))
            }
            Some(cut) = inputs.paste_cuts.recv() => {
                (Command::Cut(cut.key), Waiting::Cut(cut), None)
            }
        };
        lock(pending).insert(id, waiting);
        write_frame(&mut sender, &(id, command)).await?;
        if let Some(bytes) = bytes {
            sender.write_all(&bytes).await?;
        }
        id += 1;
    }
}

async fn read_reports<L: ScreenListener, F: OutputFilter>(
    mut receiver: impl AsyncRead + Unpin,
    pending: &Pending,
    screen: Arc<Mutex<TerminalScreen<L>>>,
    output: &mpsc::UnboundedSender<OutputChunk>,
    budget: Arc<Semaphore>,
    mut filter: F,
) -> io::Result<TerminalClose> {
    let mut processor = Processor::new();
    let mut kept = Vec::new();
    let mut bytes = Vec::new();
    loop {
        let (count, exit) = match read_frame::<Report>(&mut receiver).await? {
            Report::Job(id, result) => {
                let Some(Waiting::Job(answer)) = lock(pending).remove(&id) else {
                    return Err(io::Error::other("unknown PTY job response"));
                };
                if answer.send(result.map_err(io::Error::other)).is_err() {
                    tracing::debug!("the foreground job's caller stopped waiting");
                }
                continue;
            }
            Report::Answer(id, result) => {
                let waiting = lock(pending)
                    .remove(&id)
                    .ok_or_else(|| io::Error::other("Unknown PTY response"))?;
                waiting.answer(result, &screen)?;
                continue;
            }
            // One coalesced send can hold the chunk just taken plus the remaining queue.
            Report::Output(size) if size <= 2 * OUTPUT_BYTES => (size, None),
            Report::Output(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the terminal output exceeded its window",
                ));
            }
            Report::Exit(exit) => (0, Some(exit)),
            Report::Closed => return Ok(TerminalClose::Requested),
        };
        bytes.resize(count, 0);
        receiver.read_exact(&mut bytes).await?;
        kept.clear();
        if exit.is_some() {
            filter.finish(&mut kept);
        } else {
            filter.filter(&bytes, &mut kept);
        }
        for chunk in kept.chunks(OUTPUT_BYTES) {
            let count = u32::try_from(chunk.len()).expect("a chunk fits in the terminal budget");
            let Ok(room) = Arc::clone(&budget).acquire_many_owned(count).await else {
                break;
            };
            let bytes = Bytes::copy_from_slice(chunk);
            lock(&screen).take_output(&mut processor, bytes.clone());
            if output.send(OutputChunk { bytes, room }).is_err() {
                budget.close();
            }
        }
        if let Some(exit) = exit {
            return Ok(TerminalClose::Exited(exit));
        }
    }
}

impl Waiting {
    fn answer<L: ScreenListener>(
        self,
        result: Result<Option<PasteCut>, Failure>,
        screen: &Mutex<TerminalScreen<L>>,
    ) -> io::Result<()> {
        let result = result.map_err(Failure::write_error);
        match self {
            Self::Write(answer, _held) => {
                if let Some(answer) = answer {
                    answer_write(answer, result.map(|_| ()));
                } else if let Err(error) = result {
                    return Err(io::Error::other(error));
                }
            }
            Self::Cut(cut) => {
                let answer = result
                    .map_err(io::Error::other)
                    .and_then(|answer| answer.ok_or_else(|| io::Error::other("Missing PTY cut")));
                if cut.answer.send(answer).is_err() {
                    tracing::debug!("paste cut caller left");
                }
            }
            Self::Resize(resize) => {
                let answer = result
                    .map(|_| lock(screen).resize(resize.rows, resize.columns))
                    .map_err(io::Error::other);
                if resize.answer.send(answer).is_err() {
                    tracing::debug!("resize caller left");
                }
            }
            Self::Job(_) => return Err(io::Error::other("missing PTY job answer")),
            Self::Signal(answer) => {
                if answer
                    .send(result.map(|_| ()).map_err(io::Error::other))
                    .is_err()
                {
                    tracing::debug!("signal caller left");
                }
            }
            Self::Pause => {
                result.map_err(io::Error::other)?;
            }
        }
        Ok(())
    }
}
