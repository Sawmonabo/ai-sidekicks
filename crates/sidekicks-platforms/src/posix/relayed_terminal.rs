//! A relayed command's pseudoterminal, including byte copies, process control and input
//! observations.

use std::io::{self, Read as _, Write as _};
use std::process::ExitStatus;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, Once, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;

use crate::input_wait::cheap_input_check_delay;
use crate::posix::command_wrapper::{
    RawStandardInput, TerminalOutputWatch, blocking_terminal_master, end_terminal_session,
    handle_wrapper_signals, read_standard_input_window_size, signal_foreground_group,
    wait_for_terminal_command,
};
use crate::posix::terminal::{inner::start_inner_terminal, read_terminal_master};
use crate::relayed_terminal::{
    RelayedTerminalCommand, RelayedTerminalObserver, RelayedTerminalReading,
};
use crate::terminal::InnerTerminal;
use crate::{InputTerminal, reap_taken_in_orphans_except, wait_for_exit};

/// The window a command's terminal opens at when the wrapper's own standard input is no terminal.
const FALLBACK_WINDOW: WindowSize = WindowSize {
    num_lines: 24,
    num_cols: 80,
    cell_width: 0,
    cell_height: 0,
};

/// How many of the command's last output bytes the wrapper keeps for its last line: 1 KiB, more
/// than the last line of a terminal's screen holds, which is where a prompt sits.
const OUTPUT_TAIL_BYTES: usize = 1024;

/// The most one read takes as bytes are copied either way between the provider's terminal and
/// the command's: each piece is passed on at once, so the buffer stays small.
const COPY_CHUNK_BYTES: usize = 4096;

/// How long the output copier waits for more output, once the terminal's command exited, before it
/// takes the output as ended: 10 ms, a wait short enough that no one sees it.
const OUTPUT_QUIET: Duration = Duration::from_millis(10);

/// The longest the wrapper drains a terminal whose output keeps coming after its command exited, as
/// a background process holding the terminal open can make it: 2 s.
const OUTPUT_DRAIN_CAP: Duration = Duration::from_secs(2);

/// What the terminal's output thread shares with the reporter and the wrapper: the output's last
/// bytes and when the last came, with the signal each new piece raises, and whether the command
/// exited, after which the copier ends at the first quiet `OUTPUT_QUIET`.
struct OutputTail {
    bytes: Vec<u8>,
    last_output: Instant,
    has_command_exited: bool,
}

/// The output's tail and the signal its thread raises on each piece.
type SharedTail = Arc<(Mutex<OutputTail>, Condvar)>;

/// Runs the command's wrapper as leader of an inner terminal, relays its streams and reports
/// actual exit after output is drained. The caller owns command-channel stops and observations.
pub fn run_relayed_terminal(
    command: RelayedTerminalCommand<'_>,
    observer: &Arc<dyn RelayedTerminalObserver>,
) -> io::Result<ExitStatus> {
    let window = match read_standard_input_window_size() {
        Ok(window) => window.unwrap_or(FALLBACK_WINDOW),
        Err(error) => {
            observer.warn(&format!("could not read its terminal's size: {error}"));
            FALLBACK_WINDOW
        }
    };
    let restart = command.restart.expect("terminal commands have a restart")()?;
    let terminal = Arc::new(start_inner_terminal(
        &restart.program,
        &restart.argument_zero,
        &restart.arguments,
        window,
    )?);
    let setup = blocking_terminal_master(&terminal.pty).and_then(|master| {
        let watch = TerminalOutputWatch::new(&master)?;
        Ok((master, Arc::new(watch)))
    });
    let (master, output_watch) = match setup {
        Ok(setup) => setup,
        Err(error) => {
            if let Err(stop_error) = end_terminal_session(&terminal.pty) {
                observer.warn(&format!(
                    "could not end its command's terminal: {stop_error}"
                ));
            }
            return Err(error);
        }
    };
    observer.started();
    let raw_input = RawStandardInput::enter().unwrap_or_else(|error| {
        observer.warn(&format!("could not set its terminal raw: {error}"));
        None
    });
    let tail: SharedTail = Arc::new((
        Mutex::new(OutputTail {
            bytes: Vec::new(),
            last_output: Instant::now(),
            has_command_exited: false,
        }),
        Condvar::new(),
    ));
    copy_input(&master, observer.as_ref());
    let output_ended = copy_output(
        master,
        Arc::clone(&output_watch),
        Arc::clone(&tail),
        observer.as_ref(),
    );
    let running = Arc::new(Mutex::new(true));
    let signaled = Arc::clone(&terminal);
    let signal_observer = Arc::clone(observer);
    let signal_running = Arc::clone(&running);
    let reap_observer = Arc::clone(observer);
    let command_id = terminal.process_id;
    let reaped = move || {
        // The terminal's leader is the command, which the wait below reaps.
        if let Err(error) = reap_taken_in_orphans_except(Some(command_id)) {
            reap_observer.warn(&format!("could not reap its command's orphans: {error}"));
        }
    };
    if let Err(error) = handle_wrapper_signals(
        move |signal| {
            if *signal_running
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                && let Err(error) = signal_foreground_group(&signaled.pty, signal)
            {
                signal_observer.warn(&format!("could not pass a signal on: {error}"));
            }
        },
        reaped,
    ) {
        observer.warn(&format!("cannot pass its signals on: {error}"));
    }
    let stopped = Arc::clone(&terminal);
    let stop_running = Arc::clone(&running);
    observer.follow_stops(Box::new(move |acknowledge| {
        let running = stop_running.lock().unwrap_or_else(PoisonError::into_inner);
        if *running {
            end_terminal_session(&stopped.pty)?;
            acknowledge();
        }
        Ok(())
    }));
    let reporting = observer.observes_input().then(|| {
        report_terminal(
            Arc::clone(&terminal),
            Arc::clone(observer),
            Arc::clone(&tail),
        )
    });
    let gone = wait_for_exit(terminal.process_id, None);
    tail.0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .has_command_exited = true;
    tail.1.notify_one();
    if let Err(error) = output_watch.wake() {
        observer.warn(&format!(
            "could not wake its output copier at its command's exit: {error}"
        ));
    }
    let status = {
        let mut running = running.lock().unwrap_or_else(PoisonError::into_inner);
        *running = false;
        gone.and_then(|_| wait_for_terminal_command(&terminal.pty))
    };
    if let Some(reporting) = reporting {
        let result = reporting.and_then(|thread| {
            // A thread's panic payload can be any type and need not be displayable.
            thread
                .join()
                .map_err(|_panic_payload| io::Error::other("the terminal reporter panicked"))
        });
        if let Err(error) = result {
            observer.warn(&format!("could not report its terminal: {error}"));
        }
    }
    if let Ok(Err(error)) = output_ended.recv_timeout(OUTPUT_DRAIN_CAP) {
        observer.warn(&format!(
            "could not tell whether its command's output is all copied: {error}"
        ));
    }
    if let Some(raw_input) = raw_input
        && let Err(error) = raw_input.leave()
    {
        observer.warn(&format!(
            "could not put its terminal back from raw: {error}"
        ));
    }
    let status = status?;
    observer.exited(status);
    Ok(status)
}

/// Copies what is typed into the provider's terminal into the command's, on a thread of its own.
fn copy_input(master: &std::fs::File, observer: &dyn RelayedTerminalObserver) {
    let mut master = match master.try_clone() {
        Ok(master) => master,
        Err(error) => {
            observer.warn(&format!("cannot pass its input on: {error}"));
            return;
        }
    };
    let copied = thread::Builder::new()
        .name("command input".to_owned())
        .spawn(move || {
            let mut input = io::stdin().lock();
            let mut buffer = [0_u8; COPY_CHUNK_BYTES];
            loop {
                // The provider's terminal closing ends the input, as a read error does.
                match input.read(&mut buffer) {
                    Ok(0) | Err(_) => return,
                    Ok(count) => {
                        if master.write_all(&buffer[..count]).is_err() {
                            return;
                        }
                    }
                }
            }
        });
    if let Err(error) = copied {
        observer.warn(&format!("cannot pass its input on: {error}"));
    }
}

/// Copies the command's output into the provider's terminal on a thread of its own, keeping its
/// last bytes in `tail`, until, once the command exited, no output comes for `OUTPUT_QUIET`: the
/// terminal's own handle keeps its program side open while the command's leader lives, so the end
/// is read from the exit, not from a close the command's own redirections cause. It reads only
/// once `output_watch` sees output, so the wake at the exit reaches it; the receiver hears once the
/// output has ended, with the error that kept the copier from telling whether more was coming.
fn copy_output(
    mut master: std::fs::File,
    output_watch: Arc<TerminalOutputWatch>,
    tail: SharedTail,
    observer: &dyn RelayedTerminalObserver,
) -> mpsc::Receiver<io::Result<()>> {
    let (ended, output_ended) = mpsc::channel();
    let copied = thread::Builder::new()
        .name("command output".to_owned())
        .spawn(move || {
            let mut output = io::stdout().lock();
            let mut buffer = [0_u8; COPY_CHUNK_BYTES];
            let (kept, piece_came) = &*tail;
            let mut copied = Ok(());
            loop {
                let has_command_exited = kept
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .has_command_exited;
                match output_watch.wait(has_command_exited.then_some(OUTPUT_QUIET)) {
                    Ok(true) => {}
                    // Woken by the exit, the copier reads the flag again.
                    Ok(false) if !has_command_exited => continue,
                    Ok(false) => break,
                    Err(error) => {
                        copied = Err(error);
                        break;
                    }
                }
                // The program side stays open while the leader lives, so an error or an empty
                // read means every holder is gone or, on macOS, the leader exited (macOS shuts
                // the program side for everyone at its session leader's exit).
                let Ok(count) = master.read(&mut buffer) else {
                    break;
                };
                if count == 0 {
                    break;
                }
                let piece = &buffer[..count];
                if output
                    .write_all(piece)
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    break;
                }
                let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
                kept.bytes.extend_from_slice(piece);
                let excess = kept.bytes.len().saturating_sub(OUTPUT_TAIL_BYTES);
                kept.bytes.drain(..excess);
                kept.last_output = Instant::now();
                piece_came.notify_one();
            }
            // The receiver is gone once the wrapper stopped waiting, which leaves no one to tell.
            ended.send(copied).unwrap_or_default();
        });
    if let Err(error) = copied {
        observer.warn(&format!("cannot pass its output on: {error}"));
    }
    output_ended
}

/// Reports what the command's terminal master shows and the output's tail on a thread of its own,
/// at the cheap checks' delays after the last output, each output re-arming them so nothing is
/// read while output flows, and only when it changed since the last report.
fn report_terminal(
    terminal: Arc<InnerTerminal>,
    observer: Arc<dyn RelayedTerminalObserver>,
    tail: SharedTail,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("command terminal".to_owned())
        .spawn(move || {
            let peer_failure_noted = Once::new();
            let mut last_report = None;
            let (kept, piece_came) = &*tail;
            let mut armed_at = kept
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .last_output;
            let mut checks_done = 0;
            loop {
                let output_tail = {
                    let tail = kept.lock().unwrap_or_else(PoisonError::into_inner);
                    if tail.has_command_exited {
                        return;
                    }
                    if tail.last_output != armed_at {
                        armed_at = tail.last_output;
                        checks_done = 0;
                    }
                    let due = armed_at + cheap_input_check_delay(checks_done);
                    let now = Instant::now();
                    if now < due {
                        drop(
                            piece_came
                                .wait_timeout(tail, due - now)
                                .unwrap_or_else(PoisonError::into_inner),
                        );
                        continue;
                    }
                    String::from_utf8_lossy(&tail.bytes).into_owned()
                };
                checks_done += 1;
                let master = match read_terminal_master(&terminal.pty, &peer_failure_noted) {
                    Ok(master) => master,
                    // The terminal's session ends with its leader's exit, which ends the reports.
                    Err(_ended) => return,
                };
                let report = (master, output_tail);
                if last_report.as_ref() != Some(&report) {
                    observer.input_read(RelayedTerminalReading::Terminal {
                        terminal: InputTerminal {
                            device: terminal.device,
                            master: report.0,
                        },
                        output_tail: report.1.clone(),
                    });
                    last_report = Some(report);
                }
            }
        })
}
