//! MCP requests address the same binding the service lists. In WSL only the
//! input file is local to the invoking shell. A binding keeps its place and path.

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use sidekicks_contracts::mcp::governance::{
    McpServerEnabledUpdate, McpServerUpsert, McpToolOverrideClear, McpToolOverrideUpdate,
};
use sidekicks_contracts::mcp::server::McpServerBindingId;
use sidekicks_platforms::wsl::GuestCli;

use super::CommandClient;
use crate::command_context::CommandContext;
use crate::confirmation::ConfirmationArgs;
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::ExitCode;

mod list;
mod login;
mod mutation;
mod watch;

/// Manage the background service's MCP inventory.
#[derive(Debug, Args)]
pub(crate) struct McpArgs {
    /// Write the service result as JSON. Login and watch write one object per line.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: McpCommand,
}

#[derive(Debug, Subcommand)]
enum McpCommand {
    /// List servers, their scopes and status, and any sources that could not be read.
    List {
        /// Ask the service to probe servers first.
        #[arg(long)]
        refresh: bool,
    },
    /// Add or update a server from an `mcp.server.upsert` JSON request.
    ///
    /// Set `hasSecretArgs` to true if any program arguments must be hidden in results.
    Add {
        /// Request file or - for piped input. Use a fresh `clientIdempotencyKey` for each change.
        file: PathBuf,
    },
    /// Remove a server from its provider configuration with an `mcp.server.delete` JSON request.
    Remove {
        /// Request file or - for piped input. Piped input requires --yes.
        file: PathBuf,
        #[command(flatten)]
        confirmation: ConfirmationArgs,
    },
    /// Override tool settings with an `mcp.toolOverride.update` JSON request.
    Override {
        /// Request file or - for piped input.
        file: PathBuf,
        /// Restore one tool setting using `mcp.toolOverride.clear`.
        #[arg(long, conflicts_with = "server")]
        clear: bool,
        /// Turn a server on or off using `mcp.server.enabled.update`.
        #[arg(long)]
        server: bool,
    },
    /// Print a private sign-in link once. Open it and wait for the service to confirm.
    Login {
        /// Copy `serverBindingId` from `sidekicks mcp list --json`.
        #[arg(value_parser = binding_id)]
        server_binding_id: McpServerBindingId,
    },
    /// Follow changes as they happen. Press Ctrl-C to stop.
    Watch,
}

/// Report one result or follow a live subscription. Propagate input, service
/// and output failures. A declined removal prints nothing.
pub(crate) fn run_mcp_command<Output: Write, ErrorOutput: Write>(
    args: &McpArgs,
    guest: Option<GuestCli>,
    context: &mut CommandContext<Output, ErrorOutput>,
) -> anyhow::Result<ExitCode> {
    let output = &mut context.stdout;
    let prompt = &mut context.stderr;
    run_connected(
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
            let result = match &args.command {
                McpCommand::List { refresh } => list::list(&client, *refresh).await?,
                McpCommand::Add { file } => {
                    mutation::apply::<McpServerUpsert>(&client, file, mutation::saved).await?
                }
                McpCommand::Remove { file, confirmation } => {
                    let Some(result) =
                        mutation::remove(&client, file, confirmation, prompt).await?
                    else {
                        return Ok(ExitCode::Success);
                    };
                    result
                }
                McpCommand::Override {
                    file, server: true, ..
                } => {
                    mutation::apply::<McpServerEnabledUpdate>(&client, file, mutation::saved)
                        .await?
                }
                McpCommand::Override {
                    file, clear: true, ..
                } => {
                    mutation::apply::<McpToolOverrideClear>(&client, file, mutation::tool_result)
                        .await?
                }
                McpCommand::Override { file, .. } => {
                    mutation::apply::<McpToolOverrideUpdate>(&client, file, mutation::tool_result)
                        .await?
                }
                McpCommand::Login { server_binding_id } => {
                    return login::login(&client, server_binding_id, output).await;
                }
                McpCommand::Watch => {
                    watch::watch(&client, output).await?;
                    return Ok(ExitCode::Success);
                }
            };
            write_line(output, &result)?;
            Ok(ExitCode::Success)
        },
    )
}

fn binding_id(value: &str) -> Result<McpServerBindingId, &'static str> {
    McpServerBindingId::new(value.to_owned())
        .ok_or("Use a serverBindingId from sidekicks mcp list --json")
}

fn write_line(output: &mut impl Write, result: &str) -> anyhow::Result<()> {
    writeln!(output, "{result}")?;
    output.flush()?;
    Ok(())
}
