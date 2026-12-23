//! A protected terminal starts the PTY, its control helpers and all shell descendants inside
//! the provider's sandbox. Only the terminal protocol crosses the sandbox boundary.

use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_platforms::wsl::{read_frame, write_frame};
use sidekicks_platforms::{ChildEnd, PathRules, Spawner};
use sidekicks_provider::driver::child_records::SPAWN_NONCE_ENVIRONMENT_NAME;
use sidekicks_provider::driver::command_sandbox::stdio::SandboxPipes;
use sidekicks_provider::driver::command_sandbox::{
    TEMPORARY_FOLDER_VARIABLES, sandbox_environment,
};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::run::posture::SharedShellAccess;
use sidekicks_provider::spawn_environment::{
    ReservedEnvironmentNames, SessionEnvironment, remove_environment_names,
};
use sidekicks_terminal::raw::{KeepAllOutput, NoListener};
use sidekicks_terminal::wsl::PtyStream;
use sidekicks_terminal::{ShellConsole, Terminals};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::runtime::{Builder, Handle};

use crate::integration::injection::{
    MARK_NONCE_BYTES, SHELL_STARTUP_FOLDER_NAME, mint_mark_nonce, prepare_shell_startup_folders,
};
use crate::start::{ShellStartInput, plan_shell_start};
use crate::table::{ShellSettings, ShellTableDeps};

/// One run on one provider binding. No other shell may receive this run's sandboxed input.
pub type SandboxOwner = (RunId, RuntimeBindingId);

/// The authority and driver that must both be present to start a protected terminal.
pub(super) struct Sandbox {
    /// The identity kept on the terminal after startup.
    pub(super) owner: SandboxOwner,
    /// Revocation ends the protected tree even while its output is paused.
    pub(super) access: SharedShellAccess,
    /// The driver providing this run's sandbox.
    pub(super) driver: Arc<dyn ProviderDriver>,
}

#[derive(Serialize, Deserialize)]
struct Startup {
    program: String,
    reader_names: Vec<String>,
    screen_reader: bool,
    version: String,
}

impl Sandbox {
    /// Starts a protected helper and waits for its PTY. Keep launcher diagnostics and any
    /// malformed input out of the terminal and service logs.
    pub(super) async fn open(
        &self,
        deps: &ShellTableDeps,
        settings: &ShellSettings,
        place: Option<Place>,
        folder: &Path,
        program: &str,
    ) -> io::Result<(String, PtyStream)> {
        let start = async {
            let SandboxPipes {
                process_id,
                mut input,
                mut output,
                mut error,
                ends,
                exit,
            } = self
                .driver
                .sandbox_terminal(folder.to_owned(), place, deps.orphan_guard.clone())
                .await?;
            deps.runtime.spawn(async move {
                if let Err(error) = tokio::io::copy(&mut error, &mut tokio::io::sink()).await {
                    tracing::warn!(kind = ?error.kind(), "could not drain sandbox diagnostics");
                }
            });
            let finish = Box::pin(async move {
                ends.ask(ChildEnd::Kill);
                if let Err(error) = exit.await {
                    tracing::warn!(kind = ?error.kind(), "could not finish a terminal sandbox");
                }
            });
            // Do not send even the login program until the helper has taken over both pipes.
            read_frame::<()>(&mut output).await?;
            self.access
                .admit(|| ())
                .ok_or(io::ErrorKind::PermissionDenied)?;
            let startup = Startup {
                program: program.to_owned(),
                reader_names: deps
                    .screen_reader_environment_names
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect(),
                screen_reader: settings.is_screen_reader_mode_on,
                version: deps.release_version.clone(),
            };
            write_frame(&mut input, &startup).await?;
            input.flush().await?;
            let mut nonce = vec![0; MARK_NONCE_BYTES * 2];
            output.read_exact(&mut nonce).await?;
            if !nonce.iter().all(u8::is_ascii_hexdigit) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let nonce = String::from_utf8(nonce).map_err(io::Error::other)?;
            let access = self.access.clone();
            let revoked = Box::pin(async move { access.revoked().await });
            Ok::<_, io::Error>((
                nonce,
                PtyStream::protected(output, input, revoked, finish, process_id),
            ))
        };
        tokio::select! {
            biased;
            () = self.access.revoked() => Err(io::ErrorKind::PermissionDenied.into()),
            result = tokio::time::timeout(Duration::from_secs(30), start) => {
                result?.map_err(|error| error.kind().into())
            }
        }
    }
}

/// Runs only the PTY protocol on the provider's private pipes. An incomplete handshake or a
/// failed shell start closes the pipes without accepting any terminal input.
pub fn run_sandbox_terminal() -> ExitCode {
    let result = sidekicks_platforms::set_binary_standard_streams().and_then(|()| {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let result = runtime.block_on(serve());
        // A canceled standard input read can outlive the PTY.
        runtime.shutdown_background();
        result
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            sidekicks_std::standard_error::write_error_line(&format!(
                "The protected terminal closed ({:?}).",
                error.kind()
            ));
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> io::Result<()> {
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    write_frame(&mut output, &()).await?;
    output.flush().await?;
    let startup: Startup = read_frame(&mut input).await?;
    let runtime = crate::wsl::runtime_program()?;
    let folder = std::env::current_dir()?;
    let spawn_nonce = std::env::var(SPAWN_NONCE_ENVIRONMENT_NAME).map_err(io::Error::other)?;
    let scratch = std::env::var_os(TEMPORARY_FOLDER_VARIABLES[0]).ok_or(io::ErrorKind::NotFound)?;
    let (home, folders) = tokio::task::spawn_blocking(move || {
        let home = tempfile::tempdir_in(scratch)?;
        let folders = prepare_shell_startup_folders(&home.path().join(SHELL_STARTUP_FOLDER_NAME))
            .map_err(io::Error::other)?;
        Ok::<_, io::Error>((home, folders))
    })
    .await??;
    let marks = mint_mark_nonce(&folders).await.map_err(io::Error::other)?;
    let environment = shell_environment(home.path())?;
    let reader_names = startup
        .reader_names
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    let mut start = plan_shell_start(ShellStartInput {
        program: &startup.program,
        folder: &folder,
        environment: SessionEnvironment {
            base: &environment,
            every_project_rows: &[],
            project_rows: &[],
            reserved_names: &ReservedEnvironmentNames::of_providers(&[]),
            rules: PathRules::NATIVE,
        },
        is_screen_reader_mode_on: startup.screen_reader,
        screen_reader_environment_names: &reader_names,
        startup_folders: &folders,
        spawn_nonce: &spawn_nonce,
        mark_nonce: &marks,
        shell_mode: crate::mode::sandbox_command(runtime.clone()),
        release_version: &startup.version,
    })
    .await
    .map_err(io::Error::other)?;
    sidekicks_platforms::suppress_shell_profile(&start.shell.program, &mut start.shell.arguments);
    let terminals = Terminals::new(
        Spawner::new(Handle::current())?,
        crate::console::command(runtime),
    );
    let terminal = terminals
        .spawn(start, |_| NoListener, KeepAllOutput)
        .await
        .map_err(io::Error::other)?;
    let handle = terminal.handle;
    let ready = async {
        terminals
            .mark_agent(handle, &ShellConsole::default())
            .await?;
        output.write_all(marks.nonce.as_bytes()).await?;
        output.flush().await
    }
    .await;
    if let Err(error) = ready {
        terminals.close(handle).await.map_err(io::Error::other)?;
        return Err(error);
    }
    sidekicks_terminal::wsl::serve_pipes(&terminals, terminal, input, output).await
}

fn shell_environment(home: &Path) -> io::Result<Vec<(String, String)>> {
    const HOME_NAMES: [&str; 4] = ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"];
    let home = home.to_str().ok_or(io::ErrorKind::InvalidData)?;
    let inherited: Vec<_> = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    let mut environment = sandbox_environment(&inherited);
    remove_environment_names(&mut environment, &HOME_NAMES, PathRules::NATIVE);
    environment.extend(HOME_NAMES.map(|name| (name.to_owned(), home.to_owned())));
    environment.extend(inherited.into_iter().filter(|(name, _)| {
        matches!(
            name.to_ascii_uppercase().as_str(),
            "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY" | "NO_PROXY"
        )
    }));
    Ok(environment)
}
