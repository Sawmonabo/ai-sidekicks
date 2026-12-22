//! The same Linux desktop program for a windowless start and a notification click.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use sidekicks_contracts::app_identity::BANNER_ARGUMENT;
use tokio::process::{Child, Command};

use crate::linux::{KERNEL_RELEASE_PATH, is_wsl_kernel};
use crate::posix::child_command::prepare_lasting_child_command;
use crate::spawner::Spawner;
use crate::windowless_app::WindowlessLaunch;

/// Starts the installed desktop with no window, returning its exit. Fails when this installation
/// has no desktop or cannot start it. A WSL distribution has no local notification server.
pub async fn launch_app_windowless(spawner: &Spawner) -> io::Result<WindowlessLaunch> {
    let mut child = start_desktop(spawner, BANNER_ARGUMENT.to_owned()).await?;
    Ok(WindowlessLaunch::Watched {
        exit: Box::pin(async move { child.wait().await }),
    })
}

/// Launches the app on an address or in banner mode, outside the daemon's session.
pub(super) async fn start_desktop(spawner: &Spawner, argument: String) -> io::Result<Child> {
    spawner
        .run(move || {
            let desktop = DesktopProgram::locate()?;
            let mut command = Command::new(desktop.program);
            command
                .args(desktop.app_folder)
                .arg(argument)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            prepare_lasting_child_command(&mut command);
            command.spawn()
        })
        .await?
}

/// The installed program, or Electron and its app folder for a local desktop build.
pub(super) struct DesktopProgram {
    program: PathBuf,
    app_folder: Option<PathBuf>,
    /// The icon file passed to the notification server.
    pub(super) icon: PathBuf,
}

impl DesktopProgram {
    /// Only look beside this service. A daemon-only install cannot start an unrelated desktop.
    pub(super) fn locate() -> io::Result<Self> {
        let unsupported = || {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "no Linux desktop is installed with this service",
            )
        };
        if is_wsl_kernel(&std::fs::read(KERNEL_RELEASE_PATH)?) {
            return Err(unsupported());
        }
        let program = std::env::current_exe()?;
        let bin = program.parent().ok_or_else(unsupported)?;
        if bin.ends_with("resources/service/bin") {
            let root = bin.ancestors().nth(3).ok_or_else(unsupported)?;
            return Ok(Self {
                program: root.join("ai-sidekicks"),
                app_folder: None,
                icon: root.join("resources/icon.png"),
            });
        }
        if bin.ends_with("target/debug") && cfg!(debug_assertions) {
            let root = bin.ancestors().nth(2).ok_or_else(unsupported)?;
            let app = root.join("apps/desktop");
            if app.join("out/main/index.js").is_file() {
                return Ok(Self {
                    program: app.join("node_modules/electron/dist/electron"),
                    icon: app.join("resources/icon.png"),
                    app_folder: Some(app),
                });
            }
        }
        Err(unsupported())
    }
}
