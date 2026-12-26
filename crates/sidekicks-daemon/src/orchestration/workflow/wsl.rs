//! One set of guest process services per server. The host remains the only workflow database owner.

use std::io;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_platforms::{
    Spawner,
    wsl::{WslStream, guest_environment, guest_folders},
};
use sidekicks_provider::driver::command_sandbox::GuestStepServices;
pub(crate) use sidekicks_provider::driver::command_sandbox::stdio::LaunchStdio;
use sidekicks_shell::orphan::guard::open_orphan_guard;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_workflow::packages::CodePackages;
use sidekicks_workspace::git::process::GitRunner;
use tokio::sync::OnceCell;

use super::{StepLauncher, packages::guest_packages};
use crate::daemon::bun::GuestBun;
pub(crate) use sidekicks_workflow::wsl::Request;

static SERVICES: OnceCell<Services> = OnceCell::const_new();

struct Services {
    launcher: StepLauncher,
    packages: CodePackages,
}

impl Services {
    async fn new(spawner: &Spawner) -> io::Result<Self> {
        let folders = guest_folders(spawner)?.clone();
        let root = tokio::task::spawn_blocking(move || {
            folders.verify()?;
            let root = RemovalRoot::open(&folders.data)?;
            folders.verify()?;
            Ok::<_, io::Error>(root)
        })
        .await??;
        let data_folder = root.path().to_owned();
        let home_folder = data_folder
            .parent()
            .ok_or_else(|| io::Error::other("The WSL data folder has no parent."))?
            .to_owned();
        let records = Arc::new(
            open_orphan_guard(&data_folder)
                .await
                .map_err(io::Error::other)?,
        );
        let bun = GuestBun::shared(spawner).await?;
        let services = GuestStepServices {
            environment: guest_environment(spawner)?.clone(),
            home_folder,
            data_folder,
            spawner: spawner.clone(),
            records,
            bun,
        };
        Ok(Self {
            packages: guest_packages(&services, root),
            launcher: StepLauncher::in_distribution(services)?,
        })
    }
}

/// Launches a protected server or terminal on the same spawner as the distribution's steps.
pub(crate) async fn serve_stdio(
    spawner: &Spawner,
    request: LaunchStdio,
    stream: WslStream,
) -> io::Result<()> {
    let services = SERVICES.get_or_try_init(|| Services::new(spawner)).await?;
    services.launcher.serve_stdio(&request.0, stream).await
}

/// Dispatches a request on the server that owns the working folder and its child processes.
pub(crate) async fn serve(
    spawner: &Spawner,
    git: &GitRunner,
    arguments: Value,
    stream: WslStream,
) -> io::Result<()> {
    let request = serde_json::from_value(arguments)?;
    let services = SERVICES.get_or_try_init(|| Services::new(spawner)).await?;
    if matches!(request, Request::Launch) {
        services.launcher.serve(git, stream).await
    } else {
        sidekicks_workflow::wsl::serve(spawner, &services.packages, request, stream).await
    }
}
