//! A terminal starts from the distribution's login environment. Only project overrides and
//! terminal settings cross to that machine. No Windows executable or pid names a Linux process.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::{DistroName, WslPlace};
use sidekicks_contracts::terminal::TerminalId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::wsl::{self, Operation, WslStream};
use sidekicks_platforms::{
    PathRules, RunningProgramPath, ShellLaunchFailure, Spawner, daemon_run_folder,
    read_running_program_path,
};
use sidekicks_provider::spawn_environment::{
    ReservedEnvironmentNames, SessionEnvironment, build_project_command_environment,
};
use sidekicks_terminal::Terminals;
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use sidekicks_workspace::git::worktree::removal::FolderAction;
use tokio::sync::OnceCell;

use crate::integration::injection::{
    SHELL_STARTUP_FOLDER_NAME, ShellStartupFolders, discard_mark_nonce_file, mint_mark_nonce,
    prepare_shell_startup_folders,
};
use crate::start::{ShellInspection, ShellStartInput, inspect_shell, plan_shell_start};
use crate::table::end::distribution;
use crate::table::{ShellSettings, ShellTableDeps};

pub use crate::table::end::distribution::{shell_process_ids, terminal_process_ids};

/// The distribution prepares its nonce folder once for all its terminals.
static STARTUP: OnceCell<ShellStartupFolders> = OnceCell::const_new();

/// A terminal service operation on the distribution's own file system and PTY.
#[derive(Serialize, Deserialize)]
pub enum Request {
    /// Read this account's shell and check the folder before opening the terminal.
    Inspect(Option<PathBuf>),
    /// Read only the folder of this distribution's still-registered PTY.
    WorkingFolder(TerminalId),
    /// Require an idle folder or close matching processes before a move or removal.
    CloseFolder(PathBuf, FolderAction),
    /// Start the user's login shell with the session's environment overrides.
    Open {
        /// Launch dimensions for this tab.
        rows: u16,
        /// Launch width.
        columns: u16,
        /// The daemon's id for the shell, used to finish a folder close.
        terminal_id: TerminalId,
        /// The session's Linux working directory.
        folder: PathBuf,
        /// The distribution's own login shell, read for this open.
        program: String,
        /// Only the rows the user may set.
        overrides: Vec<(String, String)>,
        /// The shell environment names controlled by the screen reader setting.
        reader_names: Vec<String>,
        /// Whether to enable the screen reader environment.
        screen_reader: bool,
        /// The terminal's advertised version.
        version: String,
    },
}

impl Operation for Request {
    const SERVICE: &'static str = "terminal";
}

/// Reads the shell program and directory on the distribution, preserving its failure cause.
pub(crate) async fn inspect(
    spawner: &Spawner,
    place: &WslPlace,
    folder: Option<PathBuf>,
) -> io::Result<ShellInspection> {
    wsl::request(spawner, place, &Request::Inspect(folder)).await
}

/// Ask a running distribution to check its folder without signaling processes (`RequireIdle`)
/// or end matching descendants and return the shells for the host to close (`Close`).
pub(crate) async fn close_folder(
    spawner: &Spawner,
    path: sidekicks_platforms::DistributionPath,
    action: FolderAction,
) -> io::Result<HashSet<TerminalId>> {
    let distro = DistroName::new(path.distro).ok_or(io::ErrorKind::InvalidInput)?;
    let request = Request::CloseFolder(path.linux_path.into(), action);
    Ok(
        wsl::request_if_running(spawner, &WslPlace { distro }, &request)
            .await?
            .unwrap_or_default(),
    )
}

/// Open one PTY on the broker's channel for this session's distribution.
pub(crate) async fn open(
    deps: &ShellTableDeps,
    settings: &ShellSettings,
    place: &WslPlace,
    folder: &Path,
    terminal_id: TerminalId,
    program: &str,
    size: crate::resize::ShellSize,
) -> io::Result<(String, WslStream)> {
    let overrides = build_project_command_environment(&SessionEnvironment {
        base: &[],
        every_project_rows: &settings.every_project_rows,
        project_rows: &settings.project_rows,
        reserved_names: &deps.reserved_names,
        rules: PathRules::Posix,
    });
    let request = Request::Open {
        rows: size.rows,
        columns: size.columns,
        terminal_id,
        program: program.to_owned(),
        folder: folder.to_owned(),
        overrides,
        version: deps.release_version.clone(),
        screen_reader: settings.is_screen_reader_mode_on,
        reader_names: deps
            .screen_reader_environment_names
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    };
    let mut stream = wsl::open(deps.terminals.spawner(), place, &request).await?;
    let nonce: Result<String, ShellLaunchFailure> = stream.read_reply().await?;
    Ok((nonce.map_err(io::Error::other)?, stream))
}

/// Locates this running terminal service's helper executable, refusing a replacement.
pub(crate) fn runtime_program() -> io::Result<String> {
    let RunningProgramPath::OnDisk(program) = read_running_program_path()? else {
        return Err(io::Error::other(
            "The terminal's runtime has been replaced.",
        ));
    };
    let program = program
        .into_os_string()
        .into_string()
        .map_err(|path| io::Error::other(format!("The runtime path is not text: {path:?}")))?;
    Ok(program)
}

/// Starts the provider's command in this distribution's PTY, without loading a user's shell.
pub async fn serve_cloud_terminal(spawner: &Spawner, mut stream: WslStream) -> io::Result<()> {
    let program = runtime_program()?;
    let terminal = sidekicks_provider::cloud::terminal::CloudTerminal {
        terminals: Arc::new(Terminals::new(
            spawner.clone(),
            crate::console::command(program.clone()),
        )),
        shell_start: crate::mode::command(program),
    };
    let (spawned, registration) = terminal.start_guest(&mut stream).await?;
    let process_id = spawned.process_id;
    serve_started(
        &terminal.terminals,
        spawned,
        stream,
        registration,
        process_id,
    )
    .await
}

/// Serve one PTY or working directory read inside a distribution. The process and its PTY are
/// closed when the stream ends, including after an abrupt daemon disconnect.
pub async fn serve(
    spawner: &Spawner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let (terminal_id, folder, login, overrides, reader_names, screen_reader, version, size) =
        match serde_json::from_value(arguments)? {
            Request::Inspect(folder) => {
                return stream.reply(&inspect_shell(folder.as_deref()).await).await;
            }
            Request::WorkingFolder(id) => {
                let folder = tokio::task::spawn_blocking(move || {
                    crate::table::restart::process_folder(|| {
                        shell_process_ids(std::slice::from_ref(&id)).pop()
                    })
                })
                .await?;
                return stream.reply(&folder).await;
            }
            Request::CloseFolder(folder, action) => {
                return stream
                    .reply(&distribution::close_folder(&folder, action).await?)
                    .await;
            }
            Request::Open {
                rows,
                columns,
                terminal_id,
                folder,
                program,
                overrides,
                reader_names,
                screen_reader,
                version,
            } => (
                terminal_id,
                folder,
                program,
                overrides,
                reader_names,
                screen_reader,
                version,
                crate::resize::ShellSize { rows, columns },
            ),
        };
    let mut marks = None;
    let started = async {
        let mut base = wsl::guest_environment(spawner)?.snapshot().to_vec();
        base.extend(overrides);
        let program = runtime_program()?;
        let startup = STARTUP
            .get_or_try_init(|| async {
                tokio::task::spawn_blocking(|| {
                    let folder = daemon_run_folder()?
                        .folder_path
                        .join(SHELL_STARTUP_FOLDER_NAME);
                    prepare_shell_startup_folders(&folder).map_err(io::Error::other)
                })
                .await?
            })
            .await?;
        let mark_nonce = marks.insert(mint_mark_nonce(startup).await.map_err(io::Error::other)?);
        let reader_names = reader_names.iter().map(String::as_str).collect::<Vec<_>>();
        let spawn_nonce = mint_uuid_v7().to_string();
        let input = ShellStartInput {
            size,
            program: &login,
            folder: &folder,
            environment: SessionEnvironment {
                base: &base,
                every_project_rows: &[],
                project_rows: &[],
                reserved_names: &ReservedEnvironmentNames::of_providers(&[]),
                rules: PathRules::NATIVE,
            },
            is_screen_reader_mode_on: screen_reader,
            screen_reader_environment_names: &reader_names,
            startup_folders: startup,
            spawn_nonce: &spawn_nonce,
            mark_nonce,
            shell_mode: crate::mode::command(program.clone()),
            release_version: &version,
        };
        let start = plan_shell_start(input).await.map_err(io::Error::other)?;
        let terminals = Arc::new(Terminals::new(
            spawner.clone(),
            crate::console::command(program),
        ));
        let terminal = terminals
            .spawn(start, |_| NoListener, KeepAllOutput)
            .await
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>((terminals, terminal, spawn_nonce, mark_nonce.nonce.clone()))
    }
    .await;
    let result = match started {
        Ok((terminals, terminal, spawn_nonce, nonce)) => {
            serve_started(
                &terminals,
                terminal,
                stream,
                Some((terminal_id, spawn_nonce)),
                Ok::<_, ShellLaunchFailure>(nonce),
            )
            .await
        }
        Err(error) => {
            let failure = ShellLaunchFailure::from_error(&error);
            stream.reply(&Err::<String, _>(failure)).await
        }
    };
    if let Some(marks) = marks {
        return finish_request(result, discard_mark_nonce_file(&marks).await);
    }
    result
}

// Register the folder owner before acknowledging startup to the host.
async fn serve_started(
    terminals: &Arc<Terminals>,
    terminal: sidekicks_terminal::SpawnedTerminal<NoListener>,
    mut stream: WslStream,
    registration: Option<(TerminalId, String)>,
    answer: impl Serialize,
) -> io::Result<()> {
    if let Some((id, nonce)) = &registration {
        distribution::register(id.clone(), terminals, terminal.handle, nonce.clone());
    }
    let result = match stream.reply(&answer).await {
        Ok(()) => sidekicks_terminal::wsl::serve(terminals, terminal, stream).await,
        Err(error) => finish_request(
            Err(error),
            terminals
                .close(terminal.handle)
                .await
                .map(|_| ())
                .map_err(io::Error::other),
        ),
    };
    if let Some((id, nonce)) = registration {
        finish_request(result, distribution::retire(&id, nonce).await)
    } else {
        result
    }
}

// Preserve a failed operation when its cleanup also fails, including a disconnected client.
fn finish_request(result: io::Result<()>, cleanup: io::Result<()>) -> io::Result<()> {
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => {
            tracing::warn!(
                error = &cleanup as &(dyn std::error::Error + 'static),
                "a distribution terminal could not finish cleaning up"
            );
            Err(error)
        }
        (result, Ok(())) | (Ok(()), result) => result,
    }
}
