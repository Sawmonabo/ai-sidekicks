//! Native console exercise using an outer `ConPTY` and child stand-ins.

use std::ffi::OsStr;
use std::io::{self, BufRead as _, PipeWriter, Read as _, Write as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _, OwnedHandle};
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{FALSE, TRUE};
use windows_sys::Win32::System::Console::{CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::Win32::System::JobObjects::TerminateJobObject;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, ExitProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    ResumeThread,
};

use super::{
    CONSOLE_MODE, ENABLE_ECHO_INPUT, PseudoConsole, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    WindowSize, console_mode, launch, read_standard_input_window_size, release_pseudo_console,
    run_command_console, set_mode, wait_handle,
};
use crate::test_program::{harness_test_name, this_test_program};
use crate::windows::pinned_process::{open_process, read_exit_code};

const BOUND: Duration = Duration::from_secs(20);
const CHILD_EXIT: i32 = 0x1234;
const ECHOED_LINE: &str = "input-with-accent-é";
const HIDDEN_LINE: &str = "secret-console-sample";
const FOLLOWUP_LINE: &str = "continued through descendant";
static RECEIVED_INTERRUPT: AtomicBool = AtomicBool::new(false);

struct OuterConsole {
    launch: launch::ConsoleCommand,
    input: PipeWriter,
    chunks: Receiver<Vec<u8>>,
    reader: JoinHandle<()>,
    console: PseudoConsole,
    directory: tempfile::TempDir,
}

#[test]
fn a_nested_command_has_the_outer_size_and_receives_terminal_input_once() {
    let OuterConsole {
        launch,
        mut input,
        chunks,
        reader,
        console,
        directory,
    } = start_outer_console("the_wrapper_stand_in");
    let mut transcript = Vec::new();
    let deadline = Instant::now() + BOUND;
    read_through(&chunks, &mut transcript, "visible>", deadline);
    let child = pin_inner_command(&directory);
    write!(input, "{ECHOED_LINE}\r").expect("line goes through nested console");
    read_through(&chunks, &mut transcript, "hidden>", deadline);
    write!(input, "{HIDDEN_LINE}\r").expect("hidden line goes through nested console");
    read_through(&chunks, &mut transcript, "end-input>", deadline);
    input
        .write_all(b"\x1a\r")
        .expect("Ctrl+Z and Enter reaches the inner console");
    read_through(&chunks, &mut transcript, "interrupt>", deadline);
    input
        .write_all(b"\x03")
        .expect("ETX goes through nested console");
    read_through(&chunks, &mut transcript, "interrupt-received", deadline);
    assert!(wait_handle(child.as_raw_handle(), 3_000).expect("wait for nested command"));
    assert_eq!(
        read_exit_code(child.as_handle()).expect("native command status"),
        CHILD_EXIT as u32
    );
    if release_pseudo_console().is_some() {
        read_through(&chunks, &mut transcript, "descendant-ready>", deadline);
        let status = read_fixture_file(&directory.path().join("command-exit"), deadline);
        assert_eq!(status, CHILD_EXIT.to_string());
        write!(input, "{FOLLOWUP_LINE}\r").expect("input reaches the surviving descendant");
        read_through(&chunks, &mut transcript, "descendant-read", deadline);
    }
    read_through(&chunks, &mut transcript, "wrapper-restored", deadline);
    assert!(
        wait_handle(launch.process.as_raw_handle(), 20_000).expect("wait for wrapper"),
        "{transcript:?}"
    );
    assert_eq!(
        read_exit_code(launch.process.as_handle()).expect("wrapper status"),
        0
    );
    let output = String::from_utf8_lossy(&transcript);
    assert_eq!(output.matches(ECHOED_LINE).count(), 1, "{output:?}");
    assert!(!output.contains(HIDDEN_LINE), "{output:?}");
    drop(input);
    drop(launch);
    drop(chunks);
    drop(console);
    reader.join().expect("join outer output");
}

#[test]
fn a_stalled_output_pipe_does_not_hold_the_console_open_after_leader_exit() {
    if release_pseudo_console().is_none() {
        return;
    }
    let directory = tempfile::tempdir().expect("isolated command directory");
    let mut wrapper = stand_in("the_wrapper_with_stalled_output")
        .env("SIDEKICKS_TEST_CONSOLE_CWD", directory.path())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("wrapper with an unread outer output pipe");
    let deadline = Instant::now() + BOUND;
    let id = read_fixture_file(&directory.path().join("descendant-pid"), deadline)
        .parse()
        .expect("native descendant id");
    let descendant = open_process(id, PROCESS_SYNCHRONIZE).expect("pin the output producer");
    let status = read_fixture_file(&directory.path().join("command-exit"), deadline);
    assert_eq!(status, CHILD_EXIT.to_string());
    std::fs::write(directory.path().join("emit-output"), b"ready")
        .expect("start descendant's output");
    let exited = wait_handle(wrapper.as_raw_handle(), 8_000).expect("wait for the wrapper");
    if !exited {
        wrapper.kill().expect("clean up the blocked wrapper");
    }
    let status = wrapper.wait().expect("reap the wrapper");
    assert!(
        exited,
        "the wrapper waited for EOF behind its blocked output"
    );
    assert!(status.success(), "{status}");
    assert!(wait_handle(descendant.as_raw_handle(), 3_000).expect("reap the output producer"));
}

#[test]
fn the_requested_shell_runs_a_script_in_the_command_directory() {
    let directory = tempfile::tempdir().expect("isolated command directory");
    std::fs::write(
        directory.path().join("fixture.cmd"),
        b"@echo off\r\nif not \"%~1\"==\"fixture-argument\" exit /b 86\r\nexit /b 37\r\n",
    )
    .expect("write a local batch fixture");
    let output = stand_in("the_wrapper_launching_the_requested_shell")
        .env("SIDEKICKS_TEST_CONSOLE_CWD", directory.path())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output()
        .expect("run the wrapper with redirected streams");
    assert!(
        output.status.success(),
        "wrapper status {}\nstdout {}\nstderr {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn the_outer_job_ends_a_nested_command_that_ignores_ctrl_c() {
    let OuterConsole {
        launch,
        mut input,
        chunks,
        reader,
        console,
        directory,
    } = start_outer_console("the_wrapper_with_a_resistant_command");
    let mut transcript = Vec::new();
    let deadline = Instant::now() + BOUND;
    read_through(&chunks, &mut transcript, "resistant-ready>", deadline);
    let child = pin_inner_command(&directory);
    input.write_all(b"\x03").expect("deliver the interrupt");
    read_through(&chunks, &mut transcript, "interrupt-ignored", deadline);
    assert!(!wait_handle(child.as_raw_handle(), 0).expect("inner command is still alive"));
    // SAFETY: this privately owned job contains only the test's wrapper and its descendants.
    let terminated = unsafe { TerminateJobObject(launch.job.as_raw_handle(), 1) };
    assert_ne!(terminated, FALSE);
    assert!(wait_handle(launch.process.as_raw_handle(), 3_000).expect("wait for the wrapper"));
    assert!(wait_handle(child.as_raw_handle(), 3_000).expect("wait for the inner command"));
    drop(input);
    drop(launch);
    drop(chunks);
    drop(console);
    reader.join().expect("join outer output");
}

#[test]
#[ignore = "run only as the wrapper with a known shell and working folder"]
fn the_wrapper_launching_the_requested_shell() {
    let folder = std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    let system = std::env::var_os("SystemRoot").expect("system folder");
    let mut shell = std::process::Command::new("cmd");
    shell
        .current_dir(folder)
        .env("PATH", Path::new(&system).join("System32"))
        .env("PATHEXT", ".EXE")
        .args(["/d", "/c", "fixture.cmd", "fixture-argument"]);
    let status = run_command_console(&shell, None, None, |_| {}, |_| {}, || {})
        .expect("run the requested shell in the native console");
    assert_eq!(status.code(), Some(37));
}

#[test]
#[ignore = "run only as the wrapper with a deliberately unread output pipe"]
fn the_wrapper_with_stalled_output() {
    let folder = std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    let error = run_command_console(
        &stand_in("the_stalled_output_leader"),
        None,
        None,
        |_| {},
        |status| {
            let status = status.code().expect("command status");
            std::fs::write(Path::new(&folder).join("command-exit"), status.to_string())
                .expect("publish the fixture command status");
        },
        || {},
    )
    .expect_err("the unread output should time out");
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
    // SAFETY: the fixture is done and its unread pipe cannot carry the test harness summary.
    unsafe { ExitProcess(0) };
}

#[test]
#[ignore = "run only as the leader that leaves an output producer in its console"]
fn the_stalled_output_leader() {
    let folder = std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    #[expect(
        clippy::zombie_processes,
        reason = "the main test waits for this client"
    )]
    let child = stand_in("the_stalled_output_producer")
        .spawn()
        .expect("start a second console client");
    std::fs::write(
        Path::new(&folder).join("descendant-pid"),
        child.id().to_string(),
    )
    .expect("publish the fixture descendant id");
    // SAFETY: the fixture deliberately reports its exit while its descendant remains alive.
    unsafe { ExitProcess(CHILD_EXIT as u32) };
}

#[test]
#[ignore = "run only as the output producer of a terminal with a stalled outer sink"]
fn the_stalled_output_producer() {
    let folder = std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    read_fixture_file(
        &Path::new(&folder).join("emit-output"),
        Instant::now() + BOUND,
    );
    let mut output = io::stdout().lock();
    let bytes = [b'x'; 4096];
    for _ in 0..2048 {
        output
            .write_all(&bytes)
            .expect("write to the inner console");
        output.flush().expect("flush the inner console");
    }
}

#[test]
#[ignore = "run only as the wrapper stand-in in its private console"]
fn the_wrapper_stand_in() {
    let input_before = read_mode(STD_INPUT_HANDLE);
    let output_before = read_mode(STD_OUTPUT_HANDLE);
    let expected_folder =
        std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    let mut child = stand_in("the_inner_command_stand_in");
    child
        .current_dir(&expected_folder)
        .env("SIDEKICKS_TEST_CONSOLE_ARG", "é\t\"quoted\"")
        .env_remove("SIDEKICKS_TEST_CONSOLE_REMOVED")
        .args(["--", "", r"C:\a b\", "a\"b", "ひらがな"]);
    let exit = run_command_console(
        &child,
        Some(OsStr::new("argv zero")),
        None,
        publish_command_id,
        |status| {
            let status = status.code().expect("command status");
            let folder = std::path::Path::new(&expected_folder);
            std::fs::write(folder.join("command-exit"), status.to_string())
                .expect("publish the fixture command status");
        },
        || {},
    )
    .expect("nested console runs");
    assert_eq!(exit.code(), Some(CHILD_EXIT));
    assert_eq!(read_mode(STD_INPUT_HANDLE), input_before);
    assert_eq!(read_mode(STD_OUTPUT_HANDLE), output_before);
    println!("wrapper-restored");
}

#[test]
#[ignore = "run only inside the private inner console"]
fn the_inner_command_stand_in() {
    let size = read_standard_input_window_size()
        .expect("inner console size")
        .expect("inner console");
    assert_eq!((size.num_cols, size.num_lines), (113, 37));
    let args: Vec<_> = std::env::args_os().collect();
    assert_eq!(args[0], "argv zero");
    assert_eq!(
        args[6..],
        ["", r"C:\a b\", "a\"b", "ひらがな"].map(std::ffi::OsString::from)
    );
    let expected_folder =
        std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    assert_eq!(
        std::env::current_dir().expect("inner current directory"),
        std::path::Path::new(&expected_folder)
    );
    assert_eq!(
        std::env::var("SIDEKICKS_TEST_CONSOLE_ARG").as_deref(),
        Ok("é\t\"quoted\"")
    );
    assert_eq!(std::env::var_os("SIDEKICKS_TEST_CONSOLE_REMOVED"), None);

    write_prompt("visible>");
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .expect("echoed line");
    assert_eq!(line.trim_end(), ECHOED_LINE);

    let (handle, mode) = console_mode(STD_INPUT_HANDLE)
        .expect("input mode")
        .expect("inner console");
    set_mode(handle, mode & !ENABLE_ECHO_INPUT).expect("hide input");
    write_prompt("hidden>");
    line.clear();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .expect("hidden line");
    assert_eq!(line.trim_end(), HIDDEN_LINE);
    set_mode(handle, mode).expect("restore echo");

    write_prompt("end-input>");
    line.clear();
    assert_eq!(
        io::stdin()
            .lock()
            .read_line(&mut line)
            .expect("console EOF"),
        0
    );

    assert_ne!(
        mode & super::ENABLE_PROCESSED_INPUT,
        0,
        "inner Ctrl+C is processed"
    );
    wait_for_interrupt("interrupt>");
    println!("interrupt-received");
    if release_pseudo_console().is_some() {
        // This fixture deliberately exits before its interactive child.
        #[expect(
            clippy::zombie_processes,
            reason = "the outer test waits for the surviving child"
        )]
        let _child = stand_in("the_surviving_descendant")
            .spawn()
            .expect("start a second client of the same console");
    }
    // SAFETY: the fixture exits with a native DWORD status after writing its proof.
    unsafe { ExitProcess(CHILD_EXIT as u32) };
}

#[test]
#[ignore = "run only as the private console's surviving client"]
fn the_surviving_descendant() {
    write_prompt("descendant-ready>");
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .expect("read after the initial command exited");
    assert_eq!(line.trim_end(), FOLLOWUP_LINE);
    println!("descendant-read");
}

#[test]
#[ignore = "run only as the stop test's wrapper"]
fn the_wrapper_with_a_resistant_command() {
    run_command_console(
        &stand_in("the_command_that_ignores_ctrl_c"),
        None,
        None,
        publish_command_id,
        |_| {},
        || {},
    )
    .expect("run the resistant command");
    panic!("the fixture should have ended the whole job");
}

#[test]
#[ignore = "run only as the stop test's command"]
fn the_command_that_ignores_ctrl_c() {
    wait_for_interrupt("resistant-ready>");
    println!("interrupt-ignored");
    thread::sleep(BOUND);
    panic!("the fixture should have stopped the command");
}

fn stand_in(name: &str) -> std::process::Command {
    this_test_program(&harness_test_name(module_path!(), name))
}

fn start_outer_console(wrapper_fixture: &str) -> OuterConsole {
    let size = WindowSize {
        num_cols: 113,
        num_lines: 37,
        cell_width: 0,
        cell_height: 0,
    };
    let (mut console, input, mut output) = PseudoConsole::open(size).expect("outer ConPTY");
    let (send, chunks) = mpsc::sync_channel(16);
    let reader = thread::spawn(move || {
        let mut buffer = [0; 4096];
        while let Ok(count) = output.read(&mut buffer) {
            if count == 0 || send.send(buffer[..count].to_vec()).is_err() {
                break;
            }
        }
    });
    let directory = tempfile::tempdir().expect("isolated command directory");
    let mut wrapper = stand_in(wrapper_fixture);
    wrapper
        .env("SIDEKICKS_TEST_CONSOLE_CWD", directory.path())
        .env("SIDEKICKS_TEST_CONSOLE_REMOVED", "removed before start");
    let launch =
        launch::start(&wrapper, None, Some(console.handle), None).expect("outer command attaches");
    // SAFETY: the handle names the primary thread of the suspended wrapper stand-in.
    let resumed = unsafe { ResumeThread(launch.thread.as_raw_handle()) };
    assert_ne!(resumed, u32::MAX);
    console.close_attachment_pipes();
    OuterConsole {
        launch,
        input,
        chunks,
        reader,
        console,
        directory,
    }
}

fn pin_inner_command(directory: &tempfile::TempDir) -> OwnedHandle {
    let id = std::fs::read_to_string(directory.path().join("command-pid"))
        .expect("wrapper published the command pid")
        .parse()
        .expect("native command id");
    open_process(id, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)
        .expect("pin the native test command")
}

fn read_fixture_file(path: &Path, deadline: Instant) -> String {
    loop {
        match std::fs::read_to_string(path) {
            Ok(value) if !value.is_empty() => return value,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!("reading {path:?}: {error}"),
        }
        assert!(Instant::now() < deadline, "waiting for {path:?}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn read_through(
    chunks: &Receiver<Vec<u8>>,
    transcript: &mut Vec<u8>,
    needle: &str,
    deadline: Instant,
) {
    while !String::from_utf8_lossy(transcript).contains(needle) {
        match chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(bytes) => transcript.extend(bytes),
            Err(error) => panic!(
                "waiting for {needle:?}: {error}; output: {:?}",
                String::from_utf8_lossy(transcript)
            ),
        }
    }
}

fn publish_command_id(id: u32) {
    let folder = std::env::var_os("SIDEKICKS_TEST_CONSOLE_CWD").expect("fixture directory");
    std::fs::write(
        std::path::Path::new(&folder).join("command-pid"),
        id.to_string(),
    )
    .expect("publish the fixture command id");
}

fn wait_for_interrupt(prompt: &str) {
    // SAFETY: a null callback enables Ctrl+C delivery even if the test runner ignored it.
    assert_ne!(unsafe { SetConsoleCtrlHandler(None, FALSE) }, FALSE);
    // SAFETY: the operating system calls the static function with a native console event code.
    let installed = unsafe { SetConsoleCtrlHandler(Some(receive_interrupt), TRUE) };
    assert_ne!(installed, FALSE);
    write_prompt(prompt);
    let bound = Instant::now() + BOUND;
    while !RECEIVED_INTERRUPT.load(Ordering::Acquire) {
        assert!(Instant::now() < bound, "Ctrl+C did not reach inner console");
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_mode(stream: u32) -> CONSOLE_MODE {
    console_mode(stream)
        .expect("wrapper mode")
        .expect("wrapper console")
        .1
}

fn write_prompt(prompt: &str) {
    let mut output = io::stdout().lock();
    output.write_all(prompt.as_bytes()).expect("prompt");
    output.flush().expect("flush prompt");
}

unsafe extern "system" fn receive_interrupt(event: u32) -> i32 {
    if event == CTRL_C_EVENT {
        RECEIVED_INTERRUPT.store(true, Ordering::Release);
        return TRUE;
    }
    FALSE
}
