//! The Linux server serves only the Windows daemon that started it. It owns local processes
//! and filesystem handles, while the host owns sessions, approvals and durable state.

use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::Value;
use sidekicks_platforms::wsl::{self, Operation as _, WslStream};
use sidekicks_platforms::{
    DaemonInstance, LoginEnvironment, LoginEnvironmentSender, Spawner, contain_daemon_descendants,
    isolated_service_environment,
};
use sidekicks_provider::driver::contract::rules::{GuestFileServices, RuleFileRequest};
use sidekicks_session::search::files::service::{SearchFolder, search_in_distribution};
use sidekicks_std::standard_error::write_error_line;
use sidekicks_workspace::git::process::{GitLimits, GitRunner};
use sidekicks_workspace::git::turn_snapshot::folder_work::OwnerFolderWork;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::login_shell_environment::{
    capture_provider_base_environment, refresh_provider_base_environment,
};
use super::process_tree_usage::{ProcessTreeUsageReader, ReadGuestUsage};
use super::terminal_bridge::{GuestBridge, GuestRequest};
use crate::provider_table::table_descriptor_lookup;

pub(crate) mod offline;
pub(crate) mod store;

pub(crate) use sidekicks_platforms::wsl::is_isolated_home as isolated;

/// Runs the private stdio channel. Blocking standard-input reads cannot hold up idle exit.
pub(crate) fn run() -> ExitCode {
    let mut serving = false;
    match start(&mut serving) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Before the handshake stdout carries launch diagnostics. After it, stdout is HTTP/2.
            if serving {
                write_error_line(&format!("the WSL server stopped: {error}"));
            } else if let Err(write) = writeln!(io::stdout().lock(), "{error}") {
                write_error_line(&format!(
                    "the WSL startup failure could not be sent: {write}"
                ));
            }
            ExitCode::FAILURE
        }
    }
}

fn start(serving: &mut bool) -> io::Result<()> {
    let folders = wsl::runtime_folders()?;
    let home = folders.login.clone();
    let instance = if isolated(&home) {
        DaemonInstance::isolated(&home)?
    } else {
        DaemonInstance::Account
    };
    let orphans = contain_daemon_descendants(&instance)?;
    super::start::make_program_links(
        &std::env::current_exe()?,
        &sidekicks_store::data_folder::program_link_folder(&folders.data),
    )
    .map_err(io::Error::other)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let spawner = Spawner::new(Handle::current())?;
        orphans.reap(spawner.clone())?;
        super::sandbox_programs::supply(&spawner, &folders.data).await;
        let environment: Arc<[(String, String)]> = if let Some(home) = instance.isolated_home() {
            isolated_service_environment(home).into()
        } else {
            capture_provider_base_environment(&spawner, &home, &CancellationToken::new())
                .await?
                .into()
        };
        let sender = LoginEnvironmentSender::new(environment);
        let environment = LoginEnvironment::new(&sender);
        let git = GitRunner::new(spawner.clone(), environment.clone(), GitLimits::DAEMON);
        wsl::prepare_guest(&spawner, folders, environment)?;
        let folder_work = OwnerFolderWork::default();
        let guest = Arc::new(Guest {
            folder_work: folder_work.clone(),
            spawner,
            git,
            usage: ProcessTreeUsageReader::new(),
            login: instance.isolated_home().is_none().then_some((sender, home)),
            bridge: GuestBridge::new(instance),
        });
        *serving = true;
        let spawner = guest.spawner.clone();
        let result = wsl::serve(
            super::release_version::this_build_release_version(),
            &spawner,
            move |service, arguments, stream| {
                let guest = Arc::clone(&guest);
                async move { guest.dispatch(&service, arguments, stream).await }
            },
        )
        .await;
        folder_work.cut();
        folder_work.wait_for_index_lock_spans().await;
        result
    });
    runtime.shutdown_background();
    result
}

struct Guest {
    folder_work: OwnerFolderWork,
    spawner: Spawner,
    git: GitRunner,
    usage: ProcessTreeUsageReader,
    login: Option<(LoginEnvironmentSender, std::path::PathBuf)>,
    bridge: GuestBridge,
}

impl Guest {
    async fn dispatch(
        &self,
        service: &str,
        arguments: Value,
        mut stream: WslStream,
    ) -> io::Result<()> {
        match service {
            RuleFileRequest::SERVICE => {
                let request: RuleFileRequest = serde_json::from_value(arguments)?;
                let (provider, input) = request.into_checked(&self.spawner).await?;
                let driver = crate::provider_table::PROVIDER_REGISTRATIONS
                    .iter()
                    .find(|driver| driver.descriptor.id == provider.as_str())
                    .ok_or_else(|| io::Error::other("unknown rule provider"))?;
                let repositories = super::process::providers::ResolvedRepositories(
                    sidekicks_workspace::repo::root_resolver::RepoRootResolver::new(
                        self.git.clone(),
                    ),
                );
                let services = GuestFileServices {
                    repositories: Arc::new(repositories),
                    spawner: self.spawner.clone(),
                    bun: super::bun::GuestBun::shared(&self.spawner).await?,
                };
                let result = (driver.rule_files)(services, input).await?;
                stream.reply(&result).await
            }
            sidekicks_agent::wsl::Request::<()>::SERVICE => {
                sidekicks_agent::wsl::serve(
                    &self.spawner,
                    arguments,
                    stream,
                    crate::provider_table::PROVIDERS,
                )
                .await
            }
            wsl::loopback::Request::SERVICE => wsl::loopback::serve(arguments, stream).await,
            sidekicks_browser::tools::uploads::Request::SERVICE => {
                sidekicks_browser::tools::uploads::serve(arguments, stream).await
            }
            sidekicks_browser::dev_servers::ReadListeners::SERVICE => {
                sidekicks_browser::dev_servers::serve(
                    &self.spawner,
                    arguments,
                    stream,
                    sidekicks_shell::wsl::shell_process_ids,
                )
                .await
            }
            GuestRequest::SERVICE => self.bridge.serve(arguments, stream).await,
            sidekicks_provider::wsl::Request::SERVICE => {
                let refresh = async {
                    if let Some((sender, home)) = &self.login {
                        refresh_provider_base_environment(
                            &self.spawner,
                            home,
                            &CancellationToken::new(),
                            sender,
                        )
                        .await?;
                    }
                    Ok(())
                };
                sidekicks_provider::wsl::serve(
                    &self.spawner,
                    arguments,
                    stream,
                    table_descriptor_lookup(),
                    refresh,
                )
                .await
            }
            sidekicks_provider::cloud::terminal::OpenCloudTerminal::SERVICE => {
                sidekicks_shell::wsl::serve_cloud_terminal(&self.spawner, stream).await
            }
            sidekicks_shell::wsl::Request::SERVICE => {
                sidekicks_shell::wsl::serve(&self.spawner, arguments, stream).await
            }
            sidekicks_workspace::git::process::hosting::Request::SERVICE => {
                sidekicks_workspace::git::process::hosting::serve(&self.git, arguments, stream)
                    .await
            }
            sidekicks_session::checkpoints::distribution::Request::SERVICE => {
                sidekicks_session::checkpoints::distribution::serve(&self.git, arguments, stream)
                    .await
            }
            sidekicks_workspace::wsl::Request::SERVICE => {
                Box::pin(sidekicks_workspace::wsl::serve(
                    &self.git,
                    &self.folder_work,
                    |file| sidekicks_artifact::picture_size::inspect_picture(file),
                    arguments,
                    stream,
                ))
                .await
            }
            sidekicks_workspace::file_watch::wsl::Request::SERVICE => {
                sidekicks_workspace::file_watch::wsl::serve(&self.spawner, arguments, stream).await
            }
            super::backup::distribution::Request::SERVICE => {
                super::backup::distribution::serve(&self.spawner, arguments, stream).await
            }
            SearchFolder::SERVICE => search_in_distribution(&self.git, arguments, stream).await,
            sidekicks_session::convert::distribution::Request::SERVICE => {
                sidekicks_session::convert::distribution::serve(&self.git, arguments, stream).await
            }
            crate::orchestration::workflow::wsl::LaunchStdio::SERVICE => {
                crate::orchestration::workflow::wsl::serve_stdio(
                    &self.spawner,
                    serde_json::from_value(arguments)?,
                    stream,
                )
                .await
            }
            crate::orchestration::workflow::wsl::Request::SERVICE => {
                crate::orchestration::workflow::wsl::serve(
                    &self.spawner,
                    &self.git,
                    arguments,
                    stream,
                )
                .await
            }
            ReadGuestUsage::SERVICE => {
                let ReadGuestUsage = serde_json::from_value(arguments)?;
                let usage = self
                    .usage
                    .read(std::process::id())
                    .await
                    .map_err(io::Error::other)?;
                stream.reply(&usage).await
            }
            _ => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unknown WSL service",
            )),
        }
    }
}
