//! The operating system's limits apply in the place where the step runs.

use serde_json::json;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::EnvironmentValueMeasure;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::EnvironmentValueLimits;
use sidekicks_workflow::engine::ports::PortError;
use std::ffi::OsStr;
use tokio::process::Command;

/// A classified refusal with the host or guest limit that was exceeded.
pub(super) fn too_large(
    limit: &str,
    bound: usize,
    measure: EnvironmentValueMeasure,
) -> DomainError {
    DomainError::new(
        "The command or its environment is too large.",
        RefusalCode::WorkflowStepValueTooLarge,
    )
    .with_detail(json!({ "limit": limit, "bound": bound, "measure": measure }))
}

/// Checks each value and the whole environment before a command is offered for approval.
pub(super) fn check_environment(
    environment: &[(String, String)],
    limits: EnvironmentValueLimits,
    shell_limit: Option<usize>,
) -> Result<(), PortError> {
    let mut total = 0usize;
    for (name, value) in environment {
        if value.contains('\0') {
            return Err("An environment value contains a NUL character.".into());
        }
        if let Some(bound) = shell_limit
            && value.encode_utf16().count() > bound
        {
            return Err(too_large("perValue", bound, EnvironmentValueMeasure::Utf16Units).into());
        }
        let size = units(name.as_ref(), limits.measure) + units(value.as_ref(), limits.measure) + 2;
        total += check_size(size, limits)?;
    }
    check_total(total, limits)?;
    Ok(())
}

/// Checks the final wrapped command after the provider added its own arguments.
pub(super) fn check_start(
    command: &Command,
    limits: EnvironmentValueLimits,
) -> Result<(), DomainError> {
    let command = command.as_std();
    let mut total = 0usize;
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            let size = units(name, limits.measure) + units(value, limits.measure) + 2;
            total += check_size(size, limits)?;
        }
    }
    for argument in std::iter::once(command.get_program()).chain(command.get_args()) {
        total += check_size(units(argument, limits.measure) + 1, limits)?;
    }
    check_total(total, limits)
}

fn check_size(size: usize, limits: EnvironmentValueLimits) -> Result<usize, DomainError> {
    if size > limits.per_value {
        return Err(too_large("perValue", limits.per_value, limits.measure));
    }
    Ok(size + size_of::<usize>())
}

fn check_total(size: usize, limits: EnvironmentValueLimits) -> Result<(), DomainError> {
    if let Some(bound) = limits.total
        && size > bound
    {
        return Err(too_large("total", bound, limits.measure));
    }
    Ok(())
}

fn units(value: &OsStr, measure: EnvironmentValueMeasure) -> usize {
    match measure {
        EnvironmentValueMeasure::Bytes => value.len(),
        EnvironmentValueMeasure::Utf16Units => value.to_string_lossy().encode_utf16().count(),
    }
}
