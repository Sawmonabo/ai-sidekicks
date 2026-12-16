//! The `hook provider` mode a provider's own hook command starts: it reads the hook's input on
//! standard input, dials the daemon, asks `provider.hook.call` for the driver the command line
//! names, and prints the answer on standard output. With `--hooks` it runs only the matching
//! helper commands locally and never connects to the service. Failed input, connection or call
//! exits 2, which the provider reads as a failed hook.

use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::process::ExitCode;

use serde_json::{Map, Value};
use sidekicks_client::daemon_connection::{DaemonConnection, DaemonEndpoint};
use sidekicks_client::error::ClientError;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::provider::hook::{
    PROVIDER_HOOK_EVENT_MAX_LEN, ProviderHookCall, ProviderHookCallParams,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::text::{FreeFormText, TextError};
use sidekicks_std::error_description::describe_error;
use sidekicks_std::standard_error::write_error_line;

use crate::provider_hook::redial::connect_with_redial;

mod command;
pub(crate) mod handlers;
mod redial;

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The words that start the mode, before its `--provider <id> --event <event>`.
pub(crate) const PROVIDER_HOOK_MODE: [&str; 2] = ["hook", "provider"];

/// Why one run of the mode did not print an answer.
#[derive(Debug, thiserror::Error)]
enum ProviderHookModeError {
    /// The command line's provider is not a provider id.
    #[error("the hook names no provider id: {0}")]
    ProviderId(String),
    /// The command line's event is blank or too long.
    #[error("the hook's event cannot be sent")]
    Event(#[source] TextError),
    /// Standard input could not be read.
    #[error("the hook's input could not be read")]
    InputUnread(#[source] io::Error),
    /// A single event cannot exceed the connection's message bound.
    #[error("the hook's input exceeds the message size limit")]
    InputTooLarge,
    /// Standard input is not one JSON object.
    #[error("the hook's input is not a JSON object")]
    InputMalformed(#[source] serde_json::Error),
    /// The helper's own handlers could not run.
    #[error("the helper hook failed")]
    Commands(#[source] Failure),
    /// The daemon's run folder could not be resolved.
    #[error("the daemon's run folder could not be resolved")]
    Endpoint(#[source] io::Error),
    /// The daemon stayed away through the redial.
    #[error(transparent)]
    Unreached(#[from] redial::ProviderHookRedialEnded),
    /// The daemon refused or failed the call.
    #[error("the daemon did not answer the hook")]
    Call(#[source] ClientError),
    /// Standard output could not be written.
    #[error("the hook's answer could not be written")]
    OutputUnwritten(#[source] io::Error),
    /// The mode's runtime did not start.
    #[error("the hook mode's runtime did not start")]
    Runtime(#[source] io::Error),
}

/// Runs the mode for `provider`'s hook of `event`: exits 0 once the answer is printed, 2 with why
/// on standard error otherwise.
pub(crate) fn run_provider_hook_mode(
    provider: &str,
    event: &str,
    hooks: Option<&Path>,
) -> ExitCode {
    match answer_provider_hook(provider, event, hooks) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            write_error_line(&describe_error(&error));
            ExitCode::from(2)
        }
    }
}

// Reads the input, asks the daemon on a runtime of the mode's own, and prints the answer.
fn answer_provider_hook(
    provider: &str,
    event: &str,
    hooks: Option<&Path>,
) -> Result<(), ProviderHookModeError> {
    let provider = ProviderId::new(provider.to_owned())
        .ok_or_else(|| ProviderHookModeError::ProviderId(provider.to_owned()))?;
    let event = FreeFormText::<PROVIDER_HOOK_EVENT_MAX_LEN>::new(event.to_owned())
        .map_err(ProviderHookModeError::Event)?;
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_MESSAGE_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .map_err(ProviderHookModeError::InputUnread)?;
    if input.len() > MAX_MESSAGE_BYTES {
        return Err(ProviderHookModeError::InputTooLarge);
    }
    let input: Map<String, Value> =
        serde_json::from_slice(&input).map_err(ProviderHookModeError::InputMalformed)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ProviderHookModeError::Runtime)?;
    let output = if let Some(hooks) = hooks {
        runtime
            .block_on(command::run_helper(hooks, event.as_str(), &input))
            .map_err(ProviderHookModeError::Commands)?
    } else {
        // The daemon admits a hook's connection by its caller, so no token file is read.
        let endpoint = DaemonEndpoint::this_machine()
            .map_err(ProviderHookModeError::Endpoint)?
            .presenting_token(false);
        runtime
            .block_on(async move {
                let connection =
                    connect_with_redial(|| DaemonConnection::connect(endpoint.clone())).await?;
                let params = ProviderHookCallParams {
                    provider,
                    event,
                    input,
                };
                connection
                    .client()
                    .call::<ProviderHookCall>(&params)
                    .await
                    .map_err(ProviderHookModeError::Call)
            })?
            .output
            .into_string()
    };
    // Flushed here, so a lost answer exits 2 rather than 0.
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(output.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(ProviderHookModeError::OutputUnwritten)
}
