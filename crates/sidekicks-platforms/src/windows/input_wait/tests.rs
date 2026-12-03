use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read as _};
use std::os::windows::io::AsRawHandle as _;
use std::os::windows::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;
use alacritty_terminal::tty::{self, Options, Shell};
use windows_sys::Win32::Foundation::{FALSE, GENERIC_READ, GENERIC_WRITE, WAIT_TIMEOUT};
use windows_sys::Win32::System::Console::{
    ENABLE_ECHO_INPUT, GetConsoleMode, GetConsoleProcessList, ReadConsoleW, SetConsoleMode,
};
use windows_sys::Win32::System::Threading::{DETACHED_PROCESS, WaitForSingleObject};

use super::{read_console_input_mode, read_console_input_wait, read_owned_console};
use crate::windows::known_folder::system_folder;
use crate::windows::terminal::open_console_input;

const TEST_NAME: &str = "windows::input_wait::tests::only_owned_console_reads_mark_a_wait";
const FIXTURE: &str = "SIDEKICKS_TEST_INPUT_WAIT_FIXTURE";
const FILE: &str = "SIDEKICKS_TEST_INPUT_WAIT_FILE";
const COMMAND_PID: &str = "SIDEKICKS_TEST_INPUT_WAIT_PID";
const DEADLINE: Duration = Duration::from_secs(4);

#[test]
fn only_owned_console_reads_mark_a_wait() -> io::Result<()> {
    if let Some(fixture) = std::env::var_os(FIXTURE) {
        let path = std::env::var_os(FILE).expect("fixture has a file");
        let path = Path::new(&path);
        if fixture == "observe" {
            assert_detached();
            let pid = std::env::var(COMMAND_PID)
                .expect("fixture has a command id")
                .parse()
                .expect("command id is numeric");
            let mode = read_console_input_mode(pid);
            assert_detached();
            let wait = read_console_input_wait(pid);
            assert_detached();
            if mode.is_ok() {
                let refusal = read_owned_console::<()>(pid, |_| {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "sample refused"))
                })
                .expect_err("the forced sample error is returned");
                assert_eq!(refusal.kind(), io::ErrorKind::InvalidData);
                assert_detached();
            }
            let result = match (mode, wait) {
                (Ok(mode), Ok(wait)) => {
                    assert!(mode.accepts_input);
                    assert_eq!(mode, wait.mode);
                    match wait.wait {
                        Ok(is_waiting) => format!("{is_waiting} {}", mode.is_echo_off),
                        Err(error) => format!("unknown {}: {error}", mode.is_echo_off),
                    }
                }
                (Err(mode), Err(wait)) => format!("{:?} {:?}", mode.kind(), wait.kind()),
                other => format!("{other:?}"),
            };
            return fs::write(path, result);
        }
        return run_fixture(path, &fixture);
    }

    let executable = std::env::current_exe()?;
    let folder = tempfile::tempdir()?;
    let process_not_ours = observe(
        &executable,
        &folder.path().join("refused"),
        std::process::id(),
    )?;
    assert_eq!(process_not_ours, "PermissionDenied PermissionDenied");
    for (fixture, expected) in [
        ("read", "true true"),
        ("ready", "true true"),
        ("quiet", "false false"),
        ("quiet-masked", "false true"),
        ("pipe", "false false"),
    ] {
        let ready = folder.path().join(format!("{fixture}-ready"));
        let result = folder.path().join(format!("{fixture}-result"));
        let options = Options {
            shell: Some(Shell::new(
                executable.to_string_lossy().into_owned(),
                vec!["--exact".to_owned(), TEST_NAME.to_owned()],
            )),
            working_directory: Some(system_folder()),
            env: HashMap::from([
                (FIXTURE.to_owned(), fixture.to_owned()),
                (FILE.to_owned(), ready.to_string_lossy().into_owned()),
            ]),
            escape_args: true,
            ..Options::default()
        };
        let terminal = tty::new(
            &options,
            WindowSize {
                num_lines: 24,
                num_cols: 80,
                cell_width: 0,
                cell_height: 0,
            },
            0,
        )
        .unwrap_or_else(|error| panic!("start the {fixture} console: {error}"));
        let pid = terminal
            .child_watcher()
            .pid()
            .expect("the command has an id");
        let deadline = Instant::now() + DEADLINE;
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "console fixture readiness: {fixture}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let sample = observe(&executable, &result, pid.get());
        drop(terminal);
        assert_eq!(sample?, expected, "console fixture: {fixture}");
    }
    Ok(())
}

fn assert_detached() {
    let mut process_id = 0;
    // SAFETY: Windows can write up to one process id into this live buffer.
    let count = unsafe { GetConsoleProcessList(&raw mut process_id, 1) };
    assert_eq!(count, 0, "the observer has a console attachment");
}

fn observe(executable: &Path, result: &Path, pid: u32) -> io::Result<String> {
    let mut observer = Command::new(executable)
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(FIXTURE, "observe")
        .env(FILE, result)
        .env(COMMAND_PID, pid.to_string())
        .creation_flags(DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + DEADLINE;
    while observer.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            observer.kill()?;
            let status = observer.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the console observer timed out and ended with {status}"),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = observer.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "the console observer exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    fs::read_to_string(result).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("read the observer's sample at {result:?}: {error}"),
        )
    })
}

fn run_fixture(ready: &Path, fixture: &OsStr) -> io::Result<()> {
    if fixture == "quiet" {
        fs::write(ready, "quiet")?;
        thread::sleep(DEADLINE * 2);
        return Ok(());
    }
    if fixture == "pipe" {
        let (mut input, _writer) = io::pipe()?;
        fs::write(ready, "blocked on an anonymous pipe")?;
        return input.read_exact(&mut [0]);
    }
    let input = open_console_input(GENERIC_READ | GENERIC_WRITE)?;
    let mut mode = 0;
    // SAFETY: this fixture owns the private console and Windows writes one local mode value.
    if unsafe { GetConsoleMode(input.as_raw_handle(), &raw mut mode) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the input remains open and the new mode changes only echo on this fixture.
    if unsafe { SetConsoleMode(input.as_raw_handle(), mode & !ENABLE_ECHO_INPUT) } == FALSE {
        return Err(io::Error::last_os_error());
    }
    fs::write(ready, "reading")?;
    if fixture == "quiet-masked" {
        thread::sleep(DEADLINE * 2);
        return Ok(());
    }
    if fixture == "ready" {
        // SAFETY: the fixture owns this live input handle and the wait is bounded.
        let result = unsafe { WaitForSingleObject(input.as_raw_handle(), 8_000) };
        assert_eq!(result, WAIT_TIMEOUT, "the private console gets no input");
        return Ok(());
    }
    let mut text = [0_u16; 16];
    let mut read = 0;
    // SAFETY: this is the fixture's private console, and both output buffers are live.
    let result = unsafe {
        ReadConsoleW(
            input.as_raw_handle(),
            text.as_mut_ptr().cast(),
            u32::try_from(text.len()).expect("test buffer fits in u32"),
            &raw mut read,
            std::ptr::null(),
        )
    };
    if result == FALSE {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
