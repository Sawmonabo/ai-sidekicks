//! A shell's PTY: how it opens through the daemon's `shell` mode, the launch frame the mode reads
//! after the daemon confirms its start, and the hold on the shell that stays with the PTY.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_platforms::{PathRules, Pty, ShellContainment, ShellLaunchWriter, ShellStart};
use tokio::runtime::Handle;

/// A program and the arguments it starts with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandLine {
    /// The program to run.
    pub program: String,
    /// The arguments it starts with, in order.
    pub arguments: Vec<String>,
}

/// One shell the `shell` mode may start: its program, arguments, folder and environment.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShellCommand {
    /// The shell's program: an absolute path, or a bare name looked up on the environment's `PATH`.
    pub program: String,
    /// The arguments the shell's program starts with.
    pub arguments: Vec<String>,
    /// Exactly the shell's environment, in order; a later entry with a name already given wins.
    /// A name is never empty and holds no `=`, and no name or value holds a NUL.
    pub environment: Vec<(String, String)>,
    /// The folder the `shell` mode starts the shell in.
    pub folder: PathBuf,
    /// Text the shell parses itself, which the `shell` mode writes after the shell's arguments
    /// exactly as given.
    pub raw_command_tail: Option<String>,
}

/// The launch and initial size of one terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnRequest {
    /// Set for a provider or agent-owned shell before it becomes visible to caller checks.
    pub starts_with_agent: bool,
    /// The shell the person's terminal runs.
    pub shell: ShellCommand,
    /// The folder the PTY spawns the `shell` mode in, one no person removes.
    pub working_directory: PathBuf,
    /// The terminal's height in rows.
    pub rows: u16,
    /// The terminal's width in columns.
    pub columns: u16,
    /// The daemon's shell mode, which reads the launch from the confirmed connection.
    pub shell_start: CommandLine,
}

/// A shell's open PTY and the daemon's hold on it, released together once the shell has ended.
pub(crate) struct OpenedPty {
    /// The shell's PTY.
    pub(crate) pty: Pty,
    /// The shell's containment.
    pub(crate) hold: ShellContainment,
}

/// Opens the shell's PTY and starts the daemon's `shell` mode in it, in `working_directory`, then
/// confirms to the mode that the daemon started it and moves it into its own containment, before
/// any launch is written; blocking, so it runs on the daemon's spawner thread, which starts no
/// other child between the confirmation's opening and its writing, inside `runtime`, which the
/// confirmation's pipe registers with on Windows. Fails with `NotADirectory` when the mode's
/// folder is not a folder, with `InvalidInput` when the system reports no process id, and with the
/// system's error when the terminal cannot open, the shell mode cannot start or its confirmation
/// fails. A failed confirmation ends the program.
pub(crate) fn open_pty(
    request: &SpawnRequest,
    runtime: &Handle,
) -> io::Result<(ShellLaunchWriter, OpenedPty)> {
    let _entered = runtime.enter();
    if !request.working_directory.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            format!("{} is not a folder", request.working_directory.display()),
        ));
    }
    let (writer, pty, process_id) = ShellStart::open_terminal(
        Path::new(&request.shell_start.program),
        &request.shell_start.arguments,
        &request.working_directory,
        request.rows,
        request.columns,
    )?;
    Ok((
        writer,
        OpenedPty {
            pty,
            hold: ShellContainment::new(process_id),
        },
    ))
}

impl SpawnRequest {
    /// The frame the `shell` mode reads: one launch, its environment with one entry per name.
    /// Fails with `InvalidInput` for an environment entry the mode could not hand on, a folder that
    /// is not text, or a launch past the frame's bound.
    pub(crate) fn launch_frame(&self) -> io::Result<Vec<u8>> {
        shell_start(&self.shell).encode()
    }
}

impl OpenedPty {
    /// Ends the shell's program and releases the PTY, `mark_exited` running once the program has
    /// exited, then drops the hold; blocking, so it runs off the runtime's workers.
    pub(crate) fn release(self, mark_exited: impl FnOnce()) {
        sidekicks_platforms::release_terminal(self.pty, mark_exited);
        drop(self.hold);
    }
}

// `command` as the `shell` mode starts it, each name's last value kept in its first place.
fn shell_start(command: &ShellCommand) -> ShellStart {
    let mut environment: Vec<(String, String)> = Vec::with_capacity(command.environment.len());
    let mut position_of_name = HashMap::new();
    for (name, value) in &command.environment {
        match position_of_name.entry(PathRules::NATIVE.environment_name_key(name)) {
            Entry::Occupied(position) => {
                environment[*position.get()] = (name.clone(), value.clone());
            }
            Entry::Vacant(position) => {
                position.insert(environment.len());
                environment.push((name.clone(), value.clone()));
            }
        }
    }
    ShellStart {
        program: command.program.clone(),
        arguments: command.arguments.clone(),
        raw_command_tail: command.raw_command_tail.clone(),
        folder: command.folder.clone(),
        environment,
    }
}
