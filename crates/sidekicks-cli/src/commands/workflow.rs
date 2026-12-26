//! Workflow commands use one local service connection. A failed page or a
//! refused mutation must leave the output stream empty.

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde::Serialize;
use sidekicks_client::error::ClientError;
use sidekicks_client::transport::json_rpc::JsonRpcClient;
use sidekicks_contracts::method::Method;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::wire::id::IdError;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::workflow::definition::document::WorkflowDefinitionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_platforms::wsl::GuestCli;
use tokio_util::sync::CancellationToken;

use super::one_line;
use crate::command_context::CommandContext;
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

mod definition;
mod run;

/// Operations on the workflow library and its runs.
#[derive(Debug, Args)]
pub(crate) struct WorkflowArgs {
    /// Write the result as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: WorkflowCommand,
}

#[derive(Debug, Subcommand)]
enum WorkflowCommand {
    /// List all saved workflows.
    List,
    /// Show the latest saved version.
    Show {
        #[arg(value_parser = WorkflowDefinitionId::new)]
        definition_id: WorkflowDefinitionId,
    },
    /// Export the latest version to a file, replacing it if it exists.
    Export {
        #[arg(value_parser = WorkflowDefinitionId::new)]
        definition_id: WorkflowDefinitionId,
        file: PathBuf,
        /// Leave out the canvas layout.
        #[arg(long)]
        without_layout: bool,
    },
    /// Import a workflow file into the library.
    Import { file: PathBuf },
    /// Start a run on the latest saved version.
    Start {
        #[arg(value_parser = WorkflowDefinitionId::new)]
        definition_id: WorkflowDefinitionId,
        /// Override the trigger's repository with a project ID or 'none'.
        #[arg(long, value_name = "PROJECT_ID|none", value_parser = repository)]
        repository: Option<Repository>,
        /// Provide the trigger inputs as a JSON object, keyed by input name.
        #[arg(long, value_name = "JSON", value_parser = parse_input)]
        input: Option<JsonRecord>,
    },
    /// Show a run's status and any live waits.
    Status {
        #[arg(value_parser = WorkflowRunId::new)]
        run_id: WorkflowRunId,
    },
    /// Cancel a run.
    Cancel {
        #[arg(value_parser = WorkflowRunId::new)]
        run_id: WorkflowRunId,
    },
    /// Resume a run on its pinned version.
    Resume {
        #[arg(value_parser = WorkflowRunId::new)]
        run_id: WorkflowRunId,
        /// Move the run to the workflow's current saved version before resuming.
        #[arg(long)]
        repin_to_current: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum Repository {
    None,
    Project(ProjectId),
}

fn repository(text: &str) -> Result<Repository, IdError> {
    match text {
        "none" => Ok(Repository::None),
        id => ProjectId::new(id).map(Repository::Project),
    }
}

fn parse_input(text: &str) -> serde_json::Result<JsonRecord> {
    serde_json::from_str(text)
}

struct WorkflowClient<'a> {
    guest: Option<GuestCli>,
    client: &'a JsonRpcClient,
    cancel: &'a CancellationToken,
    json: bool,
}

impl WorkflowClient<'_> {
    async fn execute(&self, command: &WorkflowCommand) -> anyhow::Result<String> {
        match command {
            WorkflowCommand::List => self.list().await,
            WorkflowCommand::Show { definition_id } => self.show(*definition_id).await,
            WorkflowCommand::Export {
                definition_id,
                file,
                without_layout,
            } => self.export(*definition_id, file, *without_layout).await,
            WorkflowCommand::Import { file } => self.import(file).await,
            WorkflowCommand::Start {
                definition_id,
                repository,
                input,
            } => {
                self.start(*definition_id, *repository, input.as_ref())
                    .await
            }
            WorkflowCommand::Status { run_id } => self.status(*run_id).await,
            WorkflowCommand::Cancel { run_id } => self.cancel_run(*run_id).await,
            WorkflowCommand::Resume {
                run_id,
                repin_to_current,
            } => self.resume(*run_id, *repin_to_current).await,
        }
    }

    // call_until registers immediately. A Ctrl-C during the preceding read
    // must not start another page or a mutation when that read answers.
    async fn call<M: Method + 'static>(&self, params: &M::Params) -> anyhow::Result<M::Result> {
        if self.cancel.is_cancelled() {
            return Err(ClientError::Canceled.into());
        }
        match self.client.call_until::<M>(params, self.cancel).await {
            Ok(response) => Ok(response),
            Err(ClientError::Remote(mut remote)) => {
                remote.message = one_line(&remote.message);
                let code = remote.data.as_ref().map(|data| one_line(&data.refusal));
                let error = anyhow::Error::new(ClientError::Remote(remote));
                match code {
                    Some(code) => Err(error.context(code)),
                    None => Err(error),
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    fn render<T: Serialize>(
        &self,
        result: &T,
        text: impl FnOnce(&T) -> anyhow::Result<String>,
    ) -> anyhow::Result<String> {
        if self.json {
            Ok(serde_json::to_string(result)?)
        } else {
            text(result)
        }
    }
}

/// Issue the selected operation once and preserve the refusal category for the exit code.
/// A connection or output failure also ends the command.
pub(crate) fn run_workflow_command<Output: Write, ErrorOutput: Write>(
    args: &WorkflowArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let result = run_connected(
        &context.instance,
        guest,
        MissingGateway::Start,
        async |connection, cancel| {
            let workflows = WorkflowClient {
                guest,
                client: connection.client(),
                cancel,
                json: args.json,
            };
            workflows.execute(&args.command).await
        },
    )?;
    writeln!(context.stdout, "{result}")?;
    context.stdout.flush()?;
    Ok(ExitCode::Success)
}
