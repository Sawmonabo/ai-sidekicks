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
    PathRules, RunningProgramPath, Spawner, daemon_run_folder, read_running_program_path,
};
use sidekicks_provider::spawn_environment::{
    ReservedEnvironmentNames, SessionEnvironment, build_project_command_environment,
};
use sidekicks_terminal::Terminals;
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use tokio::sync::OnceCell;

use crate::integration::injection::{
    SHELL_STARTUP_FOLDER_NAME, ShellStartupFolders, discard_mark_nonce_file, mint_mark_nonce,
    prepare_shell_startup_folders,
};
use crate::start::{ShellStartInput, plan_shell_start};
use crate::table::end::distribution;
use crate::table::{ShellSettings, ShellTableDeps};

pub use crate::table::end::distribution::{shell_process_ids, terminal_process_ids};

/// The distribution prepares its nonce folder once for all its terminals.
static STARTUP: OnceCell<ShellStartupFolders> = OnceCell::const_new();

/// A terminal service operation on the distribution's own file system and PTY.
#[derive(Serialize, Deserialize)]
pub enum Request {
    /// Check that the working directory is still present before opening a terminal.
    Directory(PathBuf),
    /// End processes in this distribution's folder before it moves.
    CloseFolder(PathBuf),
    /// Start the user's login shell with the session's environment overrides.
    Open {
        /// The daemon's id for the shell, used to finish a folder close.
        terminal_id: TerminalId,
        /// The session's Linux working directory.
        folder: PathBuf,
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

#[derive(Serialize, Deserialize)]
struct Started {
    program: String,
    nonce: String,
}

/// Ask the owner of the working directory before admitting a terminal.
pub(crate) async fn is_directory(
    spawner: &Spawner,
    place: &WslPlace,
    folder: &Path,
) -> io::Result<bool> {
    wsl::request(spawner, place, &Request::Directory(folder.to_owned())).await
}

/// Ends descendants inside a canonical distribution folder and returns the shells to close.
pub(crate) async fn close_folder(
    spawner: &Spawner,
    path: sidekicks_platforms::DistributionPath,
) -> io::Result<HashSet<TerminalId>> {
    let distro = DistroName::new(path.distro).ok_or(io::ErrorKind::InvalidInput)?;
    let request = Request::CloseFolder(path.linux_path.into());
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
) -> io::Result<(String, String, WslStream)> {
    let overrides = build_project_command_environment(&SessionEnvironment {
        base: &[],
        every_project_rows: &settings.every_project_rows,
        project_rows: &settings.project_rows,
        reserved_names: &deps.reserved_names,
        rules: PathRules::Posix,
    });
    let request = Request::Open {
        terminal_id,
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
    let started: Started = stream.read_reply().await?;
    Ok((started.program, started.nonce, stream))
}

fn runtime_program() -> io::Result<String> {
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
pub async fn serve_cloud_terminal(spawner: &Spawner, stream: WslStream) -> io::Result<()> {
    let program = runtime_program()?;
    let terminal = sidekicks_provider::cloud::terminal::CloudTerminal {
        terminals: Arc::new(Terminals::new(
            spawner.clone(),
            crate::console::command(program.clone()),
        )),
        shell_start: crate::mode::command(program),
    };
    terminal.serve(stream).await
}

/// Serve one PTY or working directory read inside a distribution. The process and its PTY are
/// closed when the stream ends, including after an abrupt daemon disconnect.
pub async fn serve(
    spawner: &Spawner,
    arguments: serde_json::Value,
    mut stream: WslStream,
) -> io::Result<()> {
    let (terminal_id, folder, overrides, reader_names, screen_reader, version) =
        match serde_json::from_value(arguments)? {
            Request::Directory(folder) => {
                let present = match tokio::fs::metadata(folder).await {
                    Ok(facts) => facts.is_dir(),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => return Err(error),
                };
                return stream.reply(&present).await;
            }
            Request::CloseFolder(folder) => {
                return stream
                    .reply(&distribution::close_folder(&folder).await?)
                    .await;
            }
            Request::Open {
                terminal_id,
                folder,
                overrides,
                reader_names,
                screen_reader,
                version,
            } => (
                terminal_id,
                folder,
                overrides,
                reader_names,
                screen_reader,
                version,
            ),
        };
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
    let marks = mint_mark_nonce(startup).await.map_err(io::Error::other)?;
    let result = async {
        let reader_names = reader_names.iter().map(String::as_str).collect::<Vec<_>>();
        let spawn_nonce = mint_uuid_v7().to_string();
        let input = ShellStartInput {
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
            mark_nonce: &marks,
            shell_mode: crate::mode::command(program.clone()),
            release_version: &version,
        };
        let start = plan_shell_start(input).await.map_err(io::Error::other)?;
        let terminals = Arc::new(Terminals::new(
            spawner.clone(),
            crate::console::command(program),
        ));
        let terminal = terminals
            .spawn(start.request, |_| NoListener, KeepAllOutput)
            .await
            .map_err(io::Error::other)?;
        distribution::register(
            terminal_id.clone(),
            &terminals,
            terminal.handle,
            spawn_nonce.clone(),
        );
        let result = match stream
            .reply(&Started {
                program: start.program_name,
                nonce: marks.nonce.clone(),
            })
            .await
        {
            Ok(()) => sidekicks_terminal::wsl::serve(&terminals, terminal, stream).await,
            Err(error) => {
                terminals
                    .close(terminal.handle)
                    .await
                    .map_err(io::Error::other)?;
                Err(error)
            }
        };
        distribution::retire(&terminal_id, spawn_nonce).await?;
        result
    }
    .await;
    discard_mark_nonce_file(&marks).await?;
    result
}
