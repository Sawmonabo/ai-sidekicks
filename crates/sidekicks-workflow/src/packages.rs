//! The package tools shared by workflow saves, Code steps and Runtime settings. Each tool
//! serializes changes to its own cache. Programs never run through the installer's port.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_platforms::{ChildTreeOutput, RegularFileChange, ReplacementMode};
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::data_folder::removal::{RemovalRoot, StoredTree};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::engine::ports::{PortError, ScriptRuntime};

mod cache;
mod install;
pub(crate) mod locks;
mod pruning;
mod uv;

/// Stack reserved by the memory gate and supplied to each quick interpreter thread, in bytes.
pub const QUICK_THREAD_BYTES: u64 = 32 * 1024 * 1024;

/// The daemon's installed Bun, recorded installer children and current package cache limit.
pub trait PackageTools: Send + Sync {
    /// Host transport for guest cache and installation maintenance.
    fn host(&self) -> Option<&sidekicks_platforms::Spawner>;

    /// Waits for the daemon's pinned Bun. Fails when the install is unavailable.
    fn bun(&self) -> BoxFuture<'_, Result<PathBuf, PortError>>;

    /// Starts one daemon command, returning its bounded streams. Fails on cancellation, a spawn
    /// failure, a read failure or an output past the bound.
    fn run(
        &self,
        command: Command,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ChildTreeOutput, PortError>>;

    /// The limit for each cache, absent for unlimited.
    fn cache_limit(&self) -> Option<SafeInt<1>>;
}

/// One service per daemon, shared by the version store, the executors and Runtime settings.
pub struct CodePackages {
    /// Root used to select and verify package folders and caches.
    pub(crate) data_folder: RemovalRoot,
    /// Installed runtimes and the machine's cache policy.
    pub(crate) tools: Arc<dyn PackageTools>,
    /// Serializes changes to the installed packages of each workflow.
    pub(crate) folders: KeyedLock<WorkflowDefinitionId>,
    bun: Mutex<()>,
    python: Mutex<()>,
}

impl CodePackages {
    /// A service rooted in the daemon's data folder. Fetches nothing until a save needs a tool.
    pub fn new(data_folder: RemovalRoot, tools: Arc<dyn PackageTools>) -> Self {
        Self {
            data_folder,
            tools,
            folders: KeyedLock::new(),
            bun: Mutex::new(()),
            python: Mutex::new(()),
        }
    }

    fn cache_lock(&self, runtime: ScriptRuntime) -> &Mutex<()> {
        match runtime {
            ScriptRuntime::Bun => &self.bun,
            ScriptRuntime::Python => &self.python,
        }
    }

    fn cache_folder(&self, runtime: ScriptRuntime) -> PathBuf {
        self.data_folder.path().join("cache").join(match runtime {
            ScriptRuntime::Bun => "bun",
            ScriptRuntime::Python => "uv",
        })
    }

    async fn prepare_cache(&self, runtime: ScriptRuntime) -> io::Result<StoredTree> {
        let root = self.data_folder.clone();
        let path = self.cache_folder(runtime);
        run_on_blocking_thread(move || root.ensure_private_folder(&path))
            .await
            .map_err(io::Error::from)
    }

    // The daemon runs only these package-manager commands, in private folders with their own
    // configuration and caches. A program uses the separate step launcher after approval.
    async fn command(
        &self,
        runtime: ScriptRuntime,
        folder: Option<&StoredTree>,
        cache: &StoredTree,
        args: &[&str],
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, PortError> {
        let root = self.data_folder.clone();
        let scratch = run_on_blocking_thread(move || {
            root.ensure_private_folder(&root.path().join("cache").join("build"))
        })
        .await?;
        let mut command = match runtime {
            ScriptRuntime::Bun => {
                let mut command = Command::new(self.tools.bun().await?);
                let args = if let Some(rest) = args.strip_prefix(&["install"]) {
                    command.arg("install");
                    rest
                } else {
                    args
                };
                command
                    .env_clear()
                    .env("BUN_INSTALL_CACHE_DIR", cache.path())
                    .env("npm_config_devdir", cache.path().join("node-gyp"))
                    .args(["--no-env-file", "--config=./bunfig.toml"])
                    .args(args);
                command
            }
            ScriptRuntime::Python => {
                let mut command = Command::new(self.uv().await?);
                command
                    .env_clear()
                    .env("UV_CACHE_DIR", cache.path())
                    .env("UV_PYTHON_INSTALL_REGISTRY", "0")
                    .env("UV_PYTHON_INSTALL_BIN", "0")
                    .env(
                        "UV_PYTHON_INSTALL_DIR",
                        self.data_folder.path().join("python"),
                    )
                    .env(
                        "UV_PYTHON_BIN_DIR",
                        self.data_folder.path().join("python").join("bin"),
                    )
                    .env("UV_PYTHON_PREFERENCE", "only-managed")
                    .arg("--no-config")
                    .args(args);
                command
            }
        };
        command
            .current_dir(folder.map_or(self.data_folder.path(), StoredTree::path))
            .env("TMPDIR", scratch.path())
            .env("TMP", scratch.path())
            .env("TEMP", scratch.path());
        // Resolving either runtime can wait. Check the original directories
        // again before the package manager gets any of their names.
        let checked = folder.cloned();
        let selected = cache.clone();
        run_on_blocking_thread(move || {
            scratch.verify()?;
            selected.verify()?;
            if let Some(work) = &checked {
                work.verify()?;
            }
            Ok(())
        })
        .await?;
        let output = self.tools.run(command, cancel.clone()).await?;
        if !output.status.success() {
            let error = if output.stderr.is_empty() {
                &output.stdout
            } else {
                &output.stderr
            };
            return Err(format!(
                "{} · {}",
                output.status,
                String::from_utf8_lossy(error).trim()
            )
            .into());
        }
        Ok(output.stdout)
    }
}

// Installer inputs and the last completion marker are created exclusively in the
// selected tree. Another occupant, link or displaced ancestor refuses the install.
async fn publish(
    folder: &StoredTree,
    name: impl Into<PathBuf>,
    bytes: impl AsRef<[u8]> + Send + 'static,
) -> io::Result<()> {
    let folder = folder.clone();
    let name = name.into();
    run_on_blocking_thread(move || {
        let published = folder.held()?.write_regular_file_while(
            folder.path(),
            &name,
            ReplacementMode::Create(0o600),
            |file| file.write_all(bytes.as_ref()),
            || {
                folder.verify()?;
                Ok(RegularFileChange::Create)
            },
        )?;
        if !published {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        folder.verify()
    })
    .await
    .map_err(io::Error::from)
}

/// A test service that refuses a command before any program is started.
#[cfg(test)]
pub(crate) fn test_packages(data_folder: PathBuf) -> Arc<CodePackages> {
    std::fs::create_dir_all(&data_folder).expect("the package folder is available");
    Arc::new(CodePackages::new(
        RemovalRoot::open(&data_folder).expect("the test holds the package folder"),
        Arc::new(crate::engine::ports::RefusingPorts),
    ))
}

#[cfg(test)]
impl PackageTools for crate::engine::ports::RefusingPorts {
    fn host(&self) -> Option<&sidekicks_platforms::Spawner> {
        None
    }

    fn bun(&self) -> BoxFuture<'_, Result<PathBuf, PortError>> {
        Box::pin(async { Err("unexpected Bun request".into()) })
    }

    fn run(
        &self,
        _command: Command,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<ChildTreeOutput, PortError>> {
        Box::pin(async { Err("unexpected package tool".into()) })
    }

    fn cache_limit(&self) -> Option<SafeInt<1>> {
        None
    }
}
