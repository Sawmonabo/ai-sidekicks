//! The version folder is disposable. Write the completion marker last so a canceled install or
//! a crash leaves a folder the next run knows to replace.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::ComposedText;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::failures::{
    WorkflowCodeInstallFailedDetails, WorkflowCodeInstallFailedReason,
};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_platforms::{PerSystem, volume_free_bytes};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::file::bounded_read::FileSnapshot;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::data_folder::removal::StoredTree;
use sidekicks_store::data_folder::{workflow_folder, workflow_run_folder};
use tokio_util::sync::CancellationToken;

use super::locks::{LockedPackages, write_manifest};
use super::{CodePackages, publish};
use crate::engine::ports::attached::AttachedCall;
use crate::engine::ports::{PortError, ScriptRuntime};
use crate::kinds::code::Program;
use crate::kinds::{StepFailure, coded_step_error};

const UNPIN: &str = r"
import {plugin} from 'bun';
import imports from './imports.json';
plugin({
  name: 'step-imports',
  setup(build) {
    build.onResolve({filter: /@/}, ({path}) => {
      if (Object.hasOwn(imports, path)) {
        return {path: imports[path]};
      }
    });
  }
});
";

const PYTHON: PerSystem<&str> = PerSystem {
    linux: "bin/python",
    macos: "bin/python",
    windows: "Scripts/python.exe",
};

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PythonLock {
    requires_python: String,
}

/// The paths the approval, installer and sandbox must agree on.
pub(crate) struct Installation {
    folder: PathBuf,
    definition: WorkflowDefinitionId,
    /// The writable scratch folder for this execution alone.
    pub(crate) temporary: tempfile::TempDir,
    /// The command to authorize before installing.
    pub(crate) argv: Vec<OsString>,
}

const COMPLETE: &str = ".complete";

// Only an absent or incomplete installation can be rebuilt. Reject unsafe entries.
fn matches_file(folder: &StoredTree, name: &str, expected: &[u8]) -> io::Result<bool> {
    let file = folder.path().join(name);
    match FileSnapshot::read_isolated(folder.held()?, &file, expected.len()) {
        Ok(contents) => Ok(contents.is_some_and(|read| read.bytes == expected)),
        Err(error) if error.kind() == io::ErrorKind::FileTooLarge => Ok(false),
        Err(error) => Err(error),
    }
}

impl CodePackages {
    /// Computes the interpreter and script paths without starting an install. Fails if the
    /// daemon's Bun is unavailable.
    pub(crate) async fn installation(
        &self,
        definition: WorkflowDefinitionId,
        version: SafeInt<1>,
        step: &WorkflowStepKey,
        program: Program<'_>,
    ) -> Result<Installation, PortError> {
        // A node id is arbitrary text, including separators, parent references and device names.
        let node = blake3::hash(step.node_id.as_str().as_bytes()).to_hex();
        let folder = workflow_folder(self.data_folder.path(), &definition)
            .join("versions")
            .join(version.get().to_string())
            .join("steps")
            .join(node.as_str());
        let run_folder =
            workflow_run_folder(self.data_folder.path(), &definition, &step.workflow_run_id);
        let root = self.data_folder.clone();
        // A run can write its own working folder. Create the step's directory exclusively so
        // a symlink left there by another step cannot add a writable folder to the sandbox.
        let temporary = tokio::task::spawn_blocking(move || {
            let selected = root.select(&run_folder)?;
            if !selected.is_present() {
                return Err(std::io::ErrorKind::NotFound.into());
            }
            let temporary = tempfile::Builder::new()
                .prefix(node.as_str())
                .tempdir_in(selected.path())?;
            selected.verify()?;
            Ok::<_, std::io::Error>(temporary)
        })
        .await??;
        tokio::fs::create_dir(temporary.path().join("tmp")).await?;
        let script = folder.join(program.file_name()).into_os_string();
        let argv = match program.runtime {
            ScriptRuntime::Bun => {
                let mut config = OsString::from("--config=");
                config.push(folder.join("bunfig.toml"));
                vec![
                    self.tools.bun().await?.into_os_string(),
                    config,
                    "--no-env-file".into(),
                    "--no-install".into(),
                    "--preload".into(),
                    folder.join("unpin.js").into_os_string(),
                    script,
                ]
            }
            ScriptRuntime::Python => vec![
                folder.join(".venv").join(PYTHON.native()).into_os_string(),
                "-I".into(),
                "-B".into(),
                script,
            ],
        };
        Ok(Installation {
            folder,
            definition,
            temporary,
            argv,
        })
    }

    /// Installs once under the cache lock. On failure the next run starts clean, and no cache
    /// is evicted to make room.
    pub(crate) async fn install(
        &self,
        installation: &Installation,
        program: Program<'_>,
        packages: &LockedPackages,
        cache_limit: Option<SafeInt<1>>,
        cancel: &CancellationToken,
        caller: Option<&AttachedCall>,
    ) -> Result<(), PortError> {
        let folder_lock = self.folders.acquire(installation.definition);
        let _folder = tokio::select! {
            guard = AttachedCall::prepare(caller, folder_lock) => guard?,
            () = cancel.cancelled() => return Err("package setup was canceled".into()),
        };
        let path = installation.folder.clone();
        let root = self.data_folder.clone();
        let fingerprint = program.fingerprint();
        let file = program.file_name();
        let source = program.script();
        let (original, fingerprint, complete) = run_on_blocking_thread(move || {
            let folder = root.select(&path)?;
            let complete = folder.is_present()
                && matches_file(&folder, COMPLETE, fingerprint.as_bytes())?
                && matches_file(&folder, &file, source.as_bytes())?;
            folder.verify()?;
            Ok((folder, fingerprint, complete))
        })
        .await?;
        if cancel.is_cancelled() {
            return Err("package setup was canceled".into());
        }
        if complete {
            return Ok(());
        }
        let cache_lock = self.cache_lock(program.runtime).lock();
        let _guard = tokio::select! {
            guard = AttachedCall::prepare(caller, cache_lock) => guard?,
            () = cancel.cancelled() => return Err("package setup was canceled".into()),
        };
        // A cache hit leaves admission to the actual process launch.
        if cancel.is_cancelled() {
            return Err("package setup was canceled".into());
        }
        if let Some(caller) = caller {
            caller.admit()?;
        }
        let cache = self.prepare_cache(program.runtime).await?;
        if cancel.is_cancelled() {
            return Err("package setup was canceled".into());
        }
        let folder = run_on_blocking_thread(move || original.recreate())
            .await
            .map_err(io::Error::from)?;
        let install = async {
            program.write(&folder).await?;
            match packages {
                LockedPackages::Bun { lock } => {
                    self.install_bun(&folder, &cache, program, lock, cancel)
                        .await?;
                }
                LockedPackages::Uv { lock } => {
                    self.install_python(&folder, &cache, lock, cancel).await?;
                }
            }
            if cancel.is_cancelled() {
                return Err("package setup was canceled".into());
            }
            publish(&folder, COMPLETE, fingerprint).await?;
            Ok::<_, PortError>(())
        }
        .await;
        if let Err(error) = install {
            run_on_blocking_thread(move || folder.remove())
                .await
                .map_err(|cleanup| {
                    format!("{error}. Removing the partial install failed. {cleanup}")
                })?;
            return Err(error);
        }
        self.apply_cache_limit(program.runtime, cache, cache_limit)
            .await?;
        run_on_blocking_thread(move || folder.verify()).await?;
        Ok(())
    }

    /// The step's install refusal, including free space only after the tool reported no room.
    pub(crate) async fn install_failure(&self, error: PortError) -> StepFailure {
        let detail = describe_error(&*error);
        let lower = detail.to_ascii_lowercase();
        let no_room = error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::StorageFull)
            || [
                "enospc",
                "no space left",
                "not enough space",
                "disk full",
                "disk is full",
            ]
            .iter()
            .any(|message| lower.contains(message));
        let (reason, message) = if no_room {
            let folder = self.data_folder.path().to_owned();
            let reading = tokio::task::spawn_blocking(move || volume_free_bytes(&folder)).await;
            let free = match reading {
                Ok(Ok(bytes)) => format!("{} MB free.", bytes / 1_000_000),
                Ok(Err(error)) => format!("Free space could not be read. {error}"),
                Err(error) => format!("Free space could not be read. {error}"),
            };
            (
                WorkflowCodeInstallFailedReason::DiskSpace,
                format!(
                    "Not enough disk space to install this step's packages. {free} \
                     Free up space or clear the package caches in Settings › Runtime, then retry."
                ),
            )
        } else {
            (
                WorkflowCodeInstallFailedReason::ToolError,
                format!("Package install failed. {detail}"),
            )
        };
        let details = WorkflowCodeInstallFailedDetails {
            reason,
            detail: ComposedText::new(detail).expect("the install error has a message"),
        };
        StepFailure::Failed(Box::new(coded_step_error(
            RefusalCode::WorkflowCodeInstallFailed,
            message,
            json!(details),
            None,
        )))
    }

    async fn install_bun(
        &self,
        folder: &StoredTree,
        cache: &StoredTree,
        program: Program<'_>,
        lock: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PortError> {
        let scan = self.scan_bun(program, folder, cache, cancel).await?;
        if scan.dependencies.is_empty() != lock.is_empty() {
            return Err("The Bun lock does not match the program's imports.".into());
        }
        write_manifest(folder, &scan.dependencies).await?;
        publish(folder, "imports.json", serde_json::to_vec(&scan.imports)?).await?;
        publish(folder, "unpin.js", UNPIN).await?;
        if !lock.is_empty() {
            publish(folder, "bun.lock", lock.to_owned()).await?;
            self.command(
                ScriptRuntime::Bun,
                Some(folder),
                cache,
                &["install", "--frozen-lockfile"],
                cancel,
            )
            .await?;
        }
        Ok(())
    }

    async fn install_python(
        &self,
        folder: &StoredTree,
        cache: &StoredTree,
        lock: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PortError> {
        let python: PythonLock = toml::from_str(lock)?;
        publish(folder, "step.py.lock", lock.to_owned()).await?;
        let runtime = ScriptRuntime::Python;
        self.command(
            runtime,
            Some(folder),
            cache,
            &[
                "export",
                "--script",
                "step.py",
                "--locked",
                "--output-file",
                "requirements.txt",
            ],
            cancel,
        )
        .await?;
        self.command(
            runtime,
            Some(folder),
            cache,
            &["venv", "--python", &python.requires_python, ".venv"],
            cancel,
        )
        .await?;
        self.command(
            runtime,
            Some(folder),
            cache,
            &[
                "pip",
                "sync",
                "--require-hashes",
                "--allow-empty-requirements",
                "requirements.txt",
            ],
            cancel,
        )
        .await?;
        Ok(())
    }
}
