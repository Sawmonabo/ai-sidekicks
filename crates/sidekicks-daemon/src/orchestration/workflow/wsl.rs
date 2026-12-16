//! One set of guest process services per server. The host remains the only workflow database owner.

use std::io;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_platforms::{
    Spawner,
    wsl::{WslStream, guest_environment, guest_folders},
};
use sidekicks_provider::driver::command_sandbox::GuestStepServices;
use sidekicks_shell::orphan::guard::open_orphan_guard;
use sidekicks_store::data_folder::tools_folder;
use sidekicks_workflow::packages::CodePackages;
use sidekicks_workspace::git::process::GitRunner;
use tokio::sync::OnceCell;

use super::{StepLauncher, packages::guest_packages};
use crate::daemon::bun::GuestBun;
pub(crate) use sidekicks_workflow::wsl::Request;

struct Services {
    launcher: StepLauncher,
    packages: CodePackages,
}

impl Services {
    async fn new(spawner: &Spawner) -> io::Result<Self> {
        let data_folder = guest_folders(spawner)?.data.clone();
        let home_folder = data_folder
            .parent()
            .ok_or_else(|| io::Error::other("The WSL data folder has no parent."))?
            .to_owned();
        let records = Arc::new(
            open_orphan_guard(&data_folder)
                .await
                .map_err(io::Error::other)?,
        );
        let bun = Arc::new(GuestBun::new(
            &tools_folder(&data_folder),
            crate::daemon::wsl::isolated(&home_folder),
        )?);
        let services = GuestStepServices {
            environment: guest_environment(spawner)?.clone(),
            home_folder,
            data_folder,
            spawner: spawner.clone(),
            records,
            bun,
        };
        Ok(Self {
            packages: guest_packages(&services),
            launcher: StepLauncher::in_distribution(services)?,
        })
    }
}

/// Dispatches a request on the server that owns the working folder and its child processes.
pub(crate) async fn serve(
    spawner: &Spawner,
    git: &GitRunner,
    arguments: Value,
    stream: WslStream,
) -> io::Result<()> {
    static SERVICES: OnceCell<Services> = OnceCell::const_new();
    let request = serde_json::from_value(arguments)?;
    let services = SERVICES.get_or_try_init(|| Services::new(spawner)).await?;
    match request {
        Request::Launch => services.launcher.serve(git, stream).await,
        other => sidekicks_workflow::wsl::serve(spawner, &services.packages, other, stream).await,
    }
}
