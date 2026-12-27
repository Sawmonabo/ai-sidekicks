//! Native Windows discovery and launch through the machine-wide WSL program. Listing
//! distributions needs neither a Linux boot nor a read of the user's registry.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::{Arc, LazyLock};

use alacritty_terminal::vte::{Params, Parser, Perform};
use regex::Regex;
use sidekicks_contracts::place::{DistroName, WslPlace};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;

use super::client::Purpose;
use super::{Distribution, invalid_data};
use crate::windows::address_opening::can_reach_display;
use crate::windows::command_wrapper::capture_command_console;
use crate::windows::known_folder::{program_files_folder, system_folder};
use crate::windows::null_device::NULL_DEVICE_PATH;
use crate::windows::pipe_child::{SuspendedWsl, prepare_wsl};
use crate::windows::process_start::environment::command_environment;
use crate::{LastingCommand, PipeChild, ProcessRecord, Spawner};

mod runtime;

pub(super) use runtime::{launch, remove_storage};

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

fn wsl_program() -> PathBuf {
    // The Store redirector in System32 may be unavailable outside a login session.
    if !can_reach_display(&[]) {
        let installed = program_files_folder().join("WSL").join("wsl.exe");
        if installed.is_file() {
            return installed;
        }
    }
    system_folder().join("wsl.exe")
}

fn command(arguments: &[&str]) -> Command {
    let system = system_folder();
    let mut command = Command::new(wsl_program());
    command
        .current_dir(system)
        .env_remove("WSLENV")
        .env_remove("WSL_UTF8")
        .args(arguments);
    command
}

async fn prepare_command(spawner: &Spawner, command: Command) -> io::Result<SuspendedWsl> {
    // A timed-out check may still be queued behind another start.
    let cancelled = tokio_util::sync::CancellationToken::new();
    let _cancel = cancelled.clone().drop_guard();
    spawner
        .run(move || {
            if cancelled.is_cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let arguments = command
                .get_args()
                .map(|value| {
                    value
                        .to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid_data("WSL requires Unicode arguments"))
                })
                .collect::<io::Result<Vec<_>>>()?;
            prepare_wsl(LastingCommand {
                program: command.get_program().into(),
                arguments,
                environment: command_environment(&command),
                working_folder: system_folder(),
                error_output: OpenOptions::new().write(true).open(NULL_DEVICE_PATH)?,
            })
        })
        .await?
}

async fn capture_input(child: PipeChild, input: &[u8]) -> io::Result<(ExitStatus, Vec<u8>)> {
    let PipeChild {
        mut process,
        reader,
        mut writer,
    } = child;
    let send = async move {
        let result = writer.write_all(input).await;
        drop(writer);
        result
    };
    let read = async move {
        let mut output = Vec::new();
        reader.take(MAX_OUTPUT).read_to_end(&mut output).await?;
        if output.len() as u64 == MAX_OUTPUT {
            return Err(invalid_data("WSL returned too much output"));
        }
        Ok(output)
    };
    let (status, output, sent) = tokio::try_join!(process.wait(), read, async { Ok(send.await) })?;
    if status.success() {
        sent?;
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
    retired: &Arc<CancellationToken>,
) -> io::Result<()> {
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
    let stop = async {
        Purpose::Cleanup.admit(spawner)?;
        let pending = prepare_command(spawner, command(&arguments)).await?;
        if is_running(spawner, place.distro.as_str(), Purpose::Cleanup).await? {
            Purpose::Cleanup.admit(spawner)?;
            let Some(stop) = super::client::resume_stop(spawner, place, retired, pending)? else {
                return Ok(());
            };
            let (status, output) = capture_input(stop, &[]).await?;
            completed(status, decode(&output))?;
        }
        Ok(())
    };
    tokio::time::timeout(super::STOP_SERVER_BOUND, stop).await?
}

pub(super) fn decode(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xff, 0xfe]) || bytes.contains(&0) {
        let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
        let (pairs, _) = bytes.as_chunks::<2>();
        let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        String::from_utf16_lossy(&units)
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

fn listed(status: ExitStatus, message: String) -> io::Result<Option<String>> {
    // Only an explicit empty inventory may retire installation records. A failed list is
    // never evidence that a distribution was unregistered.
    if message.trim_start().lines().next().is_some_and(|line| {
        line.trim() == "Windows Subsystem for Linux has no installed distributions."
    }) {
        return Ok(None);
    }
    completed(status, message).map(Some)
}

async fn read_list(spawner: &Spawner, arguments: &[&str], purpose: Purpose) -> io::Result<String> {
    purpose.admit(spawner)?;
    let pending = prepare_command(spawner, command(arguments)).await?;
    purpose.admit(spawner)?;
    let child = pending.resume()?;
    let (status, bytes) = capture_input(child, &[]).await?;
    let Some(output) = listed(status, decode(&bytes))? else {
        return Ok(String::new());
    };
    if !output.trim().is_empty() {
        return Ok(output);
    }
    // Some WSL releases occasionally lose redirected list output despite a successful exit.
    purpose.admit(spawner)?;
    let (status, bytes) = capture_command_console(spawner, command(arguments), MAX_OUTPUT, || {
        purpose.admit(spawner)
    })
    .await?;
    if bytes.len() as u64 == MAX_OUTPUT {
        return Err(invalid_data("the WSL console returned too much output"));
    }
    let mut lines = ConsoleLines::default();
    Parser::new().advance(&mut lines, &bytes);
    let Some(output) = listed(status, lines.0)? else {
        return Ok(String::new());
    };
    if arguments == VERBOSE_LIST && output.trim().is_empty() {
        return Err(invalid_data("WSL returned no distribution list"));
    }
    Ok(output)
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

pub(super) async fn discover(
    spawner: &Spawner,
    purpose: Purpose,
) -> io::Result<Option<Vec<Distribution>>> {
    let result = read_inventory(spawner, purpose).await;
    if super::is_host(spawner)
        && !super::is_isolated_host(spawner)
        && !matches!(result, Ok(None))
        && let Err(failure) = crate::windows::service::update_wsl_status(result.is_err())
    {
        tracing::warn!(
            error = &failure as &dyn std::error::Error,
            "could not publish the signed-out WSL status"
        );
    }
    result
}

// A cached inventory cannot establish that a later launch or stop is still permitted.
async fn is_running(spawner: &Spawner, distro: &str, purpose: Purpose) -> io::Result<bool> {
    let list = tokio::time::timeout(
        super::client::LIST_DEADLINE,
        read_list(spawner, RUNNING_LIST, purpose),
    )
    .await??;
    Ok(list.lines().any(|line| line.trim() == distro))
}

async fn read_inventory(
    spawner: &Spawner,
    purpose: Purpose,
) -> io::Result<Option<Vec<Distribution>>> {
    static COLUMNS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r" {2,}").expect("a repeated space is a valid pattern"));

    if !tokio::fs::try_exists(wsl_program()).await? {
        // A missing WSL executable says nothing about previously installed guests.
        return Ok(None);
    }
    let verbose = read_list(spawner, VERBOSE_LIST, purpose).await?;
    if verbose.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let running = read_list(spawner, RUNNING_LIST, purpose).await?;
    let running: HashSet<_> = running.lines().map(str::trim).collect();
    let mut distributions = Vec::new();
    let mut rows = verbose
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let header = rows
        .next()
        .ok_or_else(|| invalid_data("empty WSL distribution list"))?;
    if header.starts_with('*')
        || COLUMNS.split(header).count() != 3
        || header.ends_with(|character: char| character.is_ascii_digit())
    {
        return Err(invalid_data(
            "WSL returned an unexpected distribution header",
        ));
    }
    let mut seen = HashSet::new();
    for line in rows {
        let is_default = line.starts_with('*');
        let mut columns = COLUMNS.split(line.trim_start_matches('*').trim());
        let (Some(name), Some(_state), Some(version)) =
            (columns.next(), columns.next(), columns.next())
        else {
            return Err(invalid_data("WSL returned an incomplete distribution list"));
        };
        let version = version.parse::<u8>().map_err(invalid_data)?;
        if columns.next().is_some() || !matches!(version, 1 | 2) {
            return Err(invalid_data(
                "WSL returned an unexpected distribution version",
            ));
        }
        let lower = name.to_ascii_lowercase();
        if !seen.insert(lower.clone()) {
            return Err(invalid_data("WSL returned a duplicate distribution"));
        }
        if lower.starts_with("docker-desktop") || lower.starts_with("rancher-desktop") {
            continue;
        }
        if !valid_name(name) {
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
    if seen.is_empty() {
        return Err(invalid_data(
            "WSL returned a distribution header without any entries",
        ));
    }
    distributions.sort_by_key(|entry| !entry.is_default);
    Ok(Some(distributions))
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.starts_with('-')
        && !name.contains(['/', '\\', '\n', '\r', '\0'])
}
