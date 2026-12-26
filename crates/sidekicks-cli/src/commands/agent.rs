//! Saved agents use the local registry. A request file is read in the invoking
//! terminal's filesystem, including in WSL. Only a reattachment path needs
//! translation. The original source path is already in the service's spelling.

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::agent::definition::AgentDefinitionId;
use sidekicks_contracts::agent::definition::refusal::{
    AgentDefinitionUpdateRefusedDetails, AgentDefinitionUpdateRefusedReason,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_platforms::wsl::GuestCli;

use self::input::read_request;
use super::CommandClient;
use crate::command_context::CommandContext;
use crate::confirmation::ConfirmationArgs;
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

mod create;
mod delete;
mod delivery;
mod edit;
mod input;
mod list;

/// Commands for the saved agents in the Sidekicks library.
#[derive(Debug, Args)]
pub(crate) struct AgentArgs {
    /// Write the full result as JSON, including any instructions and hooks.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: AgentCommand,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// List saved agents and their IDs.
    List,
    /// Create a saved agent from JSON with a name and bindings.
    Create {
        /// Read the request from this file or use - for standard input.
        file: PathBuf,
    },
    /// Edit a saved agent from JSON using the original row from `agent list --json`.
    ///
    /// Keep `definitionId` and copy `updatedAt`, `orphaned` and `sourcePath` to
    /// `expectedUpdatedAt`, `expectedOrphaned` and `expectedSourcePath`. Add the fields to change.
    Edit {
        /// Read the request from this file or use - for standard input.
        file: PathBuf,
    },
    /// Delete a saved agent by ID. A provider's own agent file is deleted too.
    Delete {
        #[arg(value_parser = AgentDefinitionId::new)]
        definition_id: AgentDefinitionId,
        #[command(flatten)]
        confirmation: ConfirmationArgs,
    },
}

/// Print only a complete result. Return input, service and output failures
/// through the program's error boundary. Declining a delete prints nothing.
pub(crate) fn run_agent_command<Output: Write, ErrorOutput: Write>(
    args: &AgentArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let prompt = &mut context.stderr;
    let result = run_connected(
        &context.instance,
        guest,
        MissingGateway::Start,
        async |connection, cancel| {
            let client = CommandClient {
                guest,
                client: connection.client(),
                cancel,
                json: args.json,
            };
            match &args.command {
                AgentCommand::List => list::list(&client).await.map(Some),
                AgentCommand::Create { file } => create::create(&client, file).await.map(Some),
                AgentCommand::Edit { file } => edit::edit(&client, file).await.map(Some),
                AgentCommand::Delete {
                    definition_id,
                    confirmation,
                } => delete::delete(&client, *definition_id, confirmation, prompt).await,
            }
        },
    )
    .map_err(describe_refusal)?;
    if let Some(result) = result {
        writeln!(context.stdout, "{result}")?;
        context.stdout.flush()?;
    }
    Ok(ExitCode::Success)
}

// Keep the service error in the chain for its exit category. Only a typed
// reason supplies recovery advice, never the daemon's wording.
fn describe_refusal(error: anyhow::Error) -> anyhow::Error {
    let Some(ClientError::Remote(remote)) = error.downcast_ref::<ClientError>() else {
        return error;
    };
    if !remote.is_refusal(RefusalCode::AgentDefinitionUpdateRefused) {
        return error;
    }
    let details = remote.data.as_ref().and_then(|data| {
        let fields = serde_json::to_value(data.fields.as_ref()?).ok()?;
        serde_json::from_value::<AgentDefinitionUpdateRefusedDetails>(fields).ok()
    });
    let Some(details) = details else {
        return error;
    };
    error.context(match details.reason {
        AgentDefinitionUpdateRefusedReason::PluginReadOnly => "Plugin agents are read-only",
        AgentDefinitionUpdateRefusedReason::NotOrphaned => {
            "Only an orphaned agent can be reattached"
        }
        AgentDefinitionUpdateRefusedReason::SourceChanged => {
            "The agent changed. Run sidekicks agent list --json and review the latest entry"
        }
    })
}
