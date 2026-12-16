//! Native Windows discovery and launch. Only the System32 executable is eligible. Listing
//! distributions needs neither a Linux boot nor a read of the user's registry.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::LazyLock;

use alacritty_terminal::vte::{Params, Parser, Perform};
use regex::Regex;
use sidekicks_contracts::place::{DistroName, WslPlace};
use tokio::io::AsyncReadExt as _;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use super::{Distribution, invalid_data};
use crate::windows::command_wrapper::capture_command_console;
use crate::windows::known_folder::system_folder;
use crate::windows::null_device::NULL_DEVICE_PATH;
use crate::windows::pipe_child::start_wsl;
use crate::windows::process_start::environment::command_environment;
use crate::{LastingCommand, PipeChild, ProcessRecord, Spawner};

mod runtime;

pub(super) use runtime::launch;

const MAX_OUTPUT: u64 = 1024 * 1024;
const RUNNING_LIST: &[&str] = &["--list", "--running", "--quiet"];
const VERBOSE_LIST: &[&str] = &["--list", "--verbose"];

pub(super) fn drive_roots() -> io::Result<Vec<PathBuf>> {
    // SAFETY: the function takes no arguments and returns an owned drive bitmask.
    let drives = unsafe { GetLogicalDrives() };
    if drives == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(('A'..='Z')
        .enumerate()
        .filter(|(bit, _)| drives & (1 << bit) != 0)
        .map(|(_, drive)| PathBuf::from(format!("{drive}:\\")))
        .collect())
}

fn command(arguments: &[&str]) -> Command {
    let system = system_folder();
    let mut command = Command::new(system.join("wsl.exe"));
    command
        .current_dir(system)
        .env_remove("WSLENV")
        .env_remove("WSL_UTF8")
        .args(arguments);
    command
}

async fn spawn(spawner: &Spawner, command: Command) -> io::Result<PipeChild> {
    spawner
        .run(move || {
            let arguments = command
                .get_args()
                .map(|value| {
                    value
                        .to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid_data("WSL requires Unicode arguments"))
                })
                .collect::<io::Result<Vec<_>>>()?;
            start_wsl(LastingCommand {
                program: command.get_program().into(),
                arguments,
                environment: command_environment(&command),
                working_folder: system_folder(),
                error_output: OpenOptions::new().write(true).open(NULL_DEVICE_PATH)?,
            })
        })
        .await?
}

async fn capture(spawner: &Spawner, arguments: &[&str]) -> io::Result<(ExitStatus, Vec<u8>)> {
    let PipeChild {
        mut process,
        reader,
        writer,
    } = spawn(spawner, command(arguments)).await?;
    drop(writer);
    let mut output = Vec::new();
    let mut reader = reader.take(MAX_OUTPUT);
    let (status, _) = tokio::try_join!(process.wait(), reader.read_to_end(&mut output))?;
    if output.len() as u64 == MAX_OUTPUT {
        return Err(invalid_data("WSL returned too much output"));
    }
    Ok((status, output))
}

/// Use the binary that started the guest to pin its Linux process before signaling it.
/// The host may have another terminal running in that distribution.
pub(super) async fn stop_server(
    spawner: &Spawner,
    place: &WslPlace,
    executable: &str,
    process: &ProcessRecord,
) -> io::Result<()> {
    use sidekicks_contracts::daemon::lifecycle::DAEMON_KILL_GRACE_MS;

    let record = serde_json::to_string(process).map_err(invalid_data)?;
    let arguments = [
        "--cd",
        "/",
        "--distribution",
        place.distro.as_str(),
        "--exec",
        executable,
        super::SERVER_MODE,
        super::STOP_SERVER,
        &record,
    ];
    let bound =
        std::time::Duration::from_millis(DAEMON_KILL_GRACE_MS) + std::time::Duration::from_secs(2);
    let (status, output) = tokio::time::timeout(bound, capture(spawner, &arguments)).await??;
    completed(status, decode(&output))?;
    Ok(())
}

pub(super) fn decode(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.contains(&0) {
        let pairs: Vec<_> = bytes
            .strip_prefix(&[0xff, 0xfe])
            .unwrap_or(bytes)
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        String::from_utf16_lossy(&pairs)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn completed(status: ExitStatus, output: String) -> io::Result<String> {
    if status.success() {
        return Ok(output);
    }
    Err(io::Error::other(if output.trim().is_empty() {
        format!("wsl.exe exited with {status}")
    } else {
        output
    }))
}

async fn read_list(spawner: &Spawner, arguments: &[&str]) -> io::Result<String> {
    let (status, bytes) = capture(spawner, arguments).await?;
    let output = completed(status, decode(&bytes))?;
    if !output.trim().is_empty() {
        return Ok(output);
    }
    // Some WSL releases occasionally lose redirected list output despite a successful exit.
    let (status, bytes) = capture_command_console(spawner, command(arguments), MAX_OUTPUT).await?;
    if bytes.len() as u64 == MAX_OUTPUT {
        return Err(invalid_data("the WSL console returned too much output"));
    }
    let mut lines = ConsoleLines::default();
    Parser::new().advance(&mut lines, &bytes);
    completed(status, lines.0)
}

#[derive(Default)]
struct ConsoleLines(String);

impl Perform for ConsoleLines {
    fn print(&mut self, character: char) {
        self.0.push(character);
    }

    fn csi_dispatch(
        &mut self,
        params: &Params,
        _intermediates: &[u8],
        _ignore: bool,
        action: char,
    ) {
        // ConPTY can paint the next row with a cursor position, or skip a run of spaces.
        if matches!(action, 'H' | 'f' | 'B' | 'E') {
            self.0.push('\n');
        } else if action == 'C' {
            let width = params
                .iter()
                .next()
                .and_then(|group| group.first())
                .copied()
                .unwrap_or(1);
            self.0
                .extend(std::iter::repeat_n(' ', usize::from(width.clamp(1, 2))));
        }
    }

    fn execute(&mut self, byte: u8) {
        if byte == b'\n' || byte == b'\r' {
            self.0.push('\n');
        }
    }
}

pub(super) async fn discover(spawner: &Spawner) -> io::Result<Vec<Distribution>> {
    if !tokio::fs::try_exists(system_folder().join("wsl.exe")).await? {
        return Ok(Vec::new());
    }
    let verbose = read_list(spawner, VERBOSE_LIST).await?;
    let running = read_list(spawner, RUNNING_LIST).await?;
    let running: HashSet<_> = running.lines().map(str::trim).collect();
    static COLUMNS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r" {2,}").expect("a repeated space is a valid pattern"));
    let mut distributions = Vec::new();
    for line in verbose.lines() {
        let line = line.trim();
        let is_default = line.starts_with('*');
        let mut columns = COLUMNS.split(line.trim_start_matches('*').trim());
        let (Some(name), Some(_state), Some(version)) =
            (columns.next(), columns.next(), columns.next())
        else {
            continue;
        };
        let Ok(version) = version.parse::<u8>() else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("docker-desktop") || lower.starts_with("rancher-desktop") {
            continue;
        }
        if name.contains(['/', '\\']) || matches!(name, "." | "..") || name.starts_with('-') {
            return Err(invalid_data("WSL listed an invalid distribution name"));
        }
        let distro = DistroName::new(name.to_owned())
            .ok_or_else(|| invalid_data("WSL listed an invalid distribution name"))?;
        distributions.push(Distribution {
            place: WslPlace { distro },
            is_running: running.contains(name),
            version,
            is_default,
        });
    }
    distributions.sort_by_key(|entry| !entry.is_default);
    Ok(distributions)
}
