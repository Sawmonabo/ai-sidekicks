//! The `hook provider` mode a provider's own hook command starts: it reads the hook's input on
//! standard input, dials the daemon, asks `provider.hook.call` for the driver the command line
//! names, and prints the answer on standard output. With `--hooks` it runs only the matching
//! agent commands locally and never connects to the service. A private invocation failure
//! uses exit 1. A daemon check that cannot complete refuses the action with exit 2.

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
use sidekicks_platforms::end_as_child_ended;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::standard_error::write_error_line;

use crate::provider_hook::redial::connect_with_redial;
use crate::provider_table::PROVIDER_REGISTRATIONS;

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
    /// The agent's own handlers could not run.
    #[error("the agent hook failed")]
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

/// Runs `event` for `provider`. The selected command returns its own status. Private runner
/// failures use exit 1 so the provider applies the command's failure policy. A failed
/// daemon check still refuses the action with exit 2 and a reason on standard error.
pub(crate) fn run_provider_hook_mode(
    provider: &str,
    event: &str,
    hooks: Option<&Path>,
) -> ExitCode {
    match answer_provider_hook(provider, event, hooks) {
        Ok(status) => status,
        Err(error) => {
            write_error_line(&describe_error(&error));
            if hooks.is_some() {
                ExitCode::FAILURE
            } else {
                ExitCode::from(2)
            }
        }
    }
}

// Reads the input, asks the daemon on a runtime of the mode's own, and prints the answer.
fn answer_provider_hook(
    provider: &str,
    event: &str,
    hooks: Option<&Path>,
) -> Result<ExitCode, ProviderHookModeError> {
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
    let raw = input;
    let input: Map<String, Value> =
        serde_json::from_slice(&raw).map_err(ProviderHookModeError::InputMalformed)?;
    let selected = if let Some(file) = hooks {
        let select = PROVIDER_REGISTRATIONS
            .iter()
            .find(|registration| provider.as_str() == registration.descriptor.id)
            .and_then(|registration| registration.agent_command)
            .ok_or_else(|| {
                ProviderHookModeError::Commands(
                    "The provider does not support private agent hook files.".into(),
                )
            })?;
        let Some(selected) = select(file, event.as_str(), &input)
            .map_err(|error| ProviderHookModeError::Commands(Box::new(error)))?
        else {
            return Ok(ExitCode::SUCCESS);
        };
        Some(selected)
    } else {
        None
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ProviderHookModeError::Runtime)?;
    let output = if let Some(selected) = selected {
        let answer = runtime
            .block_on(command::run_selected(
                selected,
                event.as_str(),
                &input,
                &raw,
            ))
            .map_err(ProviderHookModeError::Commands)?;
        drop(runtime);
        match answer {
            command::FileAnswer::Skip => return Ok(ExitCode::SUCCESS),
            command::FileAnswer::Exit(status) => return Ok(mirror_status(status)),
            command::FileAnswer::Failed(error) => {
                write_error_line(&describe_error(&*error));
                return Ok(ExitCode::FAILURE);
            }
            command::FileAnswer::Completed(output) => {
                io::stderr()
                    .lock()
                    .write_all(&output.stderr)
                    .map_err(ProviderHookModeError::OutputUnwritten)?;
                write_output(&output.stdout)?;
                return Ok(mirror_status(output.status));
            }
        }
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
    write_output(output.as_bytes())?;
    Ok(ExitCode::SUCCESS)
}

fn write_output(bytes: &[u8]) -> Result<(), ProviderHookModeError> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(bytes)
        .and_then(|()| stdout.flush())
        .map_err(ProviderHookModeError::OutputUnwritten)
}

fn mirror_status(status: std::process::ExitStatus) -> ExitCode {
    let (code, failure) = end_as_child_ended(status);
    if let Some(error) = failure {
        write_error_line(&format!("Could not mirror the hook's signal: {error}"));
    }
    code
}
