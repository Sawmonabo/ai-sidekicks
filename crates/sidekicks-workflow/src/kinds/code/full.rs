//! A full step can reach the package tools only with approval. Its program runs through the
//! same sandbox, recording, time limit and redaction as a command step.

use sidekicks_contracts::workflow::definition::item::WorkflowItem;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{Code, Program, StepContext, StepFailure, checked_output, failed};
use crate::definitions::versions::history::WorkflowVersions;
use crate::engine::ports::{PortError, ScriptRuntime};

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
            .install(&installation, program, packages, &context.cancel)
            .await
        {
            return Err(self.packages.install_failure(error).await);
        }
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
        let cleanup = tokio::task::spawn_blocking(move || installation.temporary.close())
            .await
            .map_err(failed)?;
        if let Err(error) = cleanup {
            if process.is_ok() {
                return Err(failed(format!("Could not remove temporary files. {error}")));
            }
            context.write_log(&format!("Could not remove temporary files. {error}"));
        }
        let stdout = process?.stdout;
        tokio::task::spawn_blocking(move || checked_output(serde_json::from_slice(&stdout)))
            .await
            .map_err(failed)?
    }
}
