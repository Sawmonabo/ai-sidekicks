//! The running service checks the presented key and owns all relay connections.

use std::io::{self, IsTerminal as _, Write};

use clap::{Args, Subcommand};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::relay::{RelayReconnect, RelayRepin, RelayRepinRequest};
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_platforms::wsl::GuestCli;
use tokio_util::sync::CancellationToken;

use super::{CommandClient, write_line};
use crate::command_context::CommandContext;
use crate::connected_command::{MissingGateway, run_connected};
use crate::exit_codes::{CommandFailure, ExitCode};
use crate::input::read_line;

/// Commands for the relay linked to this computer.
#[derive(Debug, Args)]
pub(crate) struct RelayArgs {
    /// Print the service receipt as JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: RelayCommand,
}

#[derive(Debug, Subcommand)]
enum RelayCommand {
    /// Accept a changed relay key after checking its hash on the server.
    ///
    /// Paste the new key's SHA-256 SPKI hash when asked, or supply one line on
    /// standard input. A mismatch leaves the current pin in place.
    Repin {
        /// Confirm that you verified the new hash independently.
        #[arg(long = "force", required = true)]
        _force: bool,
    },
    /// Ask to reconnect here after another copy took the relay connection.
    ///
    /// This can disconnect the other copy. Remote Control must already be on.
    Reconnect,
}

/// Contact the local service once. Propagate cancellation, terminal and service failures.
pub(crate) fn run_relay_command<Output: Write, ErrorOutput: Write>(
    args: &RelayArgs,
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
            match args.command {
                RelayCommand::Repin { .. } => {
                    let request = read_pin(prompt, cancel).await?;
                    let receipt = client.call::<RelayRepin>(&request).await?;
                    client.render(&receipt, |_| Ok("Relay key updated".to_owned()))
                }
                RelayCommand::Reconnect => {
                    let receipt = client.call::<RelayReconnect>(&EmptyPayload {}).await?;
                    client.render(&receipt, |_| Ok("Relay reconnection requested".to_owned()))
                }
            }
        },
    )?;
    write_line(&mut context.stdout, &result)?;
    Ok(ExitCode::Success)
}

async fn read_pin(
    prompt: &mut impl Write,
    cancel: &CancellationToken,
) -> anyhow::Result<RelayRepinRequest> {
    const KIND: &str = "relay repin";
    if io::stdin().is_terminal() {
        writeln!(
            prompt,
            "Paste the new relay key’s SHA-256 SPKI hash · 64 lowercase hex digits"
        )?;
        prompt.flush()?;
    }
    let answer = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ClientError::Canceled.into()),
        answer = read_line(64) => answer,
    };
    let invalid = || {
        CommandFailure::InputInvalid(
            KIND,
            "Enter the verified SHA-256 SPKI hash as 64 lowercase hex digits".to_owned(),
        )
    };
    let text = answer
        .map_err(
            |error| match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                Some(io::ErrorKind::InvalidData) => invalid(),
                kind => CommandFailure::InputUnreadable(KIND, kind.unwrap_or(io::ErrorKind::Other)),
            },
        )?
        .ok_or(CommandFailure::InputUnreadable(
            KIND,
            io::ErrorKind::UnexpectedEof,
        ))?;
    Ok(RelayRepinRequest {
        spki_hash: Sha256Hex::new(text).ok_or_else(invalid)?,
    })
}
