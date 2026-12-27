//! Workflow package cache methods and the daemon-owned programs that lock and install packages.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::daemon::config::{
    DaemonPackageCacheClear, DaemonPackageCacheClearRequest, DaemonPackageCacheList,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::{HandlerError, MethodRegistryBuilder, RegistrationError};
use sidekicks_platforms::{ChildTree, ChildTreeOutput, PathRules, Spawner};
use sidekicks_provider::driver::child_records::{DaemonChildRecords, spawn_recorded_child};
use sidekicks_provider::port::bun_program::BunProgram;
use sidekicks_store::data_folder::removal::RemovalRoot;
use sidekicks_workflow::engine::ports::PortError;
use sidekicks_workflow::packages::{CodePackages, PackageTools};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::daemon::configuration::ConfigurationStore;
use crate::daemon::process::method_inputs::MethodInputsStart;

const TOOL_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

struct Tools {
    bun: Arc<dyn BunProgram>,
    configuration: Option<Arc<ConfigurationStore>>,
    records: Arc<dyn DaemonChildRecords>,
    spawner: Spawner,
    base_environment: sidekicks_platforms::LoginEnvironment,
}

/// The one package service shared by workflow writes, the run engine and cache controls.
pub(super) fn code_packages(start: &MethodInputsStart<'_>) -> Arc<CodePackages> {
    let tools = Tools {
        bun: Arc::clone(&start.bun) as _,
        configuration: Some(Arc::clone(&start.configuration)),
        records: Arc::clone(&start.orphan_guard) as _,
        spawner: start.spawner.clone(),
        base_environment: start.base_environment.clone(),
    };
    Arc::new(CodePackages::new(
        start.data_folder.clone(),
        Arc::new(tools),
    ))
}

/// Uses local package locks and tools. The caller sends its current cache limit per install.
pub(super) fn guest_packages(
    services: &sidekicks_provider::driver::command_sandbox::GuestStepServices,
    data_folder: RemovalRoot,
) -> CodePackages {
    let tools = Tools {
        bun: Arc::clone(&services.bun),
        configuration: None,
        records: Arc::clone(&services.records),
        spawner: services.spawner.clone(),
        base_environment: services.environment.clone(),
    };
    CodePackages::new(data_folder, Arc::new(tools))
}

/// Registers the cache read and clear methods. Fails on duplicate registration.
pub(super) fn register(
    builder: &mut MethodRegistryBuilder,
    packages: Arc<CodePackages>,
) -> Result<(), RegistrationError> {
    let reader = Arc::clone(&packages);
    builder.register::<DaemonPackageCacheList, _>(move |_: EmptyPayload, _| {
        let packages = Arc::clone(&reader);
        async move { packages.caches(None).await.map_err(HandlerError::Internal) }.boxed()
    })?;
    builder.register::<DaemonPackageCacheClear, _>(
        move |request: DaemonPackageCacheClearRequest, _| {
            let packages = Arc::clone(&packages);
            async move {
                packages
                    .caches(Some(request.cache))
                    .await
                    .map_err(HandlerError::Internal)
            }
            .boxed()
        },
    )
}

impl PackageTools for Tools {
    fn host(&self) -> Option<&Spawner> {
        self.configuration.as_ref().map(|_| &self.spawner)
    }

    fn bun(&self) -> BoxFuture<'_, Result<PathBuf, PortError>> {
        async move {
            Ok(tokio::time::timeout(Duration::from_mins(1), self.bun.bun_program()).await??)
        }.boxed()
    }

    fn cache_limit(&self) -> Option<SafeInt<1>> {
        self.configuration
            .as_ref()?
            .current()
            .package_cache_limit_bytes
    }

    fn run(
        &self,
        mut command: Command,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ChildTreeOutput, PortError>> {
        async move {
            let environment = self.base_environment.snapshot();
            for name in ["PATH", "SystemRoot", "COMSPEC", "PATHEXT", "LANG"] {
                if let Some(value) = PathRules::NATIVE.environment_value(&environment, name) {
                    command.env(name, value);
                }
            }
            drop(environment);
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if cancel.is_cancelled() {
                return Err("package setup was canceled".into());
            }
            let recorded =
                spawn_recorded_child(&self.spawner, &self.records, command, None, None, |_, _| {
                    Ok(())
                })
                .await?;
            let mut child = ChildTree::from_process(recorded.child);
            let result = tokio::select! {
                () = cancel.cancelled() => Err("package setup was canceled".into()),
                output = child.wait_with_output(None, TOOL_OUTPUT_BYTES) => {
                    output.map_err(PortError::from)
                }
            };
            if result.is_err() {
                child.end_tree().await?;
            }
            recorded.record.retire().await;
            result
        }
        .boxed()
    }
}
