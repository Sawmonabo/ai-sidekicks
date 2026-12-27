//! A full step can reach the package tools only with approval. Its program runs through the
//! same sandbox, recording, time limit and redaction as a command step.

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::definition::item::{WorkflowItem, WorkflowStepError};
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_platforms::wsl::WslStream;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_workspace::wsl::distribution_place;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

use super::{Code, Program, StepContext, StepFailure, failed, output};
use crate::definitions::versions::history::WorkflowVersions;
use crate::engine::ports::attached::AttachedCall;
use crate::engine::ports::{PortError, ScriptRuntime};
use crate::packages::{CodePackages, locks::LockedPackages};
use crate::wsl::{self, Request};

impl Code {
    /// Runs the exact version the run pinned, with its own locked packages. Fails on a decline,
    /// install, process or item error.
    pub(super) async fn run_full(
        &self,
        context: &StepContext,
        program: Program<'_>,
        items: Vec<WorkflowItem>,
        timeout: Option<u64>,
    ) -> Result<Vec<WorkflowItem>, StepFailure> {
        let version_id = context.workflow_version_id;
        let (definition, version, locks) = self
            .pool
            .read(ReadLength::Short, move |connection| {
                WorkflowVersions::new(connection)
                    .installation(version_id)
                    .map_err(PortError::from)
            })
            .await
            .map_err(failed)?;
        let packages = match locks.for_step(context.step.node_id.as_str(), program) {
            Ok(packages) => packages,
            Err(message) => {
                return Err(self
                    .packages
                    .install_failure(message.to_owned().into())
                    .await);
            }
        };
        if let Some(caller) = &context.tool_call {
            caller.check().map_err(failed)?;
        }
        // A project run can need its first private folder for this step. Finish
        // creating it before the cancellable approval and installation exchange.
        if let Err(error) = wsl::ensure_run_folder(
            &self.packages.data_folder,
            definition,
            context.step.workflow_run_id,
            context.place.as_ref(),
            &*context.processes,
            &context.cancel,
        )
        .await
        {
            return Err(self.packages.install_failure(error).await);
        }
        if let Some(caller) = &context.tool_call {
            caller.check().map_err(failed)?;
        }
        let cache_limit = self.packages.tools.cache_limit();
        let (command, temporary) = if let Some(mut stream) =
            wsl::open(context, Request::Install).await.map_err(failed)?
        {
            let prepare = async {
                if let Some(caller) = &context.tool_call {
                    caller.check().map_err(failed)?;
                }
                stream
                    .reply(&(
                        definition,
                        version,
                        &context.step,
                        program.source,
                        program.extension,
                        packages,
                        cache_limit,
                    ))
                    .await
                    .map_err(failed)?;
                let (argv, folder) = receive::<(Vec<String>, PathBuf)>(&mut stream).await?;
                let command = context
                    .approve_program(argv.into_iter().map(OsString::from).collect(), folder)
                    .await?;
                let _hold = AttachedCall::prepare(
                    context.tool_call.as_deref(),
                    self.packages.folders.acquire(definition),
                )
                .await
                .map_err(failed)?;
                // An interrupted install can leave a partial folder. Record its exact location
                // under the same lock as pruning, before the guest can start writing.
                let place = distribution_place(context.place.as_ref())
                    .expect("opening a guest stream requires a distribution");
                CodePackages::record_installation(&self.writer, version_id, place)
                    .await
                    .map_err(failed)?;
                // Releasing the guest installer starts the approved Code action.
                if let Some(caller) = &context.tool_call {
                    caller.admit().map_err(failed)?;
                }
                stream.reply(&()).await.map_err(failed)?;
                receive::<()>(&mut stream).await?;
                Ok::<_, StepFailure>(command)
            };
            let command = tokio::select! {
                ()=context.cancel.cancelled()=>return Err(failed("Package setup was canceled.")),
                result=prepare=>result?,
            };
            (command, Scratch::Distribution(stream))
        } else {
            let mut installation = match self
                .packages
                .installation(definition, version, &context.step, program)
                .await
            {
                Ok(installation) => installation,
                Err(error) => return Err(self.packages.install_failure(error).await),
            };
            let command = context
                .approve_program(
                    std::mem::take(&mut installation.argv),
                    installation.temporary.path().join("tmp"),
                )
                .await?;
            if let Err(error) = self
                .packages
                .install(
                    &installation,
                    program,
                    packages,
                    cache_limit,
                    &context.cancel,
                    context.tool_call.as_deref(),
                )
                .await
            {
                return Err(self.packages.install_failure(error).await);
            }
            (command, Scratch::Local(installation.temporary))
        };
        drop(locks);
        let mut environment = context
            .secrets
            .iter()
            .filter(|secret| secret.parameter == "credential")
            .map(|secret| ("SIDEKICKS_CREDENTIAL".to_owned(), secret.value.clone()))
            .collect::<Vec<_>>();
        if program.runtime == ScriptRuntime::Python {
            environment.push(("PYTHONDONTWRITEBYTECODE".to_owned(), "1".into()));
        }
        let input = tokio::task::spawn_blocking(move || serde_json::to_vec(&items))
            .await
            .map_err(failed)?
            .map_err(failed)?;
        let process = context
            .launch_process(command, Some(input), environment, timeout)
            .await;
        let cleanup = temporary.close().await;
        if let Err(error) = cleanup {
            if process.is_ok() {
                return Err(failed(format!("Could not remove temporary files. {error}")));
            }
            context.write_log(&format!("Could not remove temporary files. {error}"));
        }
        let stdout = process?.stdout;
        output::decode(context, stdout, None).await
    }
}

enum Scratch {
    Local(tempfile::TempDir),
    Distribution(WslStream),
}

impl Scratch {
    async fn close(self) -> io::Result<()> {
        match self {
            Self::Local(folder) => tokio::task::spawn_blocking(move || folder.close()).await?,
            Self::Distribution(mut stream) => {
                stream.reply(&()).await?;
                stream
                    .read_reply::<Result<(), String>>()
                    .await?
                    .map_err(io::Error::other)
            }
        }
    }
}

async fn receive<T: serde::de::DeserializeOwned>(stream: &mut WslStream) -> Result<T, StepFailure> {
    stream
        .read_reply::<Result<T, Box<WorkflowStepError>>>()
        .await
        .map_err(failed)?
        .map_err(StepFailure::Failed)
}

async fn send_failure(
    service: &CodePackages,
    stream: &mut WslStream,
    error: PortError,
) -> io::Result<()> {
    let StepFailure::Failed(error) = service.install_failure(error).await else {
        unreachable!("an install failure carries an error")
    };
    stream.reply(&Err::<(), _>(error)).await
}

type Install = (
    WorkflowDefinitionId,
    SafeInt<1>,
    WorkflowStepKey,
    String,
    String,
    LockedPackages,
    Option<SafeInt<1>>,
);

/// Prepares the guest paths before approval, installs after approval and keeps scratch alive
/// until the host has reaped the command or the request disappears.
pub(crate) async fn serve(service: &CodePackages, mut stream: WslStream) -> io::Result<()> {
    let (definition, version, step, source, extension, packages, limit): Install =
        stream.read_reply().await?;
    let (_, runtime, extension) = super::LANGUAGES
        .into_iter()
        .find(|entry| entry.2 == extension)
        .ok_or_else(|| io::Error::other("Unknown script language."))?;
    let program = Program {
        source: &source,
        extension,
        runtime,
    };
    let installation = match service
        .installation(definition, version, &step, program)
        .await
    {
        Ok(installation) => installation,
        Err(error) => return send_failure(service, &mut stream, error).await,
    };
    let argv = wsl::text_arguments(&installation.argv)?;
    let folder = installation.temporary.path().join("tmp");
    stream.reply(&Ok::<_, ()>((argv, folder))).await?;
    stream.read_reply::<()>().await?;
    let cancel = CancellationToken::new();
    let _stop = cancel.clone().drop_guard();
    let result = {
        let install = service.install(&installation, program, &packages, limit, &cancel, None);
        tokio::pin!(install);
        tokio::select! {
            result=&mut install=>result,
            _=stream.read_u8()=>{
                cancel.cancel();
                install.await
            }
        }
    };
    if let Err(error) = result {
        return send_failure(service, &mut stream, error).await;
    }
    stream.reply(&Ok::<(), ()>(())).await?;
    let settled = stream.read_reply::<()>().await;
    let cleanup = Scratch::Local(installation.temporary).close().await;
    settled?;
    stream
        .reply(&cleanup.map_err(|error| error.to_string()))
        .await
}
